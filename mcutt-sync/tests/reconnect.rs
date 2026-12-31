//! Reconnections: the same client continues on a new Network Connection.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_sync::mcutt_core::bytes::ErrorKind;
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_sync::mcutt_store::MemoryStore;
use mcutt_sync::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// Too big for the socket buffers.
const BIG: usize = 32 * 1024 * 1024;

const FILTER: SubscribeFilter<'_> = SubscribeFilter {
    topic: "a/b",
    qos: RequestedQos::AtLeastOnce,
};

/// Connects a client without a clean session.
fn persistent_client(max_inflight: u16) -> (MockBroker, Client, MockPeer) {
    let options = Options::new()
        .max_inflight(NonZero::new(max_inflight).unwrap())
        .max_send_size(2 * BIG);

    connect_with_store(MemoryStore::new(), builder().options(options), false)
}

/// The broker closes the connection.
fn lose<R: Receiver>(client: &mut R, peer: MockPeer) {
    peer.shutdown();

    assert!(client.recv().is_err());
    // It's not opened again by itself
    let err = client.recv().map(drop).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Closed);
}

/// Reconnects the client or its reader, the broker accepts it.
macro_rules! reconnect {
    ($broker:expr, $client:expr, $session_present:expr) => {{
        let accept = $broker.accept_later(connack($session_present, 0));

        let connack: ConnAck = $client.connect(&url(&$broker)).unwrap();
        assert!(connack.return_code().is_accepted());
        assert_eq!(connack.session_present(), $session_present);

        let mut peer = accept.join().unwrap().0;
        // The packets stored are written while receiving, or by `connect` itself
        peer.send(&pingresp());
        assert!(matches!($client.recv().unwrap(), Packet::PingResp(_)));

        peer
    }};
}

/// Publishes with a new packet identifier when there are too many in flight.
fn assert_max_inflight<S: Sender>(sender: &S) {
    let pkid = sender.reserve_pkid().unwrap();
    let err = sender
        .publish(PublishBuilder::new("a/b", b"payload").qos(qos1(pkid)))
        .unwrap_err();

    assert_eq!(err.kind(), ErrorKind::MaxInflight);
    sender.release_pkid(pkid).unwrap();
}

/// Receives the PUBACK for a packet.
fn acknowledge<R: Receiver>(client: &mut R, peer: &mut MockPeer, pkid: NonZero<u16>) {
    peer.send(&puback(pkid.get()));

    let packet = client.recv().unwrap();
    assert!(matches!(packet, Packet::PubAck(_)), "unexpected {packet}");
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn connection_reconnects_many_times() {
    let (broker, mut client, mut peer) = persistent_client(64);

    for _ in 0..5 {
        lose(&mut client, peer);
        peer = reconnect!(broker, client, true);

        let pkid = send_publish(&client, b"sent", qos1);
        assert_publish(&mut peer, pkid, false, b"sent");
        acknowledge(&mut client, &mut peer, pkid);

        peer.send(&publish_qos1("a/b", 1, false, b"received"));
        let (_, payload) = recv_and_ack(&mut client);
        assert_eq!(payload, b"received");
        assert_eq!(peer.expect_packet("PUBACK").pkid(), 1);
    }

    client.disconnect().unwrap();
    assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
    peer.assert_closed();
}

/// The writers cloned before the connection is lost can still be used.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn writers_are_valid_after_reconnecting() {
    let (broker, client, peer) = persistent_client(64);
    let (mut reader, writer) = client.split();
    let writers = [writer.clone(), writer];

    lose(&mut reader, peer);
    let mut peer = reconnect!(broker, reader, false);

    for writer in &writers {
        let pkid = send_publish(writer, b"payload", qos1);
        assert_publish(&mut peer, pkid, false, b"payload");
        acknowledge(&mut reader, &mut peer, pkid);

        // The application subscribes again
        let pkid = writer.subscribe(&[FILTER]).unwrap();
        assert_eq!(peer.expect_packet("SUBSCRIBE").pkid(), pkid.get());
        peer.send(&suback(pkid.get(), &[1]));
        assert!(matches!(reader.recv().unwrap(), Packet::SubAck(_)));
    }
}

