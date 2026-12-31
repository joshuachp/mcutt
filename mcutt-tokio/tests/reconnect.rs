//! Reconnections: the same client continues on a new Network Connection.

mod common;

use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::mcutt_store::MemoryStore;
use mcutt_tokio::{Options, Receiver, Sender};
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
async fn persistent_client(max_inflight: u16) -> (AsyncBroker, Client, AsyncPeer) {
    let options = Options::new()
        .max_inflight(NonZero::new(max_inflight).unwrap())
        .max_send_size(2 * BIG);

    connect_with_store(MemoryStore::new(), builder().options(options), false).await
}

/// The broker closes the connection.
async fn lose<R: Receiver>(client: &mut R, peer: AsyncPeer) {
    peer.shutdown();

    assert!(client.recv().await.is_err());
    // It's not opened again by itself
    let err = client.recv().await.map(drop).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Closed);
}

/// Reconnects the client or its reader, the broker accepts it.
macro_rules! reconnect {
    ($broker:expr, $client:expr, $session_present:expr) => {{
        let accept = $broker.accept_later(connack($session_present, 0));

        let connack: ConnAck = $client.connect(&url(&$broker)).await.unwrap();
        assert!(connack.return_code().is_accepted());
        assert_eq!(connack.session_present(), $session_present);

        let mut peer = accept.await.unwrap().0;
        // The packets stored are written while receiving, or by `connect` itself
        peer.send(&pingresp()).await;
        assert!(matches!($client.recv().await.unwrap(), Packet::PingResp(_)));

        peer
    }};
}

/// Publishes with a new packet identifier when there are too many in flight.
async fn assert_max_inflight<S: Sender + Sync>(sender: &S) {
    let pkid = sender.reserve_pkid().unwrap();
    let err = sender
        .publish(PublishBuilder::new("a/b", b"payload").qos(qos1(pkid)))
        .await
        .unwrap_err();

    assert_eq!(err.kind(), ErrorKind::MaxInflight);
    sender.release_pkid(pkid).unwrap();
}

/// Receives the PUBACK for a packet.
async fn acknowledge<R: Receiver>(client: &mut R, peer: &mut AsyncPeer, pkid: NonZero<u16>) {
    peer.send(&puback(pkid.get())).await;

    let packet = client.recv().await.unwrap();
    assert!(matches!(packet, Packet::PubAck(_)), "unexpected {packet}");
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn connection_reconnects_many_times() {
    let (broker, mut client, mut peer) = persistent_client(64).await;

    for _ in 0..5 {
        lose(&mut client, peer).await;
        peer = reconnect!(broker, client, true);

        let pkid = send_publish(&client, b"sent", qos1).await;
        assert_publish(&mut peer, pkid, false, b"sent").await;
        acknowledge(&mut client, &mut peer, pkid).await;

        peer.send(&publish_qos1("a/b", 1, false, b"received")).await;
        let (_, payload) = recv_and_ack(&mut client).await;
        assert_eq!(payload, b"received");
        assert_eq!(peer.expect_packet("PUBACK").await.pkid(), 1);
    }

    client.disconnect().await.unwrap();
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    peer.assert_closed().await;
}

/// The writers cloned before the connection is lost can still be used.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn writers_are_valid_after_reconnecting() {
    let (broker, client, peer) = persistent_client(64).await;
    let (mut reader, writer) = client.split();
    let writers = [writer.clone(), writer];

    lose(&mut reader, peer).await;
    let mut peer = reconnect!(broker, reader, false);

    for writer in &writers {
        let pkid = send_publish(writer, b"payload", qos1).await;
        assert_publish(&mut peer, pkid, false, b"payload").await;
        acknowledge(&mut reader, &mut peer, pkid).await;

        // The application subscribes again
        let pkid = writer.subscribe(&[FILTER]).await.unwrap();
        assert_eq!(peer.expect_packet("SUBSCRIBE").await.pkid(), pkid.get());
        peer.send(&suback(pkid.get(), &[1])).await;
        assert!(matches!(reader.recv().await.unwrap(), Packet::SubAck(_)));
    }
}

