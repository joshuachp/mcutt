//! Reconnections: the same client continues on a new Network Connection.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::mcutt_store::{MemoryStore, Store};
use mcutt_tokio::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

/// Too big for the socket buffers.
const BIG: usize = 32 * 1024 * 1024;

const FILTER: SubscribeFilter<'_> = SubscribeFilter {
    topic: "a/b",
    qos: RequestedQos::AtLeastOnce,
};

fn persistent() -> ConnectBuilder<'static> {
    ConnectBuilder::create(CLIENT_ID).unwrap()
}

/// Connects a client without a clean session.
async fn persistent_client(max_inflight: u16) -> (MockBroker, Client, MockPeer) {
    let options = Options::new()
        .max_inflight(NonZero::new(max_inflight).unwrap())
        .max_send_size(2 * BIG);

    connect_with_options(MemoryStore::new(), persistent(), false, options).await
}

/// The broker closes the connection.
async fn lose<R: Receiver>(client: &mut R, peer: MockPeer) {
    peer.shutdown();

    assert!(client.recv().await.is_err());
    // It's not opened again by itself
    let err = client.recv().await.map(drop).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Closed);
}

/// Reconnects the client or its reader, the broker accepts it.
macro_rules! reconnect {
    ($broker:expr, $client:expr, $connect:expr, $session_present:expr) => {{
        let accept = $broker.accept_later(connack($session_present, 0));

        let connack: ConnAck = $client
            .reconnect($broker.addr(), CONN_TIMEOUT, $connect)
            .await
            .unwrap();
        assert!(connack.return_code().is_accepted());
        assert_eq!(connack.session_present(), $session_present);

        let mut peer = accept.join().unwrap().0;
        // The packets stored are written while receiving, or by `reconnect` itself
        peer.send(&pingresp());
        assert!(matches!($client.recv().await.unwrap(), Packet::PingResp(_)));

        peer
    }};
}

/// Publishes with a new packet identifier.
async fn publish<S: Sender + Sync>(
    sender: &S,
    payload: &[u8],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> NonZero<u16> {
    let pkid = sender.reserve_pkid().unwrap();
    sender
        .publish(PublishBuilder::new("a/b", payload).qos(qos(pkid)))
        .await
        .unwrap();

    pkid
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

#[track_caller]
fn assert_publish(peer: &mut MockPeer, pkid: NonZero<u16>, dup: bool, payload: &[u8]) {
    let publish = peer.expect_packet("PUBLISH").publish();

    assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), dup));
    assert_eq!(publish.payload, payload);
}

/// Receives the PUBACK for a packet.
async fn acknowledge<R: Receiver>(client: &mut R, peer: &mut MockPeer, pkid: NonZero<u16>) {
    peer.send(&puback(pkid.get()));

    let packet = client.recv().await.unwrap();
    assert!(matches!(packet, Packet::PubAck(_)), "unexpected {packet}");
}

#[test]
fn connection_reconnects_many_times() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(64).await;

        for _ in 0..5 {
            lose(&mut client, peer).await;
            peer = reconnect!(broker, client, persistent(), true);

            let pkid = publish(&client, b"sent", qos1).await;
            assert_publish(&mut peer, pkid, false, b"sent");
            acknowledge(&mut client, &mut peer, pkid).await;

            peer.send(&publish_qos1("a/b", 1, false, b"received"));
            let (_, payload) = recv_and_ack(&mut client).await;
            assert_eq!(payload, b"received");
            assert_eq!(peer.expect_packet("PUBACK").pkid(), 1);
        }

        client.disconnect().await.unwrap();
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
        peer.assert_closed();
    });
}

/// The writers cloned before the connection is lost can still be used.
#[test]
fn writers_are_valid_after_reconnecting() {
    timed(|| async move {
        let (broker, client, peer) = persistent_client(64).await;
        let (mut reader, writer) = client.split();
        let writers = [writer.clone(), writer];

        lose(&mut reader, peer).await;
        let mut peer = reconnect!(broker, reader, persistent(), false);

        for writer in &writers {
            let pkid = publish(writer, b"payload", qos1).await;
            assert_publish(&mut peer, pkid, false, b"payload");
            acknowledge(&mut reader, &mut peer, pkid).await;

            // The application subscribes again
            let pkid = writer.subscribe(&[FILTER]).await.unwrap();
            assert_eq!(peer.expect_packet("SUBSCRIBE").pkid(), pkid.get());
            peer.send(&suback(pkid.get(), &[1]));
            assert!(matches!(reader.recv().await.unwrap(), Packet::SubAck(_)));
        }
    });
}

