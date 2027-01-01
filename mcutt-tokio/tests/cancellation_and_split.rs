//! Behaviour specific to the async client: dropped futures, and halves used by different tasks.

mod common;

use std::num::NonZero;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::{MemoryStore, Options, Receiver, SendBuffer, Sender, WriterHalf};
use pretty_assertions::assert_eq;
use rstest::rstest;
use tokio::time::timeout;

use self::common::*;

/// Bigger than the buffers of the socket, so it can't be written until the peer reads.
const BIG: usize = 32 * 1024 * 1024;
/// Timeout to read a packet of [`BIG`] bytes.
const BIG_WAIT: Duration = Duration::from_secs(8);

/// Read buffer of the clients.
const BUFFER: usize = 8 * 1024;

/// Connects a client that can send a packet of [`BIG`] bytes, and any number of them.
async fn big_client() -> (AsyncBroker, Client, AsyncPeer) {
    let options = Options::new()
        .max_send_size(2 * BIG)
        .max_receive_size(BUFFER)
        .max_inflight(std::num::NonZero::<u16>::MAX);

    client_with(options).await
}

/// Publishes a packet that can't be written, and drops the future.
async fn cancel_big_publish(writer: &WriterHalf) {
    let payload = vec![0x42; BIG];

    let res = timeout(
        Duration::from_millis(200),
        writer.publish(PublishBuilder::new("big", &payload)),
    )
    .await;

    assert!(res.is_err(), "the publish must be waiting for the peer");
}

/// Connects a client with a buffer for two packets of [`BIG`] bytes.
async fn small_buffer_client() -> (AsyncBroker, Client, AsyncPeer) {
    let options = Options::new()
        .max_send_size(BIG + 100)
        .send_buffer(SendBuffer::MIN)
        .max_receive_size(BUFFER);

    client_with(options).await
}

/// Fills the buffer of [`small_buffer_client`], after a packet of [`BIG`] bytes that can't be written.
///
/// The system can accept more bytes later even if the peer never reads, for example on macOS. So the free
/// space is not known, a test can only expect that it's a lot less than [`BIG`].
async fn fill_buffer(writer: &WriterHalf) {
    cancel_big_publish(writer).await;

    for size in [60_000, 1000] {
        let payload = vec![0x42; size];

        for _ in 0..(2 * BIG / 60_000 + 200) {
            let publish = writer.publish(PublishBuilder::new("fill", &payload));
            assert!(poll_once(publish).await.is_none());
        }
    }
}

