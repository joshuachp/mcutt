//! Limits for the packets in flight, and for the size of the packets.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::mcutt_store::{EntryState, MemoryStore, Store};
use mcutt_tokio::{Connection, Options, Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

/// Fixed header, topic length and topic for a remaining length of 2 bytes.
const HEADERS: usize = 1 + 2 + 2 + "a/b".len();

fn max_inflight(max: u16) -> Options {
    Options::new().max_inflight(NonZero::new(max).unwrap())
}

/// The default limit is 64, and the error doesn't change anything.
#[test]
fn default_max_inflight() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let mut pkids = Vec::new();
        for _ in 0..64 {
            pkids.push(send_publish(&client, b"payload", qos1).await);
        }

        let next = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"next").qos(qos1(next));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaxInflight);

        // Not limited
        client
            .publish(PublishBuilder::new("qos0", b"payload"))
            .await
            .unwrap();

        for pkid in &pkids {
            assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
        }
        assert_eq!(peer.expect_packet("PUBLISH").publish().topic, b"qos0");
        peer.assert_no_packet(SHORT);

        peer.send(&puback(pkids[10].get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

        client.publish(publish).await.unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), next.get());
    });
}

/// A PUBLISH with QoS 2 is in flight until the PUBCOMP.
#[test]
fn qos2_is_in_flight_until_the_pubcomp() {
    timed(|| async {
        let (_broker, mut client, mut peer) = client_with(max_inflight(1)).await;

        let first = send_publish(&client, b"payload", qos2).await;
        let next = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"next").qos(qos2(next));

        peer.send(&pubrec(first.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaxInflight);

        peer.send(&pubcomp(first.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));
        client.publish(publish).await.unwrap();
    });
}

/// All the packets are sent again, even if the limit is now lower.
#[test]
fn resent_packets_are_in_flight() {
    timed(|| async {
        let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
        let first = send_publish(&client, &[0x42; 100], qos1).await;
        let second = send_publish(&client, &[0x42; 100], qos1).await;

        let (_broker, mut client, mut peer) = connect_with_options(
            client.into_store(),
            ConnectBuilder::create(CLIENT_ID).unwrap(),
            true,
            // Also smaller than the packets
            max_inflight(1).max_send_size(30),
        )
        .await;
        let next = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"next").qos(qos1(next));

        for pkid in [first, second] {
            let err = client.publish(publish).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::MaxInflight);

            peer.send(&puback(pkid.get()));
            assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
            assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
        }

        client.publish(publish).await.unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), next.get());
    });
}

/// A slot is taken only by a packet that is sent, and freed only by its acknowledgement.
#[test]
fn slots_are_not_lost() {
    timed(|| async {
        let (_broker, mut client, mut peer) = client_with(max_inflight(1)).await;
        let first = client.reserve_pkid().unwrap();
        let next = client.reserve_pkid().unwrap();

        for _ in 0..3 {
            let invalid = PublishBuilder::new("a/#", b"payload").qos(qos1(first));
            let err = client.publish(invalid).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Invalid);
        }

        // The first one, even if it has the DUP flag
        let dup = PublishBuilder::new("a/b", b"payload").qos(PublishQos::AtLeastOnce {
            pkid: first,
            dup: true,
        });
        client.publish(dup).await.unwrap();
        // Now it's sent again
        client.publish(dup).await.unwrap();
        for _ in 0..2 {
            assert_eq!(peer.expect_packet("PUBLISH").pkid(), first.get());
        }

        // Not for a packet in flight, so it's ignored
        peer.send(&puback(next.get()));
        recv_ping(&mut client, &mut peer).await;

        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(next));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaxInflight);

        peer.send(&puback(first.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
        client.publish(publish).await.unwrap();

        // Only one was freed
        let other = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(other));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaxInflight);
    });
}

/// It doesn't wait for a packet that can never be sent.
#[test]
fn writer_does_not_wait_with_an_invalid_pkid() {
    timed(|| async {
        let (_broker, client, _peer) = client_with(max_inflight(1)).await;
        let sent = send_publish(&client, b"payload", qos1).await;
        let (_reader, writer) = client.split();

        for id in [sent, pkid(1000)] {
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(id));
            let err = writer.publish(publish).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Invalid);
        }
    });
}

