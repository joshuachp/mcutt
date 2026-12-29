//! Detection of a Server that doesn't answer the PINGREQ.

mod common;

use std::num::NonZero;
use std::time::{Duration, Instant};

use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::connect::KeepAlive;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::{Error, Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

/// Keep alive of the tests, it's the shortest one.
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Longer than the time to detect a dead connection.
const LONG: Duration = Duration::from_secs(3);
/// Too big for the socket buffers.
const BIG: usize = 4 * 1024 * 1024;

/// Connects a client with a keep alive in seconds.
async fn client(keep_alive: u16) -> (MockBroker, Connection<'static>, MockPeer) {
    let builder = builder()
        .keep_alive(KeepAlive::from(keep_alive))
        .max_inflight(pkid(1));
    let (broker, client, peer, _connect) = connected(builder).await;

    (broker, client, peer)
}

/// Receives until the first error.
async fn recv_err<R: Receiver>(client: &mut R) -> Error {
    loop {
        if let Err(err) = client.recv().await {
            return err;
        }
    }
}

#[test]
fn silent_server_is_detected() {
    timed(|| async move {
        let broker = MockBroker::new();
        let mut client = build(
            builder()
                .keep_alive(KeepAlive::from(1))
                .store(TestStore::new()),
        );
        let mut connector = connector(&broker);
        let mut stored = None;

        for _ in 0..2 {
            let (mut connection, mut peer, _) =
                connect(&mut client, &mut connector, &broker, true).await;

            if let Some(pkid) = stored {
                peer.send(&puback(NonZero::get(pkid)));
                assert!(matches!(
                    connection.recv().await.unwrap(),
                    Packet::PubAck(_)
                ));
                assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
            }

            let pings = std::thread::spawn(move || {
                peer.expect_ping();

                (Instant::now(), peer)
            });
            assert!(matches!(recv_err(&mut connection).await, Error::TimedOut));
            let end = Instant::now();
            let (ping, mut peer) = pings.join().unwrap();

            // The whole keep alive, the PINGREQ is received a bit later than when it was sent
            let elapsed = end - ping;
            assert!(
                elapsed > KEEP_ALIVE.mul_f32(0.9) && elapsed < KEEP_ALIVE.mul_f32(1.5),
                "{elapsed:?}"
            );

            // It's stored for the next connection
            stored = Some(send_publish(&connection, b"payload", qos1).await);
            drop(connection);
            peer.assert_closed();
        }
    });
}

#[test]
fn answered_pings_keep_the_connection_open() {
    timed(|| async move {
        let (_broker, mut client, peer) = client(1).await;
        let pings = peer.answer_pings();

        let start = Instant::now();
        while start.elapsed() < LONG {
            assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));
        }

        client.disconnect().await.unwrap();
        drop(client);
        assert!(pings.join().unwrap() >= 3);
    });
}

/// The server is alive even if the PINGRESP is not received.
#[test]
fn any_packet_is_an_answer() {
    timed(|| async move {
        let (_broker, mut client, peer) = client(1).await;
        peer.send_repeatedly(publish_qos0("a/b", b"payload"), Duration::from_millis(300));

        let start = Instant::now();
        while start.elapsed() < LONG {
            assert!(matches!(client.recv().await.unwrap(), Packet::Publish(_)));
        }
    });
}

/// The PINGRESP can arrive only after the whole packet.
#[test]
fn slow_packet_is_an_answer() {
    timed(|| async move {
        let (_broker, mut client, peer) = client(1).await;
        let bytes = publish_qos0("a/b", &[0x42; 100]);
        let chunk = bytes.len().div_ceil(15);
        let peer = peer.send_slowly(bytes, chunk, Duration::from_millis(200));

        let start = Instant::now();
        let (_, payload) = recv_and_ack(&mut client).await;
        assert_eq!(payload, [0x42; 100]);
        assert!(start.elapsed() > 2 * KEEP_ALIVE);
        peer.join().unwrap();
    });
}