/// [MQTT-4.4.0-1] The packets not acknowledged are sent again. The ones published while the
/// connection was lost wait and are sent after them, and it's not a duplicate [MQTT-3.3.1-1].
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_are_sent_in_order() {
    let (broker, client, mut peer) = persistent_client(64).await;
    let (mut client, writer) = client.split();

    let first = send_publish(&writer, b"first", qos1).await;
    let released = send_publish(&writer, b"released", qos2).await;
    let second = send_publish(&writer, b"second", qos2).await;
    for _ in 0..3 {
        peer.expect_packet("PUBLISH").await;
    }
    peer.send(&pubrec(released.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    // Never sent again
    writer.subscribe(&[FILTER]).await.unwrap();

    lose(&mut client, peer).await;
    let later = publish_later(&writer, [b"third", b"fourth"], qos2).await;
    let mut peer = reconnect!(broker, client, true);
    let [third, fourth] = later.await.unwrap();
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), released.get());
    for (pkid, dup, payload) in [
        (first, true, b"first" as &[u8]),
        (second, true, b"second"),
        (third, false, b"third"),
        (fourth, false, b"fourth"),
    ] {
        assert_publish(&mut peer, pkid, dup, payload).await;
    }
    lose(&mut client, peer).await;

    for _ in 0..2 {
        let mut peer = reconnect!(broker, client, true);

        assert_eq!(peer.expect_packet("PUBREL").await.pkid(), released.get());
        assert_publish(&mut peer, first, true, b"first").await;
        assert_publish(&mut peer, second, true, b"second").await;
        assert_publish(&mut peer, third, true, b"third").await;
        assert_publish(&mut peer, fourth, true, b"fourth").await;

        let new = send_publish(&writer, b"new", qos1).await;
        assert_publish(&mut peer, new, false, b"new").await;
        acknowledge(&mut client, &mut peer, new).await;
        peer.assert_no_packet(SHORT).await;

        lose(&mut client, peer).await;
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn sending_while_the_connection_is_lost() {
    let (broker, mut client, mut peer) = persistent_client(64).await;
    peer.send(&publish_qos1("a/b", 1, false, b"payload")).await;
    let (_, _, ack) = recv_publish(&mut client).await;
    let sent = send_publish(&client, b"sent", qos1).await;
    peer.shutdown();
    // The PUBLISH was not acknowledged, so it can't receive. Sending detects the lost connection
    let mut lost = false;
    while !lost {
        let qos0 = PublishBuilder::new("a/b", b"payload");
        lost = client.publish(qos0).await.is_err();
    }

    let closed = |res: Result<(), mcutt_tokio::mcutt_core::bytes::Error>| {
        assert_eq!(res.unwrap_err().kind(), ErrorKind::Closed);
    };
    closed(client.publish(PublishBuilder::new("a/b", b"payload")).await);
    closed(client.subscribe(&[FILTER]).await.map(drop));
    closed(client.unsubscribe(["a/b"]).await.map(drop));
    closed(client.ack(ack.unwrap()).await);

    let pkid = client.reserve_pkid().unwrap();
    for (topic, size, kind) in [
        ("a/#", 1, ErrorKind::Invalid),
        ("a/b", 2 * BIG, ErrorKind::PacketTooBig),
    ] {
        let payload = vec![0; size];
        let publish = PublishBuilder::new(topic, &payload).qos(qos1(pkid));
        assert_eq!(client.publish(publish).await.unwrap_err().kind(), kind);
    }
    // The identifier is still reserved
    client.release_pkid(pkid).unwrap();

    // It can't reconnect while it's waiting, so nothing is stored
    let again = PublishQos::AtLeastOnce {
        pkid: sent,
        dup: true,
    };
    closed(
        client
            .publish(PublishBuilder::new("a/b", b"sent").qos(again))
            .await,
    );
    let pkid = client.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"new").qos(qos1(pkid));
    closed(client.publish(publish).await);

    let mut peer = reconnect!(broker, client, true);
    assert_publish(&mut peer, sent, true, b"sent").await;
    peer.assert_no_packet(SHORT).await;
    // With the same identifier
    client.publish(publish).await.unwrap();
    assert_publish(&mut peer, pkid, false, b"new").await;
}

/// Nothing can reconnect without the reader, so the PUBLISH would never be sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_after_the_reader_is_dropped() {
    let (_broker, client, peer) = persistent_client(1).await;
    let (mut reader, writer) = client.split();
    let stored = send_publish(&writer, b"payload", qos1).await;
    lose(&mut reader, peer).await;

    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
    let waiting = tokio::spawn({
        let writer = writer.clone();
        async move { writer.publish(publish).await.unwrap_err().kind() }
    });
    tokio::time::sleep(SHORT).await;
    assert!(!waiting.is_finished());
    drop(reader);
    assert_eq!(waiting.await.unwrap(), ErrorKind::Closed);
    let err = writer.publish(publish).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Closed);

    // It can still be sent by another connection
    let store = writer.into_store().await.unwrap();
    assert_eq!(unacked(&store), [stored]);
    let (_broker, _client, mut peer) = resume(store, true).await;
    assert_publish(&mut peer, stored, true, b"payload").await;
}