/// The writer waits for the acknowledgements, and the packets are sent in order.
#[test]
fn writer_waits_in_order() {
    timed(|| async {
        const WAITING: usize = 5;

        let (_broker, client, mut peer) = client_with(max_inflight(1)).await;
        let mut expected = vec![send_publish(&client, b"payload", qos1).await];
        peer.expect_packet("PUBLISH");
        let (mut reader, writer) = client.split();

        let mut waiting = Vec::new();
        for _ in 0..WAITING {
            let pkid = writer.reserve_pkid().unwrap();
            expected.push(pkid);

            let writer = writer.clone();
            waiting.push(tokio::spawn(async move {
                writer
                    .publish(PublishBuilder::new("a/b", b"payload").qos(qos1(pkid)))
                    .await
                    .unwrap();
            }));
            // So they are in order
            peer.assert_no_packet(Duration::from_millis(30));
        }

        // The other packets are not blocked
        peer.send(&publish_qos1("a/b", 9, false, b"payload"));
        let Packet::Publish(publish) = reader.recv().await.unwrap() else {
            panic!("expected a PUBLISH");
        };
        let ack = publish.ack().unwrap();
        writer.ack(ack).await.unwrap();
        assert_eq!(peer.expect_packet("PUBACK").header, 0x40);
        writer
            .publish(PublishBuilder::new("qos0", b"payload"))
            .await
            .unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").publish().topic, b"qos0");

        for ids in expected.windows(2) {
            peer.send(&puback(ids[0].get()));
            assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
            assert_eq!(peer.expect_packet("PUBLISH").pkid(), ids[1].get());
            peer.assert_no_packet(Duration::from_millis(30));
        }

        for handle in waiting {
            handle.await.unwrap();
        }
    });
}

/// A writer doesn't wait for an acknowledgement that can't be received.
#[test]
fn writer_stops_waiting_when_closed() {
    for drop_reader in [false, true] {
        timed(move || async move {
            let (_broker, client, _peer) = client_with(max_inflight(1)).await;
            send_publish(&client, b"payload", qos1).await;
            let (reader, writer) = client.split();
            let pkid = writer.reserve_pkid().unwrap();

            let waiting = tokio::spawn(async move {
                let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
                let err = writer.publish(publish).await.unwrap_err();
                let kind = if drop_reader {
                    ErrorKind::Invalid
                } else {
                    // The connection was lost
                    ErrorKind::MaxInflight
                };
                assert_eq!(err.kind(), kind);

                writer
            });
            std::thread::sleep(SHORT);
            assert!(!waiting.is_finished());

            let writer = if drop_reader {
                drop(reader);

                waiting.await.unwrap()
            } else {
                let recv = tokio::spawn(async move {
                    let mut reader = reader;
                    assert!(reader.recv().await.is_err());

                    reader
                });
                _peer.shutdown();
                // Not dropped, since it could reconnect
                let _reader = recv.await.unwrap();

                waiting.await.unwrap()
            };

            // It was not sent
            let store = writer.into_store().unwrap();
            assert_eq!(store.state(pkid).unwrap(), Some(EntryState::Reserved));
        });
    }
}

/// The store is returned only by the last half.
#[test]
fn split_into_store() {
    timed(|| async {
        let (_broker, client, _peer) = default_client().await;
        let pkid = send_publish(&client, b"payload", qos1).await;
        let (reader, writer) = client.split();

        assert!(writer.clone().into_store().is_none());
        assert!(writer.into_store().is_none());
        let store = reader.into_store().unwrap();
        assert_eq!(store.unacked().unwrap(), [pkid]);
    });
}

/// A packet that is too big is not sent, and the connection is still open.
#[test]
fn max_send_size() {
    timed(|| async {
        const MAX: usize = 1000;

        let (_broker, client, mut peer) = client_with(Options::new().max_send_size(MAX)).await;

        let max = vec![0x42; MAX - HEADERS];
        client
            .publish(PublishBuilder::new("a/b", &max))
            .await
            .unwrap();
        let big = vec![0x42; MAX - HEADERS + 1];
        let err = client
            .publish(PublishBuilder::new("a/b", &big))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);

        let topic = "a".repeat(MAX);
        let filter = SubscribeFilter {
            topic: &topic,
            qos: RequestedQos::AtMostOnce,
        };
        let err = client.subscribe(&[filter]).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);
        let err = client.unsubscribe([topic.as_str()]).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);

        // The identifier can still be used
        let pkid = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", &big).qos(qos1(pkid));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);
        let publish = PublishBuilder::new("a/b", b"small").qos(qos1(pkid));
        client.publish(publish).await.unwrap();

        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, max);
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"small");
    });
}

/// A CONNECT that is too big is not sent.
#[test]
fn max_send_size_for_the_connect() {
    timed(|| async {
        let broker = MockBroker::new();
        let options = Options::new().max_send_size(20);
        let mut client = Connection::create_with_options(
            broker.addr(),
            CONN_TIMEOUT,
            MemoryStore::new(),
            options,
        )
        .await
        .unwrap();
        let mut peer = broker.accept();

        let connect = ConnectBuilder::create(CLIENT_ID).unwrap();
        let err = client.connect(connect).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);
        peer.assert_no_packet(SHORT);
    });
}

/// The default limit is 256 KiB for both the packets sent and received.
#[test]
fn default_max_size() {
    timed(|| async {
        // One more byte for the remaining length
        const MAX: usize = 256 * 1024 - HEADERS - 1;

        let (_broker, mut client, mut peer) = default_client().await;
        let max = vec![0x42; MAX];
        let big = vec![0x42; MAX + 1];

        let err = client
            .publish(PublishBuilder::new("a/b", &big))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);

        let reader = std::thread::spawn({
            let max = max.clone();
            move || {
                assert!(peer.expect_packet("PUBLISH").publish().payload == max);

                peer.send(&publish_qos0("a/b", &big));
                peer.send(&publish_qos0("a/b", &max));
                peer
            }
        });

        client
            .publish(PublishBuilder::new("a/b", &max))
            .await
            .unwrap();
        assert!(recv_publish(&mut client).await.1 == max);
        reader.join().unwrap();
    });
}