/// [MQTT-4.4.0-1] The packets not acknowledged are sent again. The ones published while the
/// connection was lost wait and are sent after them, and it's not a duplicate [MQTT-3.3.1-1].
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn packets_are_sent_in_order() {
    let (broker, client, mut peer) = persistent_client(64);
    let (mut client, writer) = client.split();

    let first = send_publish(&writer, b"first", qos1);
    let released = send_publish(&writer, b"released", qos2);
    let second = send_publish(&writer, b"second", qos2);
    for _ in 0..3 {
        peer.expect_packet("PUBLISH");
    }
    peer.send(&pubrec(released.get()));
    assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));
    // Never sent again
    writer.subscribe(&[FILTER]).unwrap();

    lose(&mut client, peer);
    let later = publish_later(&writer, [b"third", b"fourth"], qos2);
    let mut peer = reconnect!(broker, client, true);
    let [third, fourth] = later.join().unwrap();
    assert_eq!(peer.expect_packet("PUBREL").pkid(), released.get());
    for (pkid, dup, payload) in [
        (first, true, b"first" as &[u8]),
        (second, true, b"second"),
        (third, false, b"third"),
        (fourth, false, b"fourth"),
    ] {
        assert_publish(&mut peer, pkid, dup, payload);
    }
    lose(&mut client, peer);

    for _ in 0..2 {
        let mut peer = reconnect!(broker, client, true);

        assert_eq!(peer.expect_packet("PUBREL").pkid(), released.get());
        assert_publish(&mut peer, first, true, b"first");
        assert_publish(&mut peer, second, true, b"second");
        assert_publish(&mut peer, third, true, b"third");
        assert_publish(&mut peer, fourth, true, b"fourth");

        let new = send_publish(&writer, b"new", qos1);
        assert_publish(&mut peer, new, false, b"new");
        acknowledge(&mut client, &mut peer, new);
        peer.assert_no_packet(SHORT);

        lose(&mut client, peer);
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn sending_while_the_connection_is_lost() {
    let (broker, mut client, mut peer) = persistent_client(64);
    peer.send(&publish_qos1("a/b", 1, false, b"payload"));
    let (_, _, ack) = recv_publish(&mut client);
    let sent = send_publish(&client, b"sent", qos1);
    peer.shutdown();
    // The PUBLISH was not acknowledged, so it can't receive. Sending detects the lost connection
    let mut lost = false;
    while !lost {
        let qos0 = PublishBuilder::new("a/b", b"payload");
        lost = client.publish(qos0).is_err();
    }

    let closed = |res: Result<(), mcutt_sync::mcutt_core::bytes::Error>| {
        assert_eq!(res.unwrap_err().kind(), ErrorKind::Closed);
    };
    closed(client.publish(PublishBuilder::new("a/b", b"payload")));
    closed(client.subscribe(&[FILTER]).map(drop));
    closed(client.unsubscribe(["a/b"]).map(drop));
    closed(client.ack(ack.unwrap()));

    let pkid = client.reserve_pkid().unwrap();
    for (topic, size, kind) in [
        ("a/#", 1, ErrorKind::Invalid),
        ("a/b", 2 * BIG, ErrorKind::PacketTooBig),
    ] {
        let payload = vec![0; size];
        let publish = PublishBuilder::new(topic, &payload).qos(qos1(pkid));
        assert_eq!(client.publish(publish).unwrap_err().kind(), kind);
    }
    // The identifier is still reserved
    client.release_pkid(pkid).unwrap();

    // It can't reconnect while it's waiting, so nothing is stored
    let again = PublishQos::AtLeastOnce {
        pkid: sent,
        dup: true,
    };
    closed(client.publish(PublishBuilder::new("a/b", b"sent").qos(again)));
    let pkid = client.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"new").qos(qos1(pkid));
    closed(client.publish(publish));

    let mut peer = reconnect!(broker, client, true);
    assert_publish(&mut peer, sent, true, b"sent");
    peer.assert_no_packet(SHORT);
    // With the same identifier
    client.publish(publish).unwrap();
    assert_publish(&mut peer, pkid, false, b"new");
}