/// A PINGREQ is sent even if there are other packets, since they don't have an answer.
#[test]
fn silent_server_is_detected_while_publishing() {
    timed(|| async move {
        let (_broker, client, mut peer) = client(1).await;
        let (mut reader, writer) = split(client);

        let publish = tokio::spawn(async move {
            let publish = PublishBuilder::new("a/b", b"payload");
            while writer.publish(publish).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let server = std::thread::spawn(move || {
            let mut pings = 0;
            while let Some(packet) = peer.next_packet_raw(WAIT) {
                pings += usize::from(packet.header == 0xC0);
            }

            pings
        });

        let start = Instant::now();
        assert!(matches!(recv_err(&mut reader).await, Error::TimedOut));
        assert!(start.elapsed() < LONG);

        // The other ones are not needed
        assert_eq!(server.join().unwrap(), 1);
        publish.await.unwrap();
    });
}

/// With the keep alive disabled no PINGREQ is sent, so nothing has to be answered.
#[test]
fn disabled_keep_alive_never_times_out() {
    timed(|| async move {
        let (_broker, mut client, mut peer) = client(0).await;
        let recv = tokio::spawn(async move { client.recv().await.map(drop) });

        assert_eq!(peer.next_packet_raw(LONG), None);
        assert!(!recv.is_finished());

        peer.send(&pingresp());
        recv.await.unwrap().unwrap();
    });
}

/// The answer was received by the socket in time, but the application was doing something else.
#[test]
fn slow_application_is_not_a_dead_connection() {
    timed(|| async move {
        let (_broker, mut client, mut peer) = client(1).await;
        // They are read together, so the next calls don't need to read the socket
        peer.send(&publish_qos0("a/b", b"payload").repeat(3));

        for _ in 0..3 {
            recv_and_ack(&mut client).await;
            // The timer ticks at half of the keep alive
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        peer.expect_ping();
        peer.send(&pingresp());
        tokio::time::sleep(KEEP_ALIVE).await;

        assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));
        recv_ping(&mut client, &mut peer).await;
    });
}

/// The writers don't wait for an acknowledgement that can't be received.
#[test]
fn waiting_writer_is_woken_up() {
    timed(|| async move {
        let (_broker, client, _peer) = client(1).await;
        send_publish(&client, b"payload", qos1).await;
        let (mut reader, writer) = split(client);

        let waiting = tokio::spawn(async move {
            let pkid = writer.reserve_pkid().unwrap();
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

            writer.publish(publish).await.unwrap_err().mqtt_kind()
        });

        assert!(matches!(recv_err(&mut reader).await, Error::TimedOut));
        assert_eq!(waiting.await.unwrap(), Some(ErrorKind::MaxInflight));
    });
}

/// Nothing can be written, not even the PINGREQ.
#[test]
fn blocked_publish_is_woken_up() {
    timed(|| async move {
        let (_broker, client, _peer) = client(1).await;
        let (mut reader, writer) = split(client);

        let publish = tokio::spawn(async move {
            let payload = vec![0x42; BIG];

            writer.publish(PublishBuilder::new("a/b", &payload)).await
        });

        // Windows can accept more bytes for a while even if the peer never reads, and it looks like
        // the server is alive
        let max = if cfg!(windows) {
            Duration::from_secs(8)
        } else {
            LONG
        };

        let start = Instant::now();
        assert!(matches!(recv_err(&mut reader).await, Error::TimedOut));
        let elapsed = start.elapsed();
        assert!(elapsed < max, "{elapsed:?}");
        assert!(publish.await.unwrap().is_err());
    });
}

/// The server is reading, but it can't receive the PINGREQ before the rest of the packet.
#[test]
fn slow_upload_is_not_interrupted() {
    timed(|| async move {
        let (_broker, client, peer) = client(1).await;
        let (mut reader, writer) = split(client);
        let recv = tokio::spawn(async move { recv_err(&mut reader).await });

        // About 3 seconds
        let peer = peer.read_slowly(BIG, 16 * 1024, Duration::from_millis(12));
        let start = Instant::now();
        let payload = vec![0x42; BIG];
        writer
            .publish(PublishBuilder::new("a/b", &payload))
            .await
            .unwrap();

        assert!(start.elapsed() > 2 * KEEP_ALIVE, "{:?}", start.elapsed());
        assert!(!recv.is_finished());
        drop(peer.join().unwrap());
    });
}

/// The time waited is not lost with the future.
#[test]
fn cancelled_recv_detects_a_silent_server() {
    timed(|| async move {
        let (_broker, mut client, _peer) = client(1).await;

        let start = Instant::now();
        let kind = loop {
            let recv = tokio::time::timeout(Duration::from_millis(30), recv_err(&mut client));

            if let Ok(kind) = recv.await {
                break kind;
            }
            assert!(start.elapsed() < LONG);
        };

        assert!(matches!(kind, Error::TimedOut));
        assert!(start.elapsed() > KEEP_ALIVE);
    });
}

/// The connection can't receive while it's sending, so the keep alive must be checked by the send.
#[test]
fn blocked_connection_is_lost() {
    timed(|| async move {
        let (_broker, client, _peer) = client(1).await;
        let payload = vec![0x42; BIG];

        let publish = client.publish(PublishBuilder::new("a/b", &payload));
        let res = tokio::time::timeout(LONG, publish).await;

        assert!(matches!(res, Ok(Err(Error::TimedOut))), "{res:?}");
    });
}

/// The Server is slow, but it's reading.
#[test]
fn slow_upload_of_the_connection_is_not_interrupted() {
    timed(|| async move {
        let (_broker, client, peer) = client(1).await;

        let peer = peer.read_slowly(BIG, 16 * 1024, Duration::from_millis(12));
        let start = Instant::now();
        let payload = vec![0x42; BIG];
        client
            .publish(PublishBuilder::new("a/b", &payload))
            .await
            .unwrap();

        assert!(start.elapsed() > 2 * KEEP_ALIVE, "{:?}", start.elapsed());
        drop(peer.join().unwrap());
    });
}