/// [MQTT-4.4.0-1] The packets not acknowledged are sent again. The ones published while the
/// connection was lost are sent after them, and it's not a duplicate [MQTT-3.3.1-1].
#[test]
fn packets_are_sent_in_order() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(64).await;

        let first = publish(&client, b"first", qos1).await;
        let released = publish(&client, b"released", qos2).await;
        let second = publish(&client, b"second", qos2).await;
        for _ in 0..3 {
            peer.expect_packet("PUBLISH");
        }
        peer.send(&pubrec(released.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
        // Never sent again
        client.subscribe(&[FILTER]).await.unwrap();

        lose(&mut client, peer).await;
        let third = publish(&client, b"third", qos2).await;
        let fourth = publish(&client, b"fourth", qos1).await;

        for dup in [false, true, true] {
            let mut peer = reconnect!(broker, client, persistent(), true);

            assert_eq!(peer.expect_packet("PUBREL").pkid(), released.get());
            assert_publish(&mut peer, first, true, b"first");
            assert_publish(&mut peer, second, true, b"second");
            assert_publish(&mut peer, third, dup, b"third");
            assert_publish(&mut peer, fourth, dup, b"fourth");

            let new = publish(&client, b"new", qos1).await;
            assert_publish(&mut peer, new, false, b"new");
            acknowledge(&mut client, &mut peer, new).await;
            peer.assert_no_packet(SHORT);

            lose(&mut client, peer).await;
        }
    });
}

#[test]
fn sending_while_the_connection_is_lost() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(64).await;
        peer.send(&publish_qos1("a/b", 1, false, b"payload"));
        let (_, _, ack) = recv_publish(&mut client).await;
        let sent = publish(&client, b"sent", qos1).await;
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

        // Already stored, it's sent only once
        let again = PublishQos::AtLeastOnce {
            pkid: sent,
            dup: true,
        };
        client
            .publish(PublishBuilder::new("a/b", b"sent").qos(again))
            .await
            .unwrap();
        let queued = publish(&client, b"queued", qos1).await;
        // It can't be used for another message
        let other = PublishBuilder::new("a/b", b"other").qos(qos1(queued));
        assert!(client.publish(other).await.is_err());
        assert!(client.release_pkid(queued).is_err());

        let mut peer = reconnect!(broker, client, persistent(), true);
        assert_publish(&mut peer, sent, true, b"sent");
        assert_publish(&mut peer, queued, false, b"queued");
        peer.assert_no_packet(SHORT);
    });
}

/// Nothing can reconnect without the reader, so the PUBLISH would never be sent.
#[test]
fn publish_after_the_reader_is_dropped() {
    timed(|| async move {
        let (_broker, client, peer) = persistent_client(1).await;
        let (mut reader, writer) = client.split();
        lose(&mut reader, peer).await;
        let stored = publish(&writer, b"payload", qos1).await;
        drop(reader);

        let pkid = writer.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        let err = writer.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);

        // It can still be sent by another connection
        let store = writer.into_store().unwrap();
        assert_eq!(store.unacked().unwrap(), [stored]);
        let (_broker, _client, mut peer) = resume(store, true).await;
        assert_publish(&mut peer, stored, false, b"payload");
    });
}

/// The slots are neither lost nor added by the reconnections.
#[test]
fn max_inflight_with_the_session() {
    timed(|| async move {
        let (broker, client, mut peer) = persistent_client(2).await;
        let (mut reader, writer) = client.split();

        for _ in 0..3 {
            let sent = publish(&writer, b"sent", qos1).await;
            assert_publish(&mut peer, sent, false, b"sent");
            lose(&mut reader, peer).await;
            let queued = publish(&writer, b"queued", qos1).await;
            // It doesn't wait, nothing can be acknowledged
            assert_max_inflight(&writer).await;

            peer = reconnect!(broker, reader, persistent(), true);
            assert_publish(&mut peer, sent, true, b"sent");
            assert_publish(&mut peer, queued, false, b"queued");

            // It waits again
            let waiting = {
                let writer = writer.clone();
                tokio::spawn(async move { publish(&writer, b"waiting", qos1).await })
            };
            peer.assert_no_packet(SHORT);
            assert!(!waiting.is_finished());

            acknowledge(&mut reader, &mut peer, sent).await;
            let waiting = waiting.await.unwrap();
            assert_publish(&mut peer, waiting, false, b"waiting");

            for pkid in [queued, waiting] {
                acknowledge(&mut reader, &mut peer, pkid).await;
            }
        }
    });
}

