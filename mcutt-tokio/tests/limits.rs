//! Limits for the packets in flight, and for the size of the packets.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::mcutt_store::{EntryState, MemoryStore, Store};
use mcutt_tokio::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// Fixed header, topic length and topic for a remaining length of 2 bytes.
const HEADERS: usize = 1 + 2 + 2 + "a/b".len();

fn max_inflight(max: u16) -> Options {
    Options::new().max_inflight(NonZero::new(max).unwrap())
}

/// The default limit is 64, and the error doesn't change anything.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn default_max_inflight() {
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
        assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
    }
    assert_eq!(peer.expect_packet("PUBLISH").await.publish().topic, b"qos0");
    peer.assert_no_packet(SHORT).await;

    peer.send(&puback(pkids[10].get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

    client.publish(publish).await.unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), next.get());
}

/// A PUBLISH with QoS 2 is in flight until the PUBCOMP.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn qos2_is_in_flight_until_the_pubcomp() {
    let (_broker, mut client, mut peer) = client_with(max_inflight(1)).await;

    let first = send_publish(&client, b"payload", qos2).await;
    let next = client.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"next").qos(qos2(next));

    peer.send(&pubrec(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    let err = client.publish(publish).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::MaxInflight);

    peer.send(&pubcomp(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));
    client.publish(publish).await.unwrap();
}

/// All the packets are sent again, even if the limit is now lower.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn resent_packets_are_in_flight() {
    let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
    let first = send_publish(&client, &[0x42; 100], qos1).await;
    let second = send_publish(&client, &[0x42; 100], qos1).await;

    let (_broker, mut client, mut peer) = connect_with_store(
        client.into_store().await,
        // Also smaller than the packets
        builder().options(max_inflight(1).max_send_size(30)),
        true,
    )
    .await;
    let next = client.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"next").qos(qos1(next));

    for pkid in [first, second] {
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaxInflight);

        peer.send(&puback(pkid.get())).await;
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
        assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
    }

    client.publish(publish).await.unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), next.get());
}

/// A slot is taken only by a packet that is sent, and freed only by its acknowledgement.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slots_are_not_lost() {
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
        assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), first.get());
    }

    // Not for a packet in flight, so it's ignored
    peer.send(&puback(next.get())).await;
    recv_ping(&mut client, &mut peer).await;

    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(next));
    let err = client.publish(publish).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::MaxInflight);

    peer.send(&puback(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
    client.publish(publish).await.unwrap();

    // Only one was freed
    let other = client.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(other));
    let err = client.publish(publish).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::MaxInflight);
}

/// It doesn't wait for a packet that can never be sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn writer_does_not_wait_with_an_invalid_pkid() {
    let (_broker, client, _peer) = client_with(max_inflight(1)).await;
    let sent = send_publish(&client, b"payload", qos1).await;
    let (_reader, writer) = client.split();

    for id in [sent, pkid(1000)] {
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(id));
        let err = writer.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
    }
}

/// Each acknowledgement lets one of the writers continue.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn writers_wait_for_a_slot() {
    const WAITING: usize = 5;

    let (_broker, client, mut peer) = client_with(max_inflight(1)).await;
    let mut acked = send_publish(&client, b"payload", qos1).await.get();
    peer.expect_packet("PUBLISH").await;
    let (mut reader, writer) = client.split();

    let mut waiting = Vec::new();
    let mut expected = Vec::new();
    for _ in 0..WAITING {
        let pkid = writer.reserve_pkid().unwrap();
        expected.push(pkid.get());

        let writer = writer.clone();
        waiting.push(tokio::spawn(async move {
            writer
                .publish(PublishBuilder::new("a/b", b"payload").qos(qos1(pkid)))
                .await
                .unwrap();
        }));
    }

    peer.assert_no_packet(SHORT).await;

    // The other packets are not blocked
    peer.send(&publish_qos1("a/b", 9, false, b"payload")).await;
    let Packet::Publish(publish) = reader.recv().await.unwrap() else {
        panic!("expected a PUBLISH");
    };
    let ack = publish.ack().unwrap();
    writer.ack(ack).await.unwrap();
    assert_eq!(peer.expect_packet("PUBACK").await.header, 0x40);
    writer
        .publish(PublishBuilder::new("qos0", b"payload"))
        .await
        .unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.publish().topic, b"qos0");

    // One for each acknowledgement, the order is not guaranteed
    let mut received = Vec::new();
    for _ in 0..WAITING {
        peer.send(&puback(acked)).await;
        assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
        acked = peer.expect_packet("PUBLISH").await.pkid();
        received.push(acked);
        peer.assert_no_packet(Duration::from_millis(30)).await;
    }
    received.sort_unstable();
    assert_eq!(received, expected);

    for handle in waiting {
        handle.await.unwrap();
    }
}

/// A writer doesn't wait for an acknowledgement that can't be received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn writer_stops_waiting_when_closed() {
    for drop_reader in [false, true] {
        let (_broker, client, peer) = client_with(max_inflight(1)).await;
        send_publish(&client, b"payload", qos1).await;
        let (mut reader, writer) = client.split();
        let other = writer.clone();
        let pkid = writer.reserve_pkid().unwrap();

        let waiting = tokio::spawn(async move {
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
            let err = writer.publish(publish).await.unwrap_err();

            (writer, err.kind())
        });
        tokio::time::sleep(SHORT).await;
        assert!(!waiting.is_finished());

        let (writer, kind) = if drop_reader {
            drop(reader);

            waiting.await.unwrap()
        } else {
            // It could reconnect, until the application closes the client
            peer.shutdown();
            assert!(reader.recv().await.is_err());
            tokio::time::sleep(SHORT).await;
            assert!(!waiting.is_finished());
            other.disconnect().await.unwrap();
            drop(reader);

            waiting.await.unwrap()
        };
        let expected = if drop_reader {
            ErrorKind::Invalid
        } else {
            ErrorKind::Closed
        };
        assert_eq!(kind, expected);
        drop(other);

        // It was not sent
        let store = writer.into_store().await.unwrap();
        assert_eq!(store.state(pkid).unwrap(), Some(EntryState::Reserved));
    }
}