/// The slots are neither lost nor added by the reconnections.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_inflight_with_the_session() {
    let (broker, client, mut peer) = persistent_client(2).await;
    let (mut reader, writer) = client.split();

    for _ in 0..3 {
        let sent = send_publish(&writer, b"sent", qos1).await;
        assert_publish(&mut peer, sent, false, b"sent").await;
        lose(&mut reader, peer).await;
        // The second one is over the limit also after the reconnection
        let later = publish_later(&writer, [b"later", b"waiting"], qos1).await;

        peer = reconnect!(broker, reader, true);
        assert_publish(&mut peer, sent, true, b"sent").await;
        assert_eq!(
            peer.expect_packet("PUBLISH").await.publish().payload,
            b"later"
        );
        peer.assert_no_packet(SHORT).await;
        assert!(!later.is_finished());

        acknowledge(&mut reader, &mut peer, sent).await;
        let [later, waiting] = later.await.unwrap();
        assert_publish(&mut peer, waiting, false, b"waiting").await;

        for pkid in [later, waiting] {
            acknowledge(&mut reader, &mut peer, pkid).await;
        }
    }
}

/// With a clean session the packets sent are discarded [MQTT-3.1.2-6].
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_inflight_with_a_clean_session() {
    let options = Options::new().max_inflight(NonZero::new(3).unwrap());
    let (broker, mut client, mut peer) = client_with(options).await;

    for _ in 0..3 {
        for qos in [qos1, qos2] {
            send_publish(&client, b"sent", qos).await;
            peer.expect_packet("PUBLISH").await;
        }
        lose(&mut client, peer).await;
        peer = reconnect!(broker, client, false);
        peer.assert_no_packet(SHORT).await;

        let mut pkids = Vec::new();
        for _ in 0..3 {
            pkids.push(send_publish(&client, b"payload", qos1).await);
            peer.expect_packet("PUBLISH").await;
        }
        assert_max_inflight(&client).await;

        for pkid in pkids {
            acknowledge(&mut client, &mut peer, pkid).await;
        }
    }
}

/// The packets of the store over the limit are counted.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_inflight_over_the_limit() {
    let (_broker, client, _peer) = persistent_client(3).await;
    for _ in 0..3 {
        send_publish(&client, b"payload", qos1).await;
    }
    let options = Options::new().max_inflight(NonZero::new(1).unwrap());
    let (broker, mut client, mut peer) =
        connect_with_store(client.into_store().await, builder().options(options), true).await;
    recv_ping(&mut client, &mut peer).await;
    let pkids = peer.expect_pkids("PUBLISH", 3).await;
    lose(&mut client, peer).await;

    let mut peer = reconnect!(broker, client, true);
    for pkid in pkids {
        assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid);
        assert_max_inflight(&client).await;
        acknowledge(&mut client, &mut peer, NonZero::new(pkid).unwrap()).await;
    }

    send_publish(&client, b"payload", qos1).await;
    peer.expect_packet("PUBLISH").await;
    assert_max_inflight(&client).await;
}