/// Nothing can reconnect without the reader, so the PUBLISH would never be sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn publish_after_the_reader_is_dropped() {
    let (_broker, client, peer) = persistent_client(1);
    let (mut reader, writer) = client.split();
    let stored = send_publish(&writer, b"payload", qos1);
    lose(&mut reader, peer);

    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
    let waiting = std::thread::spawn({
        let writer = writer.clone();
        move || writer.publish(publish).unwrap_err().kind()
    });
    std::thread::sleep(SHORT);
    assert!(!waiting.is_finished());
    drop(reader);
    assert_eq!(waiting.join().unwrap(), ErrorKind::Closed);
    let err = writer.publish(publish).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Closed);

    // It can still be sent by another connection
    let store = writer.into_store().unwrap();
    assert_eq!(unacked(&store), [stored]);
    let (_broker, _client, mut peer) = resume(store, true);
    assert_publish(&mut peer, stored, true, b"payload");
}

/// The slots are neither lost nor added by the reconnections.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn max_inflight_with_the_session() {
    let (broker, client, mut peer) = persistent_client(2);
    let (mut reader, writer) = client.split();

    for _ in 0..3 {
        let sent = send_publish(&writer, b"sent", qos1);
        assert_publish(&mut peer, sent, false, b"sent");
        lose(&mut reader, peer);
        // The second one is over the limit also after the reconnection
        let later = publish_later(&writer, [b"later", b"waiting"], qos1);

        peer = reconnect!(broker, reader, true);
        assert_publish(&mut peer, sent, true, b"sent");
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"later");
        peer.assert_no_packet(SHORT);
        assert!(!later.is_finished());

        acknowledge(&mut reader, &mut peer, sent);
        let [later, waiting] = later.join().unwrap();
        assert_publish(&mut peer, waiting, false, b"waiting");

        for pkid in [later, waiting] {
            acknowledge(&mut reader, &mut peer, pkid);
        }
    }
}

/// With a clean session the packets sent are discarded [MQTT-3.1.2-6].
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn max_inflight_with_a_clean_session() {
    let options = Options::new().max_inflight(NonZero::new(3).unwrap());
    let (broker, mut client, mut peer) = client_with(options);

    for _ in 0..3 {
        for qos in [qos1, qos2] {
            send_publish(&client, b"sent", qos);
            peer.expect_packet("PUBLISH");
        }
        lose(&mut client, peer);
        peer = reconnect!(broker, client, false);
        peer.assert_no_packet(SHORT);

        let mut pkids = Vec::new();
        for _ in 0..3 {
            pkids.push(send_publish(&client, b"payload", qos1));
            peer.expect_packet("PUBLISH");
        }
        assert_max_inflight(&client);

        for pkid in pkids {
            acknowledge(&mut client, &mut peer, pkid);
        }
    }
}

/// The packets of the store over the limit are counted.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn max_inflight_over_the_limit() {
    let (_broker, client, _peer) = persistent_client(3);
    for _ in 0..3 {
        send_publish(&client, b"payload", qos1);
    }
    let options = Options::new().max_inflight(NonZero::new(1).unwrap());
    let (broker, mut client, mut peer) =
        connect_with_store(client.into_store(), builder().options(options), true);
    recv_ping(&mut client, &mut peer);
    let pkids: [_; 3] = std::array::from_fn(|_| peer.expect_packet("PUBLISH").pkid());
    lose(&mut client, peer);

    let mut peer = reconnect!(broker, client, true);
    for pkid in pkids {
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid);
        assert_max_inflight(&client);
        acknowledge(&mut client, &mut peer, NonZero::new(pkid).unwrap());
    }

    send_publish(&client, b"payload", qos1);
    peer.expect_packet("PUBLISH");
    assert_max_inflight(&client);
}