/// With a clean session the packets sent are discarded, but not the ones that never were
/// [MQTT-3.1.2-6].
#[test]
fn max_inflight_with_a_clean_session() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(3).await;

        for _ in 0..3 {
            for qos in [qos1, qos2] {
                publish(&client, b"sent", qos).await;
                peer.expect_packet("PUBLISH");
            }
            lose(&mut client, peer).await;
            let queued = publish(&client, b"queued", qos1).await;
            assert_max_inflight(&client).await;

            peer = reconnect!(broker, client, persistent().clean_session(), false);
            assert_publish(&mut peer, queued, false, b"queued");
            peer.assert_no_packet(SHORT);

            let mut pkids = vec![queued];
            for _ in 0..2 {
                pkids.push(publish(&client, b"payload", qos1).await);
                peer.expect_packet("PUBLISH");
            }
            assert_max_inflight(&client).await;

            for pkid in pkids {
                acknowledge(&mut client, &mut peer, pkid).await;
            }
        }
    });
}

/// The packets over the limit are counted also if they are discarded later.
#[test]
fn max_inflight_over_the_limit() {
    for clean in [false, true] {
        timed(move || async move {
            let (_broker, client, _peer) = persistent_client(3).await;
            for _ in 0..3 {
                publish(&client, b"payload", qos1).await;
            }
            let options = Options::new().max_inflight(NonZero::new(1).unwrap());
            let (broker, mut client, mut peer) =
                connect_with_options(client.into_store(), persistent(), true, options).await;
            recv_ping(&mut client, &mut peer).await;
            let pkids: [_; 3] = std::array::from_fn(|_| peer.expect_packet("PUBLISH").pkid());
            lose(&mut client, peer).await;
            assert_max_inflight(&client).await;

            let mut peer = if clean {
                reconnect!(broker, client, persistent().clean_session(), false)
            } else {
                let mut peer = reconnect!(broker, client, persistent(), true);
                for pkid in pkids {
                    assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid);
                    assert_max_inflight(&client).await;
                    acknowledge(&mut client, &mut peer, NonZero::new(pkid).unwrap()).await;
                }

                peer
            };

            publish(&client, b"payload", qos1).await;
            peer.expect_packet("PUBLISH");
            assert_max_inflight(&client).await;
        });
    }
}

#[test]
fn reconnect_can_fail_many_times() {
    timed(|| async move {
        let (broker, mut client, peer) = persistent_client(64).await;
        lose(&mut client, peer).await;
        let first = publish(&client, b"first", qos1).await;

        // Nothing is listening
        let closed = MockBroker::new().addr();
        let err = client
            .reconnect(closed, CONN_TIMEOUT, persistent())
            .await
            .unwrap_err();
        assert!(err.is_io(), "{err}");

        // Refused by the server
        let accept = broker.accept_later(connack(false, 3));
        let refused = client
            .reconnect(broker.addr(), CONN_TIMEOUT, persistent())
            .await
            .unwrap();
        assert!(!refused.return_code().is_accepted());
        accept.join().unwrap().0.assert_closed();

        // The CONNACK is never sent, or only a part of it
        for bytes in [vec![], vec![0x20, 2]] {
            let accept = broker.accept_later(bytes);
            let err = client
                .reconnect(broker.addr(), Duration::from_millis(100), persistent())
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::StdIo(std::io::ErrorKind::TimedOut));
            accept.join().unwrap().0.assert_closed();
        }

        // Not a CONNACK, and a session with a clean one [MQTT-3.2.2-1]
        for (bytes, connect) in [
            (pingresp(), persistent()),
            (connack(true, 0), persistent().clean_session()),
        ] {
            let accept = broker.accept_later(bytes);
            let res = client.reconnect(broker.addr(), CONN_TIMEOUT, connect).await;
            assert!(res.is_err());
            accept.join().unwrap().0.assert_closed();
        }

        // The CONNECT is not sent, the packets are of another client
        let other = ConnectBuilder::create("other").unwrap();
        assert!(
            client
                .reconnect(broker.addr(), CONN_TIMEOUT, other)
                .await
                .is_err()
        );

        let second = publish(&client, b"second", qos1).await;
        let mut peer = reconnect!(broker, client, persistent(), true);
        assert_publish(&mut peer, first, false, b"first");
        assert_publish(&mut peer, second, false, b"second");
    });
}

