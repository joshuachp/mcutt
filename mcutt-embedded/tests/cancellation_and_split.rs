//! Behaviour specific to the async client: dropped futures, and halves used by different tasks.

mod common;

use std::time::Duration;

use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_embedded::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_embedded::{Receiver, Sender};
use pretty_assertions::assert_eq;
use tokio::time::timeout;

use self::common::*;

/// Bigger than the buffers of the socket, so it can't be written until the peer reads.
const BIG: usize = 6 * 1024 * 1024;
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

fn assert_big(packet: Option<RawPacket>) {
    let publish = packet.expect("big PUBLISH").publish();

    assert_eq!(publish.topic, b"big");
    assert_eq!(publish.payload.len(), BIG);
    assert!(publish.payload.iter().all(|byte| *byte == 0x42));
}

#[test]
fn cancelled_recv_loses_nothing() {
    timed(|| async {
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

        let mut peer = sender.join().unwrap();
        let rec = peer.expect_packet("PUBREC");
        assert_eq!((rec.header, rec.pkid()), (0x50, 9));
        peer.assert_no_packet(SHORT);
    });
}

#[test]
fn cancelled_publish_is_completed_by_the_next_packet() {
    timed(|| async {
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

        assert_big(peer.next_packet(BIG_WAIT));
        assert_eq!(peer.expect_packet("next PUBLISH").publish().topic, b"next");

        next.await.unwrap();
    });
}

#[test]
fn cancelled_publish_is_completed_by_recv() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (mut reader, writer) = split(client);

        cancel_big_publish(&writer).await;

        let recv = tokio::spawn(async move { reader.recv().await.map(|pkt| pkt.to_string()) });

        assert_big(peer.next_packet(BIG_WAIT));

        peer.send(&pingresp());
        recv.await.unwrap().unwrap();
    });
}

#[test]
fn cancelled_publish_can_be_retried_with_the_same_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (_reader, writer) = split(client);

        // The next packet has to wait for it
        cancel_big_publish(&writer).await;

        let pkid = writer.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        assert!(timeout(SHORT, writer.publish(publish)).await.is_err());

        let retry = tokio::spawn(async move {
            // It was not sent
            writer.publish(publish).await.unwrap();
            // Already sent
            assert!(writer.publish(publish).await.is_err());

            writer
        });

        assert_big(peer.next_packet(BIG_WAIT));
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
        let _writer = retry.await.unwrap();
        peer.assert_no_packet(SHORT);
    });
}

#[test]
fn recv_is_not_blocked_by_a_publish() {
    timed(|| async {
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
        peer.send(&pubrel(7));
        peer.send(&publish_qos0("a/b", b"payload"));

        assert!(matches!(reader.recv().await.unwrap(), Packet::PubRel(_)));
        let Packet::Publish(received) = reader.recv().await.unwrap() else {
            panic!("expected PUBLISH");
        };
        assert_eq!(received.payload(), b"payload");

        // The response is written after the PUBLISH, not inside of it
        assert_big(peer.next_packet(BIG_WAIT));
        let comp = peer.expect_packet("PUBCOMP");
        assert_eq!((comp.header, comp.pkid()), (0x70, 7));

        publish.await.unwrap().unwrap();
    });
}

/// The responses stored for a peer that doesn't read them are limited.
#[test]
fn recv_waits_when_too_many_responses_are_not_written() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (mut reader, writer) = split(client);

        // The PUBCOMP packets are stored after it
        cancel_big_publish(&writer).await;

        // Responses that can be stored
        const LIMIT: usize = 16;
        const TOTAL: usize = 10 * LIMIT;
        peer.send(&pubrel(7).repeat(TOTAL));

        let mut received = 0;
        while let Ok(pkt) = timeout(SHORT, reader.recv()).await {
            assert!(matches!(pkt.unwrap(), Packet::PubRel(_)));
            received += 1;
        }
        assert_eq!(received, LIMIT);

        // It continues after the peer reads
        let recv = tokio::spawn(async move {
            for _ in received..TOTAL {
                reader.recv().await.unwrap();
            }
            // The last responses could still have to be written
            assert!(matches!(reader.recv().await.unwrap(), Packet::PingResp(_)));
        });
        assert_big(peer.next_packet(BIG_WAIT));
        for _ in 0..TOTAL {
            assert_eq!(peer.expect_packet("PUBCOMP").header, 0x70);
        }
        peer.send(&pingresp());
        recv.await.unwrap();
    });
}

#[test]
fn disconnect_wakes_the_reader() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (mut reader, writer) = split(client);

        let recv = tokio::spawn(async move { reader.recv().await.is_err() });
        tokio::time::sleep(SHORT).await;
        assert!(!recv.is_finished());

        writer.disconnect().await.unwrap();

        assert!(recv.await.unwrap());
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
    });
}

#[test]
fn close_wakes_a_blocked_publish() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (mut reader, writer) = split(client);

        let publish = tokio::spawn(async move {
            let payload = vec![0x42; BIG];

            writer.publish(PublishBuilder::new("big", &payload)).await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Protocol violation
        peer.send(&connack(false, 0));
        assert!(reader.recv().await.is_err());

        assert!(publish.await.unwrap().is_err());
    });
}

#[test]
fn disconnect_dropped_before_sending_can_be_retried() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (_reader, writer) = split(client);

        // Can't be written, so the DISCONNECT waits for it
        cancel_big_publish(&writer).await;
        assert!(timeout(SHORT, writer.disconnect()).await.is_err());

        // Dropped before the DISCONNECT was sent, the connection is still usable
        let next = tokio::spawn(async move { writer.disconnect().await });
        assert_big(peer.next_packet(BIG_WAIT));
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
        next.await.unwrap().unwrap();
    });
}

/// All the futures must be [`Send`], or this doesn't compile.
#[test]
fn futures_can_be_spawned() {
    timed(|| async {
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

            peer.send(&publish_qos1("a/b", 1, false, b"payload"));
            recv_and_ack(&mut client).await;

            client.disconnect().await.unwrap();
        });

        task.await.unwrap();
    });
}

/// The packets are written one at a time, also with many futures.
#[test]
fn many_writers_do_not_interleave() {
    const TASKS: u8 = 16;
    const MESSAGES: usize = 50;

    timed(|| async {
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
            let publish = peer.expect_packet("PUBLISH").publish();
            let task = publish.payload[0];

            assert_eq!(publish.payload, [task; 3000]);
            received[usize::from(task)] += 1;
        }

        assert_eq!(received, [MESSAGES; TASKS as usize]);
        tasks.join_all().await;
    });
}

#[test]
fn cancelled_publish_is_completed_by_a_recv_already_waiting() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (mut reader, writer) = split(client);

        // In another task, so it's polled only if it's woken up
        let recv = tokio::spawn(async move { reader.recv().await.map(|pkt| pkt.to_string()) });
        tokio::time::sleep(SHORT).await;

        cancel_big_publish(&writer).await;

        assert_big(peer.next_packet(BIG_WAIT));

        peer.send(&pingresp());
        recv.await.unwrap().unwrap();
    });
}