/// The packets over the limit are counted also if they are discarded later.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn max_inflight_over_the_limit_with_a_clean_session() {
    let (_broker, client, _peer) = persistent_client(3);
    for _ in 0..3 {
        send_publish(&client, b"payload", qos1);
    }

    let broker = MockBroker::new();
    let mut client = builder()
        .clean_session()
        .options(Options::new().max_inflight(NonZero::new(1).unwrap()))
        .store(client.into_store())
        .build()
        .unwrap();
    // The packets are discarded only when the Server accepts the CONNECT
    let accept = broker.accept_later(connack(false, 3));
    client.connect(&url(&broker)).unwrap();
    accept.join().unwrap();

    let mut peer = reconnect!(broker, client, false);
    peer.assert_no_packet(SHORT);
    send_publish(&client, b"payload", qos1);
    peer.expect_packet("PUBLISH");
    assert_max_inflight(&client);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn connect_can_fail_many_times() {
    // Never connected, or lost
    for lost in [false, true] {
        {
            let broker = MockBroker::new();
            // Short, since the CONNACK is not always sent
            let client = builder()
                .timeout(Duration::from_millis(500))
                .store(MemoryStore::new())
                .build()
                .unwrap();
            let (mut client, writer) = client.split();
            if lost {
                let accept = broker.accept_later(connack(false, 0));
                client.connect(&url(&broker)).unwrap();
                lose(&mut client, accept.join().unwrap().0);
            }

            // Nothing is listening
            let closed = url(&MockBroker::new());
            let err = client.connect(&closed).unwrap_err();
            assert!(err.is_io(), "{err}");

            // Refused by the server
            let accept = broker.accept_later(connack(false, 3));
            let refused = client.connect(&url(&broker)).unwrap();
            assert!(!refused.return_code().is_accepted());
            accept.join().unwrap().0.assert_closed();
            // It waits also before the first connection
            let later = publish_later(&writer, [b"first", b"second"], qos1);

            // The CONNACK is never sent, or only a part of it
            for bytes in [vec![], vec![0x20, 2]] {
                let accept = broker.accept_later(bytes);
                let err = client.connect(&url(&broker)).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::StdIo(std::io::ErrorKind::TimedOut));
                accept.join().unwrap().0.assert_closed();
            }

            // Not a CONNACK
            let accept = broker.accept_later(pingresp());
            assert!(client.connect(&url(&broker)).is_err());
            accept.join().unwrap().0.assert_closed();

            let mut peer = reconnect!(broker, client, lost);
            let [first, second] = later.join().unwrap();
            assert_publish(&mut peer, first, false, b"first");
            assert_publish(&mut peer, second, false, b"second");
        }
    }
}

/// [MQTT-3.2.2-1] The Server can't resume a clean session, also after a reconnection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn reconnect_rejects_the_session_of_a_clean_one() {
    let (broker, mut client, peer) = default_client();
    lose(&mut client, peer);

    let accept = broker.accept_later(connack(true, 0));
    assert!(client.connect(&url(&broker)).is_err());
    accept.join().unwrap().0.assert_closed();

    reconnect!(broker, client, false);
}

/// The broker can change, the session is the one of the client.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn connects_to_another_broker() {
    let (_broker, client, peer) = persistent_client(64);
    let (mut client, writer) = client.split();
    lose(&mut client, peer);
    let later = publish_later(&writer, [b"payload"], qos1);

    let other = MockBroker::new();
    let mut peer = reconnect!(other, client, false);
    let [pkid] = later.join().unwrap();
    assert_publish(&mut peer, pkid, false, b"payload");
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn reconnect_while_connected_is_an_error() {
    let (broker, mut client, mut peer) = persistent_client(64);

    let err = client.connect(&url(&broker)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);

    // The connection is still open
    recv_ping(&mut client, &mut peer);
}