/// A PUBLISH that is too big is acknowledged, but not delivered.
#[test]
fn max_receive_size_skips_a_publish() {
    timed(|| async {
        const MAX: usize = 1000;

        let options = Options::new().max_receive_size(MAX);
        let (_broker, mut client, mut peer) = client_with(options).await;

        let max = vec![0x42; MAX - HEADERS];
        let big = vec![0x42; 10 * MAX];
        peer.send(&publish_qos0("a/b", &max));
        // One byte more than the limit
        peer.send(&publish_qos0("a/b", &vec![0x42; MAX - HEADERS + 1]));
        peer.send(&publish_qos1("a/b", 1, false, &big));
        peer.send(&publish_qos2("a/b", 2, false, &big));
        // Sent again
        peer.send(&publish_qos2("a/b", 2, true, &big));
        peer.send(&pubrel(2));
        peer.send(&publish_qos1("a/b", 3, false, b"small"));

        assert_eq!(recv_and_ack(&mut client).await.1, max);
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRel(_)));
        assert_eq!(recv_and_ack(&mut client).await.1, b"small");

        for exp in [(0x40, 1), (0x50, 2), (0x50, 2), (0x70, 2), (0x40, 3)] {
            let pkt = peer.expect_packet("response");
            assert_eq!((pkt.header, pkt.pkid()), exp);
        }
        peer.assert_no_packet(SHORT);
    });
}

/// Only a CONNACK is valid as the first packet.
#[test]
fn big_publish_before_the_connack_is_rejected() {
    timed(|| async {
        let broker = MockBroker::new();
        let options = Options::new().max_receive_size(100);
        let mut client = Connection::create_with_options(
            broker.addr(),
            CONN_TIMEOUT,
            MemoryStore::new(),
            options,
        )
        .await
        .unwrap();
        let mut peer = broker.accept();
        peer.send(&publish_qos0("a/b", &[0x42; 200]));

        let connect = ConnectBuilder::create(CLIENT_ID).unwrap();
        assert!(client.connect(connect).await.is_err());
        peer.expect_packet("CONNECT");
        peer.assert_closed();
    });
}

/// The buffer must have space for the fixed header.
#[test]
fn max_receive_size_too_small() {
    timed(|| async {
        let broker = MockBroker::new();
        let options = Options::new().max_receive_size(4);
        let store = MemoryStore::new();
        let err = Connection::create_with_options(broker.addr(), CONN_TIMEOUT, store, options)
            .await
            .unwrap_err();

        assert_eq!(err.kind(), ErrorKind::Invalid);
    });
}

/// Nothing is sent if the future is dropped while waiting.
#[test]
fn cancelled_publish_is_not_sent() {
    timed(|| async {
        let (_broker, client, mut peer) = client_with(max_inflight(1)).await;
        let first = send_publish(&client, b"payload", qos1).await;
        peer.expect_packet("PUBLISH");
        let (mut reader, writer) = client.split();

        let pkid = writer.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        let res = tokio::time::timeout(SHORT, writer.publish(publish)).await;
        assert!(res.is_err());

        peer.send(&puback(first.get()));
        assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
        peer.assert_no_packet(SHORT);

        writer.publish(publish).await.unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
    });
}

/// The packet is still sent if the future is dropped while writing it, so the slot is taken.
#[test]
fn publish_cancelled_while_writing_keeps_the_slot() {
    timed(|| async {
        const BIG: usize = 64 * 1024 * 1024;

        let options = max_inflight(1).max_send_size(2 * BIG);
        let (_broker, client, mut peer) = client_with(options).await;
        let (mut reader, writer) = client.split();

        let big = writer.reserve_pkid().unwrap();
        let payload = vec![0x42; BIG];
        let publish = PublishBuilder::new("big", &payload).qos(qos1(big));
        let res = tokio::time::timeout(SHORT * 4, writer.publish(publish)).await;
        assert!(res.is_err());

        let next = writer.reserve_pkid().unwrap();
        let waiting = tokio::spawn(async move {
            let publish = PublishBuilder::new("next", b"payload").qos(qos1(next));

            writer.publish(publish).await
        });
        let recv = tokio::spawn(async move {
            assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));

            reader
        });

        let publish = peer.next_packet(CONN_TIMEOUT).expect("big PUBLISH");
        assert_eq!(publish.publish().topic, b"big");
        peer.assert_no_packet(SHORT);
        assert!(!waiting.is_finished());

        peer.send(&puback(big.get()));
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), next.get());
        waiting.await.unwrap().unwrap();
        recv.await.unwrap();
    });
}