/// Reads the packets of [`fill_buffer`], returning the next one.
async fn read_buffer(peer: &mut AsyncPeer) -> RawPacket {
    assert_big(peer.next_packet(BIG_WAIT).await);

    loop {
        let packet = peer.next_packet(BIG_WAIT).await.expect("after the buffer");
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
    reader: &mut impl Receiver,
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
    let (_broker, mut client, peer) = big_client().await;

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
    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();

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
    let (_broker, client, mut peer) = big_client().await;
    let (mut reader, writer) = client.split();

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
    let (_broker, client, mut peer) = small_buffer_client().await;
    let (_reader, writer) = client.split();

    // The next packet has to wait for the space
    fill_buffer(&writer).await;

    let pkid = writer.reserve_pkid().unwrap();
    let payload = vec![0x42; BIG / 2];
    let publish = PublishBuilder::new("a/b", &payload).qos(qos1(pkid));
    assert!(timeout(SHORT, writer.publish(publish)).await.is_err());

    let retry = tokio::spawn(async move {
        let publish = PublishBuilder::new("a/b", &payload).qos(qos1(pkid));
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
async fn store_is_returned_by_the_last_half() {
    let (_broker, client, _peer) = big_client().await;

    let pkid = send_publish(&client, b"payload", qos1).await;
    let (reader, writer) = client.split();

    assert!(writer.clone().into_store().await.is_none());
    assert!(reader.into_store().await.is_none());

    let store = writer.into_store().await.unwrap();
    assert_eq!(unacked(&store), [pkid]);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn recv_is_not_blocked_by_a_publish() {
    let (_broker, client, mut peer) = big_client().await;
    let (mut reader, writer) = client.split();

    let publish = tokio::spawn({
        let writer = writer.clone();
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
    let (_broker, client, mut peer) = small_buffer_client().await;
    let (mut reader, writer) = client.split();

    // The PUBCOMP packets are stored after it
    fill_buffer(&writer).await;

    const LIMIT: usize = 16 * 1024;
    const BATCH: usize = LIMIT + BUFFER;
    let batch = pubrel(7).repeat(BATCH);

    let (sent, received) = send_until_stopped(&mut peer, &mut reader, &batch).await;
    assert!(received >= LIMIT, "received {received} packets");

    // It continues after the peer reads
    let recv = tokio::spawn(async move {
        for _ in received..sent {
            reader.recv().await.unwrap();
        }
        // The last responses still have to be written
        reader.recv().await.map(drop)
    });
    assert_eq!(read_buffer(&mut peer).await.header, 0x70);
    for _ in 1..sent {
        assert_eq!(peer.expect_packet("PUBCOMP").await.header, 0x70);
    }
    peer.shutdown();
    assert!(recv.await.unwrap().is_err());
}

/// The packets already read are not returned while their responses can't be stored.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn buffered_packets_wait_for_the_responses() {
    const LIMIT: usize = 16 * 1024;
    const BATCH: usize = 50_000;
    let pkids = || (1..=u16::MAX).take(BATCH);
    let batch: Vec<_> = pkids().flat_map(pubrel).collect();

    // All the packets of a batch fit in the read buffer
    let options = Options::new()
        .max_send_size(BIG + 100)
        .send_buffer(SendBuffer::MIN);
    let (_broker, client, mut peer) = client_with(options).await;
    let (mut reader, writer) = client.split();
    fill_buffer(&writer).await;

    let (sent, received) = send_until_stopped(&mut peer, &mut reader, &batch).await;
    assert!(received >= LIMIT, "received {received} packets");

    let recv = tokio::spawn(async move {
        for _ in received..sent {
            reader.recv().await.unwrap();
        }
        // The last responses still have to be written
        reader.recv().await.map(drop)
    });
    // Nothing was lost by dropping the future
    let mut expected = pkids().cycle().take(sent);
    let first = read_buffer(&mut peer).await;
    assert_eq!((first.header, Some(first.pkid())), (0x70, expected.next()));
    for pkid in expected {
        let packet = peer.expect_packet("PUBCOMP").await;
        assert_eq!((packet.header, packet.pkid()), (0x70, pkid));
    }
    peer.shutdown();
    assert!(recv.await.unwrap().is_err());
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn many_writers_keep_their_order() {
    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();

    assert_writers_in_order(writer, &mut peer).await;
}

/// It's written by the other task, without receiving or sending other packets.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_publish_during_a_write_is_sent() {
    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();

    for _ in 0..500 {
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

        let other = tokio::spawn({
            let (writer, barrier) = (writer.clone(), barrier.clone());
            async move {
                barrier.wait().await;
                writer
                    .publish(PublishBuilder::new("other", &[0x42; 30_000]))
                    .await
                    .unwrap();
            }
        });
        let cancelled = tokio::spawn({
            let writer = writer.clone();
            async move {
                barrier.wait().await;
                let publish = writer.publish(PublishBuilder::new("cancelled", b"payload"));
                let _ = timeout(Duration::ZERO, publish).await;
            }
        });

        let mut topics = [
            peer.expect_packet("PUBLISH").await.publish().topic,
            peer.expect_packet("PUBLISH").await.publish().topic,
        ];
        topics.sort();
        assert_eq!(topics, [b"cancelled".to_vec(), b"other".to_vec()]);
        other.await.unwrap();
        cancelled.await.unwrap();
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn many_writers_do_not_interleave() {
    const TASKS: u8 = 8;
    const MESSAGES: usize = 100;

    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();

    let tasks: Vec<_> = (0..TASKS)
        .map(|i| {
            let writer = writer.clone();

            tokio::spawn(async move {
                let payload = vec![i; 3000];

                for _ in 0..MESSAGES {
                    let pkid = writer.reserve_pkid().unwrap();

                    writer
                        .publish(PublishBuilder::new("a/b", &payload).qos(qos1(pkid)))
                        .await
                        .unwrap();
                }
            })
        })
        .collect();

    let mut received = [0; TASKS as usize];
    let mut pkids = Vec::new();
    for _ in 0..usize::from(TASKS) * MESSAGES {
        let publish = peer.expect_packet("PUBLISH").await.publish();
        let task = publish.payload[0];

        assert_eq!(publish.payload, vec![task; 3000]);
        received[usize::from(task)] += 1;
        pkids.extend(publish.pkid);
    }

    assert_eq!(received, [MESSAGES; TASKS as usize]);
    // No identifier is reused, since there was no PUBACK
    pkids.sort_unstable();
    pkids.dedup();
    assert_eq!(pkids.len(), usize::from(TASKS) * MESSAGES);

    for task in tasks {
        task.await.unwrap();
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_wakes_the_reader() {
    let (_broker, client, mut peer) = big_client().await;
    let (mut reader, writer) = client.split();

    let recv = tokio::spawn(async move { reader.recv().await.is_err() });
    tokio::time::sleep(SHORT).await;
    assert!(!recv.is_finished());

    writer.disconnect().await.unwrap();

    assert!(recv.await.unwrap());
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    peer.assert_closed().await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn close_wakes_a_blocked_publish() {
    let (_broker, client, mut peer) = big_client().await;
    let (mut reader, writer) = client.split();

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
    let options = Options::new().max_send_size(2 * BIG);
    let (_broker, client, peer) =
        connect_with_store(MemoryStore::new(), builder().options(options), false).await;
    let payload = vec![0x42; BIG];
    for _ in 0..3 {
        let qos = qos1(client.reserve_pkid().unwrap());
        let publish = client.publish(PublishBuilder::new("big", &payload).qos(qos));
        assert!(timeout(SHORT, publish).await.is_err());
    }
    drop(peer);

    // They don't fit in the buffer, so the DISCONNECT waits for them
    let options = Options::new()
        .max_send_size(BIG + 100)
        .send_buffer(SendBuffer::MIN);
    let (_broker, client, mut peer) =
        connect_with_store(client.into_store().await, builder().options(options), true).await;
    let (_reader, writer) = client.split();
    let res = timeout(SHORT, writer.disconnect()).await;
    assert!(res.is_err(), "{res:?}");

    // Dropped before the DISCONNECT was sent, the connection is still usable
    let next = tokio::spawn(async move { writer.disconnect().await });
    for _ in 0..3 {
        assert_big(peer.next_packet(BIG_WAIT).await);
    }
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    next.await.unwrap().unwrap();
    peer.assert_closed().await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_connect_closes_the_connection() {
    let broker = AsyncBroker::new();
    let mut client = builder().store(MemoryStore::new()).build().unwrap();
    let url = url(&broker);

    // The CONNACK is never sent
    let accept = broker.accept_later(vec![]);
    assert!(timeout(SHORT, client.connect(&url)).await.is_err());
    accept.await.unwrap().0.assert_closed().await;

    // It can connect again
    let accept = broker.accept_later(connack(false, 0));
    client.connect(&url).await.unwrap();
    recv_ping(&mut client, &mut accept.await.unwrap().0).await;
}

/// The other futures are not polled while a branch of the `select!` is running.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn paused_publish_does_not_block_the_others() {
    let (_broker, client, mut peer) = big_client().await;
    let (mut reader, writer) = client.split();

    let task = tokio::spawn(async move {
        let payload = vec![0x42; BIG];
        let mut publish = std::pin::pin!(writer.publish(PublishBuilder::new("big", &payload)));

        loop {
            tokio::select! {
                res = &mut publish => return res.unwrap(),
                packet = reader.recv() => {
                    let Packet::Publish(received) = packet.unwrap() else {
                        panic!("expected PUBLISH");
                    };

                    writer.ack(received.ack().unwrap()).await.unwrap();
                    writer
                        .publish(PublishBuilder::new("reply", b"payload"))
                        .await
                        .unwrap();
                }
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!task.is_finished());

    peer.send(&publish_qos1("a/b", 1, false, b"payload")).await;
    // The branch must be already running when the peer reads
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_big(peer.next_packet(BIG_WAIT).await);
    let ack = peer.expect_packet("PUBACK").await;
    assert_eq!((ack.header, ack.pkid()), (0x40, 1));
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().topic,
        b"reply"
    );
    task.await.unwrap();
}

/// Publishes small packets until the socket is full, returning how many the peer will receive.
///
/// The last one is still in the queue, that has space for other ones.
async fn fill_socket(writer: &WriterHalf) -> usize {
    let payload = vec![0x42; 64 * 1024];
    let mut count = 1;

    while timeout(SHORT, writer.publish(PublishBuilder::new("fill", &payload)))
        .await
        .is_ok()
    {
        count += 1;
    }

    count
}

async fn read_fill(peer: &mut AsyncPeer, count: usize) {
    for _ in 0..count {
        assert_eq!(peer.expect_packet("PUBLISH").await.publish().topic, b"fill");
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn waiting_packets_keep_their_order() {
    const COUNT: u8 = 50;

    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();
    let fill = fill_socket(&writer).await;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let payloads: Vec<_> = (0..COUNT).map(|i| [i]).collect();
        let mut waiting = Vec::new();
        for payload in &payloads {
            let mut publish = Box::pin(writer.publish(PublishBuilder::new("a/b", payload)));
            assert!(timeout(Duration::ZERO, &mut publish).await.is_err());
            waiting.push(publish);
        }
        tx.send(()).unwrap();

        // The order is the one of the calls, also if the first ones are not polled
        for publish in waiting.into_iter().rev() {
            publish.await.unwrap();
        }
    });
    rx.await.unwrap();

    read_fill(&mut peer, fill).await;
    for i in 0..COUNT {
        assert_eq!(peer.expect_packet("PUBLISH").await.publish().payload, [i]);
    }
    task.await.unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_in_the_queue_is_sent_once() {
    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();
    let fill = fill_socket(&writer).await;

    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
    assert!(timeout(SHORT, writer.publish(publish)).await.is_err());
    // Already accepted
    assert!(writer.publish(publish).await.is_err());
    assert!(writer.release_pkid(pkid).is_err());

    let next = tokio::spawn(async move {
        writer
            .publish(PublishBuilder::new("next", b"payload"))
            .await
            .unwrap();

        writer
    });
    read_fill(&mut peer, fill).await;
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
    assert_eq!(peer.expect_packet("PUBLISH").await.publish().topic, b"next");
    let _writer = next.await.unwrap();
    peer.assert_no_packet(SHORT).await;
}

/// The memory used by the futures that are dropped is limited.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn queue_is_limited() {
    /// Size of the buffer.
    const LIMIT: usize = 256 * 1024;
    const SIZE: usize = 16 * 1024;
    /// A lot more than the buffer and the ones of the system.
    const DROPPED: usize = 100 * LIMIT / SIZE;

    let options = Options::new()
        .max_send_size(LIMIT / 2)
        .send_buffer(SendBuffer::MIN);
    let (_broker, client, mut peer) = client_with(options).await;
    let (_reader, writer) = client.split();
    let fill = fill_socket(&writer).await;

    let payload = vec![0x42; SIZE];
    for _ in 0..DROPPED {
        let publish = writer.publish(PublishBuilder::new("dropped", &payload));
        // The system could still accept some of them
        let _ = poll_once(publish).await;
    }

    let last = tokio::spawn(async move {
        writer
            .publish(PublishBuilder::new("last", b"payload"))
            .await
            .unwrap();
    });
    read_fill(&mut peer, fill).await;
    let mut received = 0;
    while peer.expect_packet("PUBLISH").await.publish().topic != b"last" {
        received += 1;
    }
    // The ones accepted by the system are not in the buffer, so they could be more than its size
    assert!(
        (1..DROPPED).contains(&received),
        "received {received} packets"
    );
    last.await.unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_does_not_wait_for_the_next_one() {
    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();
    let fill = fill_socket(&writer).await;

    let first = tokio::spawn({
        let writer = writer.clone();
        async move { writer.publish(PublishBuilder::new("a/b", b"first")).await }
    });
    tokio::time::sleep(SHORT).await;
    let second = tokio::spawn(async move {
        let payload = vec![0x42; BIG];

        writer.publish(PublishBuilder::new("big", &payload)).await
    });
    tokio::time::sleep(SHORT).await;

    read_fill(&mut peer, fill).await;
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"first"
    );
    timeout(WAIT, first).await.unwrap().unwrap().unwrap();
    assert!(!second.is_finished());

    assert_big(peer.next_packet(BIG_WAIT).await);
    second.await.unwrap().unwrap();
}

/// A PUBLISH is accepted only if it's sent before the DISCONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn publish_is_sent_or_fails_during_a_disconnect() {
    let (_broker, client, mut peer) = big_client().await;
    let (_reader, writer) = client.split();

    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let writer = writer.clone();
            tokio::spawn(async move {
                let mut sent = 0;

                loop {
                    match writer.publish(PublishBuilder::new("a/b", &[0; 100])).await {
                        Ok(()) => sent += 1,
                        Err(err) => {
                            assert_eq!(err.kind(), ErrorKind::Closed);

                            return sent;
                        }
                    }
                }
            })
        })
        .collect();
    let disconnect = tokio::spawn(async move {
        tokio::time::sleep(SHORT).await;
        writer.disconnect().await.unwrap();
    });

    let mut received = 0;
    loop {
        let packet = peer.expect_packet("PUBLISH or DISCONNECT").await;
        if packet.header == 0xE0 {
            break;
        }
        received += 1;
    }
    peer.assert_closed().await;
    disconnect.await.unwrap();

    let mut sent = 0;
    for task in tasks {
        sent += task.await.unwrap();
    }
    assert_eq!(sent, received);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publishing_in_a_loop_lets_other_tasks_run() {
    let (_broker, client, _peer) = big_client().await;
    // On the same thread
    let other = tokio::spawn(async {});

    // They fit in the buffers of the socket
    for _ in 0..1000 {
        client
            .publish(PublishBuilder::new("a/b", b"payload"))
            .await
            .unwrap();
    }

    assert!(other.is_finished());
}

/// Task polled by hand, its reference count is how many wakers were not dropped.
#[derive(Debug, Default)]
struct Task {
    woken: AtomicBool,
}

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Relaxed);
    }
}

/// Polls a future that has to wait, as part of the task.
fn poll_pending<W: Wake + Send + Sync + 'static>(
    future: std::pin::Pin<&mut impl Future>,
    task: &Arc<W>,
) {
    let waker = Waker::from(Arc::clone(task));

    assert!(future.poll(&mut Context::from_waker(&waker)).is_pending());
}

/// Checks that the writer has the waker of a PUBLISH only until its future is dropped.
///
/// It's only a few times, or they would wait for the other tasks of the runtime instead.
fn assert_waker_is_released(writer: &WriterHalf) {
    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

    for _ in 0..10 {
        let task = Arc::new(Task::default());
        {
            let mut future = pin!(writer.publish(publish));
            // Polled many times for other reasons, for example by a `select!`
            for _ in 0..3 {
                poll_pending(future.as_mut(), &task);
                assert_eq!(Arc::strong_count(&task), 2);
            }
        }

        assert_eq!(Arc::strong_count(&task), 1);
        assert!(!task.woken.load(Ordering::Relaxed));
    }

    writer.release_pkid(pkid).unwrap();
}

/// Returns a client that never connected, so every PUBLISH with QoS 1 waits.
fn disconnected_client() -> Client {
    builder().store(MemoryStore::new()).build().unwrap()
}

/// The memory of the tasks would grow until the next connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn waker_is_released_when_not_waiting_for_a_connection() {
    let (_reader, writer) = disconnected_client().split();

    assert_waker_is_released(&writer);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn waker_is_released_when_not_waiting_for_a_slot() {
    let options = Options::new().max_inflight(NonZero::<u16>::MIN);
    let (_broker, client, _peer) = client_with(options).await;
    let (_reader, writer) = client.split();
    send_publish(&writer, b"in flight", qos1).await;

    assert_waker_is_released(&writer);
}

/// Only the last task that polled the future is woken up.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn future_can_be_moved_to_another_task_while_waiting() {
    let (mut reader, writer) = disconnected_client().split();
    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
    let mut future = pin!(writer.publish(publish));

    let (first, second) = (Arc::new(Task::default()), Arc::new(Task::default()));
    poll_pending(future.as_mut(), &first);
    poll_pending(future.as_mut(), &second);
    assert_eq!(Arc::strong_count(&first), 1);
    assert_eq!(Arc::strong_count(&second), 2);

    let broker = AsyncBroker::new();
    let accept = broker.accept_later(connack(false, 0));
    reader.connect(&url(&broker)).await.unwrap();
    let mut peer = accept.await.unwrap().0;
    assert!(second.woken.load(Ordering::Relaxed));
    assert!(!first.woken.load(Ordering::Relaxed));

    future.await.unwrap();
    let received = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!(received.pkid, Some(pkid.get()));
}

/// Task that uses the client when it's woken up or dropped, like one with the last reference to other futures.
struct UseClient(WriterHalf);

impl UseClient {
    fn use_client(&self) {
        let pkid = self.0.reserve_pkid().unwrap();
        self.0.release_pkid(pkid).unwrap();
    }
}

impl Wake for UseClient {
    fn wake(self: Arc<Self>) {
        self.use_client();
    }
}

impl Drop for UseClient {
    fn drop(&mut self) {
        self.use_client();
    }
}

/// The wakers are never dropped with the state locked, or this would wait forever.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn dropped_waker_can_use_the_client() {
    let (tx, rx) = tokio::sync::oneshot::channel();

    // Blocked by a deadlock, so the timeout needs another thread. It isn't one of the runtime, that waits for them.
    std::thread::spawn(move || {
        let (_reader, writer) = disconnected_client().split();
        let pkid = writer.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        let task = || Arc::new(UseClient(writer.clone()));

        let mut future = Box::pin(writer.publish(publish));
        for _ in 0..3 {
            poll_pending(future.as_mut(), &task());
        }
        drop(future);
        tx.send(()).unwrap();
    });

    rx.await.expect("no panic in the thread");
}

/// All the futures must be [`Send`], or this doesn't compile.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn futures_can_be_spawned() {
    let task = tokio::spawn(async {
        let (_broker, mut client, mut peer) = big_client().await;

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