/// The packets over the limit are counted also if they are discarded later.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_inflight_over_the_limit_with_a_clean_session() {
    let (_broker, client, _peer) = persistent_client(3).await;
    for _ in 0..3 {
        send_publish(&client, b"payload", qos1).await;
    }

    let broker = AsyncBroker::new();
    let mut client = builder()
        .clean_session()
        .options(Options::new().max_inflight(NonZero::new(1).unwrap()))
        .store(client.into_store().await)
        .build()
        .unwrap();
    // The packets are discarded only when the Server accepts the CONNECT
    let accept = broker.accept_later(connack(false, 3));
    client.connect(&url(&broker)).await.unwrap();
    accept.await.unwrap();

    let mut peer = reconnect!(broker, client, false);
    peer.assert_no_packet(SHORT).await;
    send_publish(&client, b"payload", qos1).await;
    peer.expect_packet("PUBLISH").await;
    assert_max_inflight(&client).await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn connect_can_fail_many_times() {
    // Never connected, or lost
    for lost in [false, true] {
        let broker = AsyncBroker::new();
        // Short, since the CONNACK is not always sent
        let client = builder()
            .timeout(Duration::from_millis(500))
            .store(MemoryStore::new())
            .build()
            .unwrap();
        let (mut client, writer) = client.split();
        if lost {
            let accept = broker.accept_later(connack(false, 0));
            client.connect(&url(&broker)).await.unwrap();
            lose(&mut client, accept.await.unwrap().0).await;
        }

        // Nothing is listening
        let closed = url(&AsyncBroker::new());
        let err = client.connect(&closed).await.unwrap_err();
        assert!(err.is_io(), "{err}");

        // Refused by the server
        let accept = broker.accept_later(connack(false, 3));
        let refused = client.connect(&url(&broker)).await.unwrap();
        assert!(!refused.return_code().is_accepted());
        accept.await.unwrap().0.assert_closed().await;
        // It waits also before the first connection
        let later = publish_later(&writer, [b"first", b"second"], qos1).await;

        // The CONNACK is never sent, or only a part of it
        for bytes in [vec![], vec![0x20, 2]] {
            let accept = broker.accept_later(bytes);
            let err = client.connect(&url(&broker)).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::StdIo(std::io::ErrorKind::TimedOut));
            accept.await.unwrap().0.assert_closed().await;
        }

        // Not a CONNACK
        let accept = broker.accept_later(pingresp());
        assert!(client.connect(&url(&broker)).await.is_err());
        accept.await.unwrap().0.assert_closed().await;

        let mut peer = reconnect!(broker, client, lost);
        let [first, second] = later.await.unwrap();
        assert_publish(&mut peer, first, false, b"first").await;
        assert_publish(&mut peer, second, false, b"second").await;
    }
}

/// [MQTT-3.2.2-1] The Server can't resume a clean session, also after a reconnection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn reconnect_rejects_the_session_of_a_clean_one() {
    let (broker, mut client, peer) = default_client().await;
    lose(&mut client, peer).await;

    let accept = broker.accept_later(connack(true, 0));
    assert!(client.connect(&url(&broker)).await.is_err());
    accept.await.unwrap().0.assert_closed().await;

    reconnect!(broker, client, false);
}

/// The broker can change, the session is the one of the client.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn connects_to_another_broker() {
    let (_broker, client, peer) = persistent_client(64).await;
    let (mut client, writer) = client.split();
    lose(&mut client, peer).await;
    let later = publish_later(&writer, [b"payload"], qos1).await;

    let other = AsyncBroker::new();
    let mut peer = reconnect!(other, client, false);
    let [pkid] = later.await.unwrap();
    assert_publish(&mut peer, pkid, false, b"payload").await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn reconnect_while_connected_is_an_error() {
    let (broker, mut client, mut peer) = persistent_client(64).await;

    let err = client.connect(&url(&broker)).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);

    // The connection is still open
    recv_ping(&mut client, &mut peer).await;
}

/// The application decided to close the connection, so it's final.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn reconnect_after_disconnect_is_an_error() {
    for lost in [false, true] {
        let (broker, mut client, peer) = persistent_client(64).await;
        if lost {
            lose(&mut client, peer).await;
        }
        client.disconnect().await.unwrap();

        let err = client.connect(&url(&broker)).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);

        let pkid = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);
        let err = client.disconnect().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_stops_a_reconnection() {
    let (broker, client, peer) = persistent_client(64).await;
    let (mut reader, writer) = client.split();
    lose(&mut reader, peer).await;

    // The CONNACK is never sent
    let accept = broker.accept_later(vec![]);
    let addr = url(&broker);
    let reconnect = tokio::spawn(async move {
        let err = reader.connect(&addr).await.unwrap_err();
        assert!(reader.recv().await.is_err());
        let again = reader.connect(&addr).await.unwrap_err();
        assert_eq!(again.kind(), ErrorKind::Closed);

        err
    });
    let (mut peer, _) = accept.await.unwrap();
    // It waits also in the meantime
    let publish = tokio::spawn({
        let writer = writer.clone();
        async move {
            let pkid = writer.reserve_pkid().unwrap();
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

            writer.publish(publish).await.unwrap_err().kind()
        }
    });
    tokio::time::sleep(SHORT).await;
    assert!(!publish.is_finished());

    writer.disconnect().await.unwrap();
    assert_eq!(publish.await.unwrap(), ErrorKind::Closed);
    peer.assert_closed().await;
    reconnect.await.unwrap();
}