/// The application decided to close the connection, so it's final.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn reconnect_after_disconnect_is_an_error() {
    for lost in [false, true] {
        {
            let (broker, mut client, peer) = persistent_client(64);
            if lost {
                lose(&mut client, peer);
            }
            client.disconnect().unwrap();

            let err = client.connect(&url(&broker)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);

            let pkid = client.reserve_pkid().unwrap();
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
            let err = client.publish(publish).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);
            let err = client.disconnect().unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);
        }
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn disconnect_stops_a_reconnection() {
    let (broker, client, peer) = persistent_client(64);
    let (mut reader, writer) = client.split();
    lose(&mut reader, peer);

    // The CONNACK is never sent
    let accept = broker.accept_later(vec![]);
    let addr = url(&broker);
    let reconnect = std::thread::spawn(move || {
        let err = reader.connect(&addr).unwrap_err();
        assert!(reader.recv().is_err());
        let again = reader.connect(&addr).unwrap_err();
        assert_eq!(again.kind(), ErrorKind::Closed);

        err
    });
    let (mut peer, _) = accept.join().unwrap();
    // It waits also in the meantime
    let publish = std::thread::spawn({
        let writer = writer.clone();
        move || {
            let pkid = writer.reserve_pkid().unwrap();
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

            writer.publish(publish).unwrap_err().kind()
        }
    });
    std::thread::sleep(SHORT);
    assert!(!publish.is_finished());

    writer.disconnect().unwrap();
    assert_eq!(publish.join().unwrap(), ErrorKind::Closed);
    peer.assert_closed();
    reconnect.join().unwrap();
}

/// The bytes of the previous connection are not used for the new one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn partial_packet_is_discarded() {
    let (broker, mut client, mut peer) = persistent_client(64);

    let bytes = publish_qos1("a/b", 1, false, b"payload");
    peer.send(&bytes[..bytes.len() - 3]);
    lose(&mut client, peer);

    let mut peer = reconnect!(broker, client, true);
    peer.send(&publish_qos1("a/b", 1, true, b"payload"));
    assert_eq!(recv_and_ack(&mut client).1, b"payload");
}

/// A PUBLISH received and not acknowledged is sent again by the server.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn unacked_received_publish_is_received_again() {
    let (broker, client, mut peer) = persistent_client(64);
    let (mut reader, writer) = client.split();

    peer.send(&publish_qos2("a/b", 7, false, b"payload"));
    let old = match reader.recv().unwrap() {
        Packet::Publish(publish) => publish.ack().unwrap(),
        packet => panic!("unexpected {packet}"),
    };
    peer.shutdown();
    // It can't receive before the acknowledgement, another writer detects the lost connection
    while writer.publish(PublishBuilder::new("a/b", b"")).is_ok() {}
    assert!(writer.ack(old).is_err());

    let mut peer = reconnect!(broker, reader, true);
    // It's not for a packet of this connection
    assert!(writer.ack(old).is_err());

    peer.send(&publish_qos2("a/b", 7, true, b"payload"));
    match reader.recv().unwrap() {
        Packet::Publish(publish) => assert_eq!(publish.payload(), b"payload"),
        packet => panic!("unexpected {packet}"),
    }
    writer.ack(old).unwrap();
    assert_eq!(peer.expect_packet("PUBREC").pkid(), 7);
}

/// The packet was acknowledged by the last packet received, so it's not sent again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn acked_packet_is_not_sent_again() {
    let (broker, mut client, mut peer) = persistent_client(1);

    let pkid = send_publish(&client, b"payload", qos1);
    peer.expect_packet("PUBLISH");
    acknowledge(&mut client, &mut peer, pkid);
    lose(&mut client, peer);

    let mut peer = reconnect!(broker, client, true);
    peer.assert_no_packet(SHORT);

    let next = send_publish(&client, b"next", qos1);
    assert_eq!(next, pkid);
    assert_publish(&mut peer, next, false, b"next");
    assert_max_inflight(&client);
}

/// [MQTT-3.1.2-23] The keep alive is used also for the new connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn keep_alive_after_reconnecting() {
    let (broker, mut client, peer, _) = connected(builder().keep_alive(KeepAlive::from(1)));
    lose(&mut client, peer);

    let mut peer = reconnect!(broker, client, true);
    let recv = std::thread::spawn(move || (0..2).all(|_| client.recv().is_ok()));

    for _ in 0..2 {
        peer.expect_ping();
        peer.send(&pingresp());
    }

    assert!(recv.join().unwrap());
}