/// The store is returned only by the last half.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn split_into_store() {
    let (_broker, client, _peer) = default_client().await;
    let pkid = send_publish(&client, b"payload", qos1).await;
    let (reader, writer) = client.split();

    assert!(writer.clone().into_store().await.is_none());
    assert!(writer.into_store().await.is_none());
    let store = reader.into_store().await.unwrap();
    assert_eq!(unacked(&store), [pkid]);
}

/// A packet that is too big is not sent, and the connection is still open.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_send_size() {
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

    assert_eq!(peer.expect_packet("PUBLISH").await.publish().payload, max);
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"small"
    );
}

/// A CONNECT that is too big is not sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_send_size_for_the_connect() {
    let options = Options::new().max_send_size(20);
    let err = builder()
        .store(MemoryStore::new())
        .options(options)
        .build()
        .unwrap_err();

    assert_eq!(err.kind(), ErrorKind::PacketTooBig);
}

/// The default limit is 64 KiB for the packets sent, and 256 KiB for the ones received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn default_max_size() {
    // One more byte for the remaining length
    const MAX: usize = 64 * 1024 - HEADERS - 1;
    const MAX_RECEIVE: usize = 256 * 1024 - HEADERS - 1;

    let (_broker, mut client, mut peer) = default_client().await;
    let max = vec![0x42; MAX];
    let big = vec![0x42; MAX + 1];

    let err = client
        .publish(PublishBuilder::new("a/b", &big))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PacketTooBig);

    let reader = tokio::spawn({
        let max = max.clone();
        async move {
            assert!(peer.expect_packet("PUBLISH").await.publish().payload == max);

            peer.send(&publish_qos0("a/b", &[0x42; MAX_RECEIVE + 1]))
                .await;
            peer.send(&publish_qos0("a/b", &[0x42; MAX_RECEIVE])).await;
            peer
        }
    });

    client
        .publish(PublishBuilder::new("a/b", &max))
        .await
        .unwrap();
    assert_eq!(recv_publish(&mut client).await.1.len(), MAX_RECEIVE);
    reader.await.unwrap();
}

/// A PUBLISH that is too big is acknowledged, but not delivered.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_receive_size_skips_a_publish() {
    const MAX: usize = 1000;

    let options = Options::new().max_receive_size(MAX);
    let (_broker, mut client, mut peer) = client_with(options).await;

    let max = vec![0x42; MAX - HEADERS];
    let big = vec![0x42; 10 * MAX];
    peer.send(&publish_qos0("a/b", &max)).await;
    // One byte more than the limit
    peer.send(&publish_qos0("a/b", &vec![0x42; MAX - HEADERS + 1]))
        .await;
    peer.send(&publish_qos1("a/b", 1, false, &big)).await;
    peer.send(&publish_qos2("a/b", 2, false, &big)).await;
    // Sent again
    peer.send(&publish_qos2("a/b", 2, true, &big)).await;
    peer.send(&pubrel(2)).await;
    peer.send(&publish_qos1("a/b", 3, false, b"small")).await;

    assert_eq!(recv_and_ack(&mut client).await.1, max);
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRel(_)));
    assert_eq!(recv_and_ack(&mut client).await.1, b"small");

    for exp in [(0x40, 1), (0x50, 2), (0x50, 2), (0x70, 2), (0x40, 3)] {
        let pkt = peer.expect_packet("response").await;
        assert_eq!((pkt.header, pkt.pkid()), exp);
    }
    peer.assert_no_packet(SHORT).await;
}

/// Only a CONNACK is valid as the first packet.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn big_publish_before_the_connack_is_rejected() {
    let builder = builder().options(Options::new().max_receive_size(100));
    let (res, mut peer) = connect_answered(builder, publish_qos0("a/b", &[0x42; 200])).await;

    assert!(res.is_err());
    peer.assert_closed().await;
}

/// The buffer must have space for the fixed header.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn max_receive_size_too_small() {
    let options = Options::new().max_receive_size(4);
    let err = builder()
        .store(MemoryStore::new())
        .options(options)
        .build()
        .unwrap_err();

    assert_eq!(err.kind(), ErrorKind::Invalid);
}

/// Nothing is sent if the future is dropped while waiting.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_is_not_sent() {
    let (_broker, client, mut peer) = client_with(max_inflight(1)).await;
    let first = send_publish(&client, b"payload", qos1).await;
    peer.expect_packet("PUBLISH").await;
    let (mut reader, writer) = client.split();

    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
    let res = tokio::time::timeout(SHORT, writer.publish(publish)).await;
    assert!(res.is_err());

    peer.send(&puback(first.get())).await;
    assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
    peer.assert_no_packet(SHORT).await;

    writer.publish(publish).await.unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
}

/// The packet is still sent if the future is dropped while writing it, so the slot is taken.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_cancelled_while_writing_keeps_the_slot() {
    const BIG: usize = 32 * 1024 * 1024;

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

    let publish = peer.next_packet(CONN_TIMEOUT).await.expect("big PUBLISH");
    assert_eq!(publish.publish().topic, b"big");
    peer.assert_no_packet(SHORT).await;
    assert!(!waiting.is_finished());

    peer.send(&puback(big.get())).await;
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), next.get());
    waiting.await.unwrap().unwrap();
    recv.await.unwrap();
}