/// The bytes of the previous connection are not used for the new one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn partial_packet_is_discarded() {
    let (broker, mut client, mut peer) = persistent_client(64).await;

    let bytes = publish_qos1("a/b", 1, false, b"payload");
    peer.send(&bytes[..bytes.len() - 3]).await;
    lose(&mut client, peer).await;

    let mut peer = reconnect!(broker, client, true);
    peer.send(&publish_qos1("a/b", 1, true, b"payload")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"payload");
}

/// A PUBLISH received and not acknowledged is sent again by the server.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn unacked_received_publish_is_received_again() {
    let (broker, client, mut peer) = persistent_client(64).await;
    let (mut reader, writer) = client.split();

    peer.send(&publish_qos2("a/b", 7, false, b"payload")).await;
    let old = match reader.recv().await.unwrap() {
        Packet::Publish(publish) => publish.ack().unwrap(),
        packet => panic!("unexpected {packet}"),
    };
    peer.shutdown();
    // It can't receive before the acknowledgement, another writer detects the lost connection
    while writer
        .publish(PublishBuilder::new("a/b", b""))
        .await
        .is_ok()
    {}
    assert!(writer.ack(old).await.is_err());

    let mut peer = reconnect!(broker, reader, true);
    // It's not for a packet of this connection
    assert!(writer.ack(old).await.is_err());

    peer.send(&publish_qos2("a/b", 7, true, b"payload")).await;
    match reader.recv().await.unwrap() {
        Packet::Publish(publish) => assert_eq!(publish.payload(), b"payload"),
        packet => panic!("unexpected {packet}"),
    }
    writer.ack(old).await.unwrap();
    assert_eq!(peer.expect_packet("PUBREC").await.pkid(), 7);
}

/// The packet was acknowledged by the last packet received, so it's not sent again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn acked_packet_is_not_sent_again() {
    let (broker, mut client, mut peer) = persistent_client(1).await;

    let pkid = send_publish(&client, b"payload", qos1).await;
    peer.expect_packet("PUBLISH").await;
    acknowledge(&mut client, &mut peer, pkid).await;
    lose(&mut client, peer).await;

    let mut peer = reconnect!(broker, client, true);
    peer.assert_no_packet(SHORT).await;

    let next = send_publish(&client, b"next", qos1).await;
    assert_eq!(next, pkid);
    assert_publish(&mut peer, next, false, b"next").await;
    assert_max_inflight(&client).await;
}

/// [MQTT-3.1.2-23] The keep alive is used also for the new connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn keep_alive_after_reconnecting() {
    let (broker, mut client, peer, _) = connected(builder().keep_alive(KeepAlive::from(1))).await;
    lose(&mut client, peer).await;

    let mut peer = reconnect!(broker, client, true);
    let recv = tokio::spawn(async move {
        for _ in 0..2 {
            client.recv().await.unwrap();
        }
    });

    for _ in 0..2 {
        peer.expect_ping().await;
        peer.send(&pingresp()).await;
    }

    recv.await.unwrap();
}