#[test]
fn reconnect_after_the_first_connect_failed() {
    timed(|| async move {
        let broker = MockBroker::new();
        let (mut client, mut peer) = broker.client().await;

        // The CONNECT was never sent
        let err = client
            .reconnect(broker.addr(), CONN_TIMEOUT, persistent())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);

        peer.send(&connack(false, 3));
        let refused = client.connect(persistent()).await.unwrap();
        assert!(!refused.return_code().is_accepted());

        let pkid = publish(&client, b"payload", qos1).await;
        let mut peer = reconnect!(broker, client, persistent(), false);
        assert_publish(&mut peer, pkid, false, b"payload");
    });
}

#[test]
fn reconnect_while_connected_is_an_error() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(64).await;

        let err = client
            .reconnect(broker.addr(), CONN_TIMEOUT, persistent())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);

        // The connection is still open
        recv_ping(&mut client, &mut peer).await;
    });
}

/// The application decided to close the connection, so it's final.
#[test]
fn reconnect_after_disconnect_is_an_error() {
    for lost in [false, true] {
        timed(move || async move {
            let (broker, mut client, peer) = persistent_client(64).await;
            if lost {
                lose(&mut client, peer).await;
            }
            client.disconnect().await.unwrap();

            let err = client
                .reconnect(broker.addr(), CONN_TIMEOUT, persistent())
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);

            let pkid = client.reserve_pkid().unwrap();
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
            let err = client.publish(publish).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);
            let err = client.disconnect().await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);
        });
    }
}

#[test]
fn disconnect_stops_a_reconnection() {
    timed(|| async move {
        let (broker, client, peer) = persistent_client(64).await;
        let (mut reader, writer) = client.split();
        lose(&mut reader, peer).await;

        // The CONNACK is never sent
        let accept = broker.accept_later(vec![]);
        let addr = broker.addr();
        let reconnect = tokio::spawn(async move {
            let err = reader
                .reconnect(addr, CONN_TIMEOUT, persistent())
                .await
                .unwrap_err();
            assert!(reader.recv().await.is_err());
            let again = reader
                .reconnect(addr, CONN_TIMEOUT, persistent())
                .await
                .unwrap_err();
            assert_eq!(again.kind(), ErrorKind::Closed);

            err
        });
        let (mut peer, _) = accept.join().unwrap();
        // It's stored also in the meantime
        publish(&writer, b"payload", qos1).await;

        writer.disconnect().await.unwrap();
        peer.assert_closed();
        reconnect.await.unwrap();
    });
}

/// The bytes of the previous connection are not used for the new one.
#[test]
fn partial_packet_is_discarded() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(64).await;

        let bytes = publish_qos1("a/b", 1, false, b"payload");
        peer.send(&bytes[..bytes.len() - 3]);
        lose(&mut client, peer).await;

        let mut peer = reconnect!(broker, client, persistent(), true);
        peer.send(&publish_qos1("a/b", 1, true, b"payload"));
        assert_eq!(recv_and_ack(&mut client).await.1, b"payload");
    });
}

/// A PUBLISH received and not acknowledged is sent again by the server.
#[test]
fn unacked_received_publish_is_received_again() {
    timed(|| async move {
        let (broker, client, mut peer) = persistent_client(64).await;
        let (mut reader, writer) = client.split();

        peer.send(&publish_qos2("a/b", 7, false, b"payload"));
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

        let mut peer = reconnect!(broker, reader, persistent(), true);
        // It's not for a packet of this connection
        assert!(writer.ack(old).await.is_err());

        peer.send(&publish_qos2("a/b", 7, true, b"payload"));
        match reader.recv().await.unwrap() {
            Packet::Publish(publish) => assert_eq!(publish.payload(), b"payload"),
            packet => panic!("unexpected {packet}"),
        }
        writer.ack(old).await.unwrap();
        assert_eq!(peer.expect_packet("PUBREC").pkid(), 7);
    });
}