/// A PUBLISH that is being written is sent again from the start.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn publish_blocked_on_the_previous_connection() {
    let (broker, client, peer) = persistent_client(64);
    let (mut reader, writer) = client.split();

    let blocked = {
        let writer = writer.clone();
        std::thread::spawn(move || send_publish(&writer, &vec![0x42; BIG], qos1))
    };
    std::thread::sleep(Duration::from_millis(200));
    assert!(!blocked.is_finished());
    // It has to wait for the other one
    let subscribe = {
        let writer = writer.clone();
        std::thread::spawn(move || writer.subscribe(&[FILTER]))
    };
    std::thread::sleep(SHORT);

    // With bytes not read, so the write fails too
    drop(peer);
    // The writer could be the first one to detect it
    assert!(reader.recv().is_err());
    // Accepted, even if it was not completely written
    let pkid = blocked.join().unwrap();
    let err = subscribe.join().unwrap().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Closed);

    let read = |mut peer: MockPeer| {
        let publish = peer.next_packet(Duration::from_secs(8)).expect("PUBLISH");

        (peer, publish.publish())
    };
    let accept = broker.accept_later(connack(true, 0));
    let read = std::thread::spawn(move || read(accept.join().unwrap().0));
    reader.connect(&url(&broker)).unwrap();
    let ping = std::thread::spawn(move || reader.recv().map(drop));

    let (mut peer, publish) = read.join().unwrap();
    assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), true));
    assert_eq!(publish.payload.len(), BIG);
    peer.send(&pingresp());
    ping.join().unwrap().unwrap();
}

/// Every message accepted is received, in the order of each writer.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn many_writers_during_the_reconnections() {
    const WRITERS: u8 = 4;
    const MESSAGES: u8 = 100;
    /// PUBLISH received before the broker closes the connection.
    const PER_CONNECTION: usize = 45;

    let (broker, client, mut peer) = persistent_client(8);
    let (mut reader, writer) = client.split();
    let addr = url(&broker);

    let server = std::thread::spawn(move || {
        let mut received: Vec<Vec<u8>> = Vec::new();

        loop {
            for _ in 0..PER_CONNECTION {
                let publish = peer.expect_packet("PUBLISH").publish();
                // Sent again if the PUBACK was lost
                if !received.contains(&publish.payload) {
                    received.push(publish.payload);
                }
                peer.send(&puback(publish.pkid.unwrap()));

                if received.len() == usize::from(WRITERS) * usize::from(MESSAGES) {
                    return (peer, received);
                }
            }

            peer.shutdown();
            peer = broker.accept_later(connack(true, 0)).join().unwrap().0;
        }
    });

    let reader = std::thread::spawn(move || {
        let mut reconnections = 0;
        loop {
            while reader.recv().is_ok() {}

            match reader.connect(&addr) {
                Ok(_) => reconnections += 1,
                Err(err) if err.kind() == ErrorKind::Closed => return reconnections,
                Err(err) => panic!("{err}"),
            }
        }
    });

    let mut writers = Vec::new();
    for id in 0..WRITERS {
        let writer = writer.clone();
        writers.push(std::thread::spawn(move || {
            for i in 0..MESSAGES {
                let pkid = writer.reserve_pkid().unwrap();
                let payload = [id, i];
                let publish = PublishBuilder::new("a/b", &payload).qos(qos1(pkid));

                while let Err(err) = writer.publish(publish) {
                    assert_eq!(err.kind(), ErrorKind::MaxInflight);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }));
    }
    for writer in writers {
        writer.join().unwrap();
    }

    let (_peer, received) = server.join().unwrap();
    writer.disconnect().unwrap();
    assert!(reader.join().unwrap() >= 5);

    for id in 0..WRITERS {
        let order: Vec<u8> = received
            .iter()
            .filter(|m| m[0] == id)
            .map(|m| m[1])
            .collect();
        assert_eq!(order, Vec::from_iter(0..MESSAGES), "writer {id}");
    }
}

/// The packets of a lost session are discarded, so there is a slot for the one waiting.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn lost_session_frees_the_slots() {
    let (broker, client, mut peer) = persistent_client(1);
    let (mut reader, writer) = client.split();
    let sent = send_publish(&writer, b"sent", qos1);
    assert_publish(&mut peer, sent, false, b"sent");
    let later = publish_later(&writer, [b"waiting"], qos1);

    lose(&mut reader, peer);
    let mut peer = reconnect!(broker, reader, false);
    let [waiting] = later.join().unwrap();
    assert_publish(&mut peer, waiting, false, b"waiting");
    peer.assert_no_packet(SHORT);
}