/// A PUBLISH that is being written is sent again from the start.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_blocked_on_the_previous_connection() {
    let (broker, client, peer) = persistent_client(64).await;
    let (mut reader, writer) = client.split();

    let blocked = {
        let writer = writer.clone();
        tokio::spawn(async move { send_publish(&writer, &vec![0x42; BIG], qos1).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!blocked.is_finished());
    // It has to wait for the other one
    let subscribe = {
        let writer = writer.clone();
        tokio::spawn(async move { writer.subscribe(&[FILTER]).await })
    };
    tokio::time::sleep(SHORT).await;

    // With bytes not read, so the write fails too
    drop(peer);
    // The writer could be the first one to detect it
    assert!(reader.recv().await.is_err());
    // Accepted, even if it was not completely written
    let pkid = blocked.await.unwrap();
    let err = subscribe.await.unwrap().unwrap_err();
    // Every task that waits can write, so it could be the one that detects it
    assert!(err.kind() == ErrorKind::Closed || err.is_io(), "{err:?}");

    let accept = broker.accept_later(connack(true, 0));
    let read = tokio::spawn(async move {
        let mut peer = accept.await.unwrap().0;
        let publish = peer
            .next_packet(Duration::from_secs(8))
            .await
            .expect("PUBLISH");

        (peer, publish.publish())
    });
    reader.connect(&url(&broker)).await.unwrap();
    let ping = tokio::spawn(async move { reader.recv().await.map(drop) });

    let (mut peer, publish) = read.await.unwrap();
    assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), true));
    assert_eq!(publish.payload.len(), BIG);
    peer.send(&pingresp()).await;
    ping.await.unwrap().unwrap();
}

/// Every message accepted is received, in the order of each writer.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn many_writers_during_the_reconnections() {
    const WRITERS: u8 = 4;
    const MESSAGES: u8 = 100;
    /// PUBLISH received before the broker closes the connection.
    const PER_CONNECTION: usize = 45;

    let (broker, client, mut peer) = persistent_client(8).await;
    let (mut reader, writer) = client.split();
    let addr = url(&broker);

    let server = tokio::spawn(async move {
        let mut received: Vec<Vec<u8>> = Vec::new();

        loop {
            for _ in 0..PER_CONNECTION {
                let publish = peer.expect_packet("PUBLISH").await.publish();
                // Sent again if the PUBACK was lost
                if !received.contains(&publish.payload) {
                    received.push(publish.payload);
                }
                peer.send(&puback(publish.pkid.unwrap())).await;

                if received.len() == usize::from(WRITERS) * usize::from(MESSAGES) {
                    return (peer, received);
                }
            }

            peer.shutdown();
            peer = broker.accept_later(connack(true, 0)).await.unwrap().0;
        }
    });

    let reader = tokio::spawn(async move {
        let mut reconnections = 0;
        loop {
            while reader.recv().await.is_ok() {}

            match reader.connect(&addr).await {
                Ok(_) => reconnections += 1,
                Err(err) if err.kind() == ErrorKind::Closed => return reconnections,
                Err(err) => panic!("{err}"),
            }
        }
    });

    let mut writers = Vec::new();
    for id in 0..WRITERS {
        let writer = writer.clone();
        writers.push(tokio::spawn(async move {
            for i in 0..MESSAGES {
                let pkid = writer.reserve_pkid().unwrap();
                let payload = [id, i];
                let publish = PublishBuilder::new("a/b", &payload).qos(qos1(pkid));

                while let Err(err) = writer.publish(publish).await {
                    assert_eq!(err.kind(), ErrorKind::MaxInflight);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }));
    }
    for writer in writers {
        writer.await.unwrap();
    }

    let (_peer, received) = server.await.unwrap();
    writer.disconnect().await.unwrap();
    assert!(reader.await.unwrap() >= 5);

    for id in 0..WRITERS {
        let order: Vec<u8> = received
            .iter()
            .filter(|m| m[0] == id)
            .map(|m| m[1])
            .collect();
        assert_eq!(order, Vec::from_iter(0..MESSAGES), "writer {id}");
    }
}

/// Every connection has only complete packets, after the CONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn reconnect_while_writing() {
    const CONNECTIONS: usize = 50;

    let (broker, client, mut peer) = persistent_client(8).await;
    let (mut reader, writer) = client.split();
    let addr = url(&broker);

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..8u8)
        .map(|id| {
            let (writer, stop) = (writer.clone(), Arc::clone(&stop));
            tokio::spawn(async move {
                let payload = vec![id; 20_000];

                while !stop.load(Ordering::Relaxed) {
                    // It fails while the connection is lost
                    let _ = writer.publish(PublishBuilder::new("a/b", &payload)).await;
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    let reader = tokio::spawn(async move {
        loop {
            while reader.recv().await.is_ok() {}

            if let Err(err) = reader.connect(&addr).await {
                assert_eq!(err.kind(), ErrorKind::Closed);

                return;
            }
        }
    });

    for _ in 0..CONNECTIONS {
        for _ in 0..20 {
            let payload = peer.expect_packet("PUBLISH").await.publish().payload;
            assert_eq!(payload.len(), 20_000);
            assert!(payload.iter().all(|byte| *byte == payload[0]));
        }

        peer.shutdown();
        peer = broker.accept_later(connack(true, 0)).await.unwrap().0;
    }

    let drain = tokio::spawn(async move { while peer.next_packet(WAIT).await.is_some() {} });
    writer.disconnect().await.unwrap();
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.await.unwrap();
    }
    reader.await.unwrap();
    drain.await.unwrap();
}

/// The connection is still lost, and it can be opened by another call.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_reconnect_can_be_retried() {
    let (broker, client, peer) = persistent_client(64).await;
    let (mut client, writer) = client.split();
    lose(&mut client, peer).await;
    let later = publish_later(&writer, [b"payload"], qos1).await;

    for _ in 0..3 {
        // The CONNACK is never sent
        let accept = broker.accept_later(vec![]);
        let url = url(&broker);
        let reconnect = client.connect(&url);
        assert!(tokio::time::timeout(SHORT, reconnect).await.is_err());
        accept.await.unwrap().0.assert_closed().await;
    }

    let mut peer = reconnect!(broker, client, true);
    let [pkid] = later.await.unwrap();
    assert_publish(&mut peer, pkid, false, b"payload").await;
}

/// The bytes left by a future that was dropped are not written to the new connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_is_not_continued() {
    let (broker, mut client, peer) = persistent_client(64).await;

    let payload = vec![0x42; BIG];
    let publish = client.publish(PublishBuilder::new("a/b", &payload));
    assert!(tokio::time::timeout(SHORT, publish).await.is_err());
    lose(&mut client, peer).await;

    let mut peer = reconnect!(broker, client, true);
    client.disconnect().await.unwrap();
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
}

/// Nothing is stored until it can be sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_dropped_while_waiting_for_a_connection() {
    let (broker, client, peer) = persistent_client(64).await;
    let (mut reader, writer) = client.split();
    lose(&mut reader, peer).await;

    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
    let waiting = writer.publish(publish);
    assert!(tokio::time::timeout(SHORT, waiting).await.is_err());

    let mut peer = reconnect!(broker, reader, true);
    peer.assert_no_packet(SHORT).await;
    // The identifier is still reserved
    writer.publish(publish).await.unwrap();
    assert_publish(&mut peer, pkid, false, b"payload").await;
}