/// The packet was acknowledged by the last packet received, so it's not sent again.
#[test]
fn acked_packet_is_not_sent_again() {
    timed(|| async move {
        let (broker, mut client, mut peer) = persistent_client(1).await;

        let pkid = publish(&client, b"payload", qos1).await;
        peer.expect_packet("PUBLISH");
        acknowledge(&mut client, &mut peer, pkid).await;
        lose(&mut client, peer).await;

        let mut peer = reconnect!(broker, client, persistent(), true);
        peer.assert_no_packet(SHORT);

        let next = publish(&client, b"next", qos1).await;
        assert_eq!(next, pkid);
        assert_publish(&mut peer, next, false, b"next");
        assert_max_inflight(&client).await;
    });
}

/// [MQTT-3.1.2-23] The keep alive is the one of the last CONNECT.
#[test]
fn keep_alive_after_reconnecting() {
    timed(|| async move {
        let (broker, mut client, peer) = persistent_client(64).await;
        lose(&mut client, peer).await;

        let connect = persistent().keepalive(KeepAlive::from(1));
        let mut peer = reconnect!(broker, client, connect, true);
        let recv = tokio::spawn(async move { client.recv().await.map(drop) });

        for _ in 0..2 {
            let ping = peer.next_packet_raw(Duration::from_millis(1500));
            assert_eq!(ping.expect("PINGREQ").header, 0xC0);
        }

        peer.send(&pingresp());
        recv.await.unwrap().unwrap();
    });
}

/// A PUBLISH that is being written is sent again from the start.
#[test]
fn publish_blocked_on_the_previous_connection() {
    timed(|| async move {
        let (broker, client, peer) = persistent_client(64).await;
        let (mut reader, writer) = client.split();

        let blocked = {
            let writer = writer.clone();
            tokio::spawn(async move { publish(&writer, &vec![0x42; BIG], qos1).await })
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
        assert_eq!(err.kind(), ErrorKind::Closed);

        let read = |mut peer: MockPeer| {
            let publish = peer.next_packet(Duration::from_secs(8)).expect("PUBLISH");

            (peer, publish.publish())
        };
        let accept = broker.accept_later(connack(true, 0));
        let read = std::thread::spawn(move || read(accept.join().unwrap().0));
        reader
            .reconnect(broker.addr(), CONN_TIMEOUT, persistent())
            .await
            .unwrap();
        let ping = tokio::spawn(async move { reader.recv().await.map(drop) });

        let (mut peer, publish) = read.join().unwrap();
        assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), true));
        assert_eq!(publish.payload.len(), BIG);
        peer.send(&pingresp());
        ping.await.unwrap().unwrap();
    });
}

/// Every message accepted is received, in the order of each writer.
#[test]
fn many_writers_during_the_reconnections() {
    const WRITERS: u8 = 4;
    const MESSAGES: u8 = 100;
    /// PUBLISH received before the broker closes the connection.
    const PER_CONNECTION: usize = 45;

    timed(|| async move {
        let (broker, client, mut peer) = persistent_client(8).await;
        let (mut reader, writer) = client.split();
        let addr = broker.addr();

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

        let reader = tokio::spawn(async move {
            let mut reconnections = 0;
            loop {
                while reader.recv().await.is_ok() {}

                match reader.reconnect(addr, CONN_TIMEOUT, persistent()).await {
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

        let (_peer, received) = server.join().unwrap();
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
    });
}

/// The connection is still lost, and it can be opened by another call.
#[test]
fn cancelled_reconnect_can_be_retried() {
    timed(|| async move {
        let (broker, mut client, peer) = persistent_client(64).await;
        lose(&mut client, peer).await;
        let pkid = publish(&client, b"payload", qos1).await;

        for _ in 0..3 {
            // The CONNACK is never sent
            let accept = broker.accept_later(vec![]);
            let reconnect = client.reconnect(broker.addr(), CONN_TIMEOUT, persistent());
            assert!(tokio::time::timeout(SHORT, reconnect).await.is_err());
            accept.join().unwrap().0.assert_closed();
        }

        let mut peer = reconnect!(broker, client, persistent(), true);
        assert_publish(&mut peer, pkid, false, b"payload");
    });
}

/// The bytes left by a future that was dropped are not written to the new connection.
#[test]
fn cancelled_publish_is_not_continued() {
    timed(|| async move {
        let (broker, mut client, peer) = persistent_client(64).await;

        let payload = vec![0x42; BIG];
        let publish = client.publish(PublishBuilder::new("a/b", &payload));
        assert!(tokio::time::timeout(SHORT, publish).await.is_err());
        lose(&mut client, peer).await;

        let mut peer = reconnect!(broker, client, persistent(), true);
        client.disconnect().await.unwrap();
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
    });
}
