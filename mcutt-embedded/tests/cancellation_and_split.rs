//! Behaviour specific to the async client: dropped futures, and halves used by different tasks.

mod common;

use std::time::Duration;

use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_embedded::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_embedded::{Error, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;
use tokio::time::timeout;

use self::common::*;

/// Bigger than the buffers of the socket, so it can't be written until the peer reads.
const BIG: usize = TX / 4 * 3;
/// Timeout to read a packet of [`BIG`] bytes.
const BIG_WAIT: Duration = Duration::from_secs(8);

/// Publishes a packet that can't be written, and drops the future.
async fn cancel_big_publish(writer: &impl Sender) {
    let payload = vec![0x42; BIG];

    let res = timeout(
        Duration::from_millis(200),
        writer.publish(PublishBuilder::new("big", &payload)),
    )
    .await;

    assert!(res.is_err(), "the publish must be waiting for the peer");
}

/// Free space that could be left by [`fill_buffer`], at the end of the buffer and before the first packet.
const FREE: usize = 60;

/// Fills the buffer, after a packet of [`BIG`] bytes that can't be written.
async fn fill_buffer(writer: &impl Sender) {
    cancel_big_publish(writer).await;

    for size in [60_000, 1000, 20] {
        let payload = vec![0x42; size];

        for _ in 0..(TX / 60_000 + 100) {
            let publish = writer.publish(PublishBuilder::new("fill", &payload));
            assert!(poll_once(publish).await.is_none());
        }
    }
}

/// Reads the packets of [`fill_buffer`], returning the next one.
async fn read_buffer(peer: &mut AsyncPeer) -> RawPacket {
    assert_big(peer.next_packet(BIG_WAIT).await);

    loop {
        let packet = peer.expect_packet("after the buffer").await;
        if packet.header & 0xF0 != 0x30 || packet.clone().publish().topic != b"fill" {
            return packet;
        }
    }
}

/// Sends PUBREL packets until the client stops receiving them, returning how many were sent and received.
///
/// The number depends on the bytes that the system accepts, so it's not limited. But the client must stop, or
/// this never ends.
async fn send_until_stopped(
    peer: &mut AsyncPeer,
    reader: &mut impl Receiver<Error = Error>,
    batch: &[u8],
) -> (usize, usize) {
    let (mut sent, mut received) = (0, 0);

    loop {
        peer.send(batch).await;
        sent += batch.len() / 4;
        // For the timeout of the test
        tokio::task::yield_now().await;

        while received < sent {
            let Ok(pkt) = timeout(SHORT, reader.recv()).await else {
                return (sent, received);
            };
            assert!(matches!(pkt.unwrap(), Packet::PubRel(_)));
            received += 1;
        }
    }
}

fn assert_big(packet: Option<RawPacket>) {
    let publish = packet.expect("big PUBLISH").publish();

    assert_eq!(publish.topic, b"big");
    assert_eq!(publish.payload.len(), BIG);
    assert!(publish.payload == vec![0x42; BIG]);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_recv_loses_nothing() {
    let (_broker, mut client, peer) = default_client().await;

    let mut bytes = Vec::new();
    for i in 0..20u8 {
        bytes.extend(publish_qos0("a/b", &[i; 40]));
    }
    bytes.extend(publish_qos2("a/b", 9, false, b"qos2"));

    let sender = peer.send_slowly(bytes, 7, Duration::from_millis(2));

    let mut payloads = Vec::new();
    let mut cancelled = 0;
    while payloads.len() < 21 {
        let ack = match timeout(Duration::from_millis(1), client.recv()).await {
            Ok(pkt) => {
                let pkt = pkt.unwrap();
                let Packet::Publish(publish) = pkt else {
                    panic!("expected PUBLISH, got {pkt}");
                };
                payloads.push(publish.payload().to_vec());

                publish.ack()
            }
            Err(_) => {
                cancelled += 1;

                None
            }
        };

        ack_publish(&client, ack).await;
    }

    let mut expected: Vec<_> = (0..20u8).map(|i| vec![i; 40]).collect();
    expected.push(b"qos2".to_vec());
    assert_eq!(payloads, expected);
    assert!(cancelled > 0, "no recv was cancelled");

    let mut peer = sender.await.unwrap();
    let rec = peer.expect_packet("PUBREC").await;
    assert_eq!((rec.header, rec.pkid()), (0x50, 9));
    peer.assert_no_packet(SHORT).await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_is_completed_by_the_next_packet() {
    let (_broker, client, mut peer) = default_client().await;
    let (_reader, writer) = split(client);

    cancel_big_publish(&writer).await;

    let next = tokio::spawn(async move {
        writer
            .publish(PublishBuilder::new("next", b"payload"))
            .await
            .unwrap();

        writer
    });

    assert_big(peer.next_packet(BIG_WAIT).await);
    assert_eq!(
        peer.expect_packet("next PUBLISH").await.publish().topic,
        b"next"
    );

    next.await.unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_is_completed_by_recv() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    cancel_big_publish(&writer).await;

    let recv = tokio::spawn(async move { reader.recv().await.map(|pkt| pkt.to_string()) });

    assert_big(peer.next_packet(BIG_WAIT).await);

    peer.send(&pingresp()).await;
    recv.await.unwrap().unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_can_be_retried_with_the_same_pkid() {
    let (_broker, client, mut peer) = default_client().await;
    let (_reader, writer) = split(client);

    // The next packet has to wait for the space
    fill_buffer(&writer).await;

    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", &[0x42; FREE]).qos(qos1(pkid));
    assert!(timeout(SHORT, writer.publish(publish)).await.is_err());

    let retry = tokio::spawn(async move {
        // It was not sent
        writer.publish(publish).await.unwrap();
        // Already sent
        assert!(writer.publish(publish).await.is_err());

        writer
    });

    assert_eq!(read_buffer(&mut peer).await.pkid(), pkid.get());
    let _writer = retry.await.unwrap();
    peer.assert_no_packet(SHORT).await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn recv_is_not_blocked_by_a_publish() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    let publish = tokio::spawn({
        async move {
            let payload = vec![0x42; BIG];

            writer.publish(PublishBuilder::new("big", &payload)).await
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!publish.is_finished());

    // The PUBCOMP can't be written, but the packets are still received
    peer.send(&pubrel(7)).await;
    peer.send(&publish_qos0("a/b", b"payload")).await;

    assert!(matches!(reader.recv().await.unwrap(), Packet::PubRel(_)));
    let Packet::Publish(received) = reader.recv().await.unwrap() else {
        panic!("expected PUBLISH");
    };
    assert_eq!(received.payload(), b"payload");

    // The response is written after the PUBLISH, not inside of it
    assert_big(peer.next_packet(BIG_WAIT).await);
    let comp = peer.expect_packet("PUBCOMP").await;
    assert_eq!((comp.header, comp.pkid()), (0x70, 7));

    publish.await.unwrap().unwrap();
}

/// The responses stored for a peer that doesn't read them are limited.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn recv_waits_when_too_many_responses_are_not_written() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    // The PUBCOMP packets are stored after it
    fill_buffer(&writer).await;

    const LIMIT: usize = 16;
    const BATCH: usize = 10 * LIMIT;
    let batch = pubrel(7).repeat(BATCH);

    let (sent, received) = send_until_stopped(&mut peer, &mut reader, &batch).await;
    assert!(received >= LIMIT, "received {received} packets");

    // It continues after the peer reads
    let recv = tokio::spawn(async move {
        for _ in received..sent {
            reader.recv().await.unwrap();
        }
        // The last responses could still have to be written
        assert!(matches!(reader.recv().await.unwrap(), Packet::PingResp(_)));
    });
    assert_eq!(read_buffer(&mut peer).await.header, 0x70);
    for _ in 1..sent {
        assert_eq!(peer.expect_packet("PUBCOMP").await.header, 0x70);
    }
    peer.send(&pingresp()).await;
    recv.await.unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_wakes_the_reader() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    let recv = tokio::spawn(async move { reader.recv().await.is_err() });
    tokio::time::sleep(SHORT).await;
    assert!(!recv.is_finished());

    writer.disconnect().await.unwrap();

    assert!(recv.await.unwrap());
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn close_wakes_a_blocked_publish() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    let publish = tokio::spawn(async move {
        let payload = vec![0x42; BIG];

        writer.publish(PublishBuilder::new("big", &payload)).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Protocol violation
    peer.send(&connack(false, 0)).await;
    assert!(reader.recv().await.is_err());

    assert!(publish.await.unwrap().is_err());
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_dropped_before_sending_can_be_retried() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    // The responses don't fit in the buffer, so the DISCONNECT waits for them
    const RESPONSES: usize = 16;
    fill_buffer(&writer).await;
    peer.send(&pubrel(7).repeat(RESPONSES)).await;
    for _ in 0..RESPONSES {
        reader.recv().await.unwrap();
    }
    assert!(timeout(SHORT, writer.disconnect()).await.is_err());

    // Dropped before the DISCONNECT was sent, the connection is still usable
    let next = tokio::spawn(async move { writer.disconnect().await });
    assert_eq!(read_buffer(&mut peer).await.header, 0x70);
    for _ in 1..RESPONSES {
        assert_eq!(peer.expect_packet("PUBCOMP").await.header, 0x70);
    }
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    next.await.unwrap().unwrap();
}

/// All the futures must be [`Send`], or this doesn't compile.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn futures_can_be_spawned() {
    let task = tokio::spawn(async {
        let (_broker, mut client, mut peer) = default_client().await;

        client
            .subscribe(&[SubscribeFilter {
                topic: "a/b",
                qos: RequestedQos::AtLeastOnce,
            }])
            .await
            .unwrap();
        client.unsubscribe(["a/b"]).await.unwrap();

        peer.send(&publish_qos1("a/b", 1, false, b"payload")).await;
        recv_and_ack(&mut client).await;

        client.disconnect().await.unwrap();
    });

    task.await.unwrap();
}

/// The packets are written one at a time, also with many futures.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn many_writers_do_not_interleave() {
    const TASKS: u8 = 16;
    const MESSAGES: usize = 50;

    let (_broker, client, mut peer) = default_client().await;
    let (_reader, writer) = split(client);

    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..TASKS {
        tasks.spawn(async move {
            let payload = [i; 3000];

            for _ in 0..MESSAGES {
                writer
                    .publish(PublishBuilder::new("a/b", &payload))
                    .await
                    .unwrap();
            }
        });
    }

    let mut received = [0; TASKS as usize];
    for _ in 0..usize::from(TASKS) * MESSAGES {
        let publish = peer.expect_packet("PUBLISH").await.publish();
        let task = publish.payload[0];

        assert_eq!(publish.payload, [task; 3000]);
        received[usize::from(task)] += 1;
    }

    assert_eq!(received, [MESSAGES; TASKS as usize]);
    tasks.join_all().await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_is_completed_by_a_recv_already_waiting() {
    let (_broker, client, mut peer) = default_client().await;
    let (mut reader, writer) = split(client);

    // In another task, so it's polled only if it's woken up
    let recv = tokio::spawn(async move { reader.recv().await.map(|pkt| pkt.to_string()) });
    tokio::time::sleep(SHORT).await;

    cancel_big_publish(&writer).await;

    assert_big(peer.next_packet(BIG_WAIT).await);

    peer.send(&pingresp()).await;
    recv.await.unwrap().unwrap();
}