/// A future that is not polled anymore blocks neither the reconnection nor the other ones.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn paused_publish_does_not_block_the_reconnection() {
    let (broker, client, peer) = persistent_client(64).await;
    let (mut reader, writer) = client.split();

    let payload = vec![0x42; BIG];
    let mut writing = Box::pin(writer.publish(PublishBuilder::new("a/b", &payload)));
    assert!(tokio::time::timeout(SHORT, &mut writing).await.is_err());
    lose(&mut reader, peer).await;
    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"waiting").qos(qos1(pkid));
    let mut waiting = Box::pin(writer.publish(publish));
    assert!(tokio::time::timeout(SHORT, &mut waiting).await.is_err());

    let mut peer = reconnect!(broker, reader, true);
    let other = send_publish(&writer, b"other", qos1).await;
    assert_publish(&mut peer, other, false, b"other").await;

    waiting.await.unwrap();
    assert_publish(&mut peer, pkid, false, b"waiting").await;
    assert_eq!(writing.await.unwrap_err().kind(), ErrorKind::Closed);
}

/// The packets of a lost session are discarded, so there is a slot for the one waiting.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn lost_session_frees_the_slots() {
    let (broker, client, mut peer) = persistent_client(1).await;
    let (mut reader, writer) = client.split();
    let sent = send_publish(&writer, b"sent", qos1).await;
    assert_publish(&mut peer, sent, false, b"sent").await;
    let later = publish_later(&writer, [b"waiting"], qos1).await;

    lose(&mut reader, peer).await;
    let mut peer = reconnect!(broker, reader, false);
    let [waiting] = later.await.unwrap();
    assert_publish(&mut peer, waiting, false, b"waiting").await;
    peer.assert_no_packet(SHORT).await;
}
