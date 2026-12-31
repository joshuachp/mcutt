//! Detection of a Server that doesn't answer the PINGREQ.

mod common;

use std::num::NonZero;
use std::time::{Duration, Instant};

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::mcutt_store::MemoryStore;
use mcutt_tokio::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

const TIMED_OUT: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::TimedOut);
/// Keep alive of the tests, it's the shortest one.
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Longer than the time to detect a dead connection.
const LONG: Duration = Duration::from_secs(3);
/// Too big for the socket buffers.
const BIG: usize = 32 * 1024 * 1024;

/// Connects a client with a keep alive in seconds.
async fn client(keep_alive: u16) -> (AsyncBroker, Client, AsyncPeer) {
    let options = Options::new()
        .max_inflight(NonZero::new(1).unwrap())
        .max_send_size(2 * BIG);

    let builder = builder()
        .keep_alive(KeepAlive::from(keep_alive))
        .options(options);

    connect_with_store(MemoryStore::new(), builder, false).await
}

/// Receives until the first error.
async fn recv_err<R: Receiver>(client: &mut R) -> ErrorKind {
    loop {
        if let Err(err) = client.recv().await {
            return err.kind();
        }
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn silent_server_is_detected() {
    let (broker, client, mut peer) = client(1).await;
    let (mut reader, writer) = client.split();

    for _ in 0..2 {
        let recv = tokio::spawn(async move {
            let kind = recv_err(&mut reader).await;

            (reader, kind, Instant::now())
        });
        peer.expect_ping().await;
        let ping = Instant::now();

        let (returned, kind, end) = recv.await.unwrap();
        reader = returned;
        assert_eq!(kind, TIMED_OUT);
        // The whole keep alive, the PINGREQ is received a bit later than when it was sent
        let elapsed = end - ping;
        assert!(
            elapsed > KEEP_ALIVE.mul_f32(0.9) && elapsed < KEEP_ALIVE.mul_f32(1.5),
            "{elapsed:?}"
        );
        peer.assert_closed().await;

        // It waits until the client reconnects
        let publish = publish_later(&writer, [b"payload"], qos1).await;

        let accept = broker.accept_later(connack(true, 0));
        reader.connect(&url(&broker)).await.unwrap();
        peer = accept.await.unwrap().0;
        let [pkid] = publish.await.unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
        peer.send(&puback(pkid.get())).await;
        assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn answered_pings_keep_the_connection_open() {
    let (_broker, mut client, peer) = client(1).await;
    let pings = peer.answer_pings();

    let start = Instant::now();
    while start.elapsed() < LONG {
        assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));
    }

    client.disconnect().await.unwrap();
    assert!(pings.await.unwrap() >= 3);
}

/// The server is alive even if the PINGRESP is not received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn any_packet_is_an_answer() {
    let (_broker, mut client, peer) = client(1).await;
    peer.send_repeatedly(publish_qos0("a/b", b"payload"), Duration::from_millis(300));

    let start = Instant::now();
    while start.elapsed() < LONG {
        assert!(matches!(client.recv().await.unwrap(), Packet::Publish(_)));
    }
}

/// The PINGRESP can arrive only after the whole packet.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slow_packet_is_an_answer() {
    let (_broker, mut client, peer) = client(1).await;
    let bytes = publish_qos0("a/b", &[0x42; 100]);
    let chunk = bytes.len().div_ceil(15);
    let peer = peer.send_slowly(bytes, chunk, Duration::from_millis(200));

    let start = Instant::now();
    let (_, payload) = recv_and_ack(&mut client).await;
    assert_eq!(payload, [0x42; 100]);
    assert!(start.elapsed() > 2 * KEEP_ALIVE);
    peer.await.unwrap();
}

/// A PINGREQ is sent even if there are other packets, since they don't have an answer.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn silent_server_is_detected_while_publishing() {
    let (_broker, client, mut peer) = client(1).await;
    let (mut reader, writer) = client.split();

    let publish = tokio::spawn(async move {
        let publish = PublishBuilder::new("a/b", b"payload");
        while writer.publish(publish).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let server = tokio::spawn(async move {
        let mut pings = 0;
        while let Some(packet) = peer.next_packet_raw(WAIT).await {
            pings += usize::from(packet.header == 0xC0);
        }

        pings
    });

    let start = Instant::now();
    assert_eq!(recv_err(&mut reader).await, TIMED_OUT);
    assert!(start.elapsed() < LONG);

    // The other ones are not needed
    assert_eq!(server.await.unwrap(), 1);
    publish.await.unwrap();
}

/// With the keep alive disabled no PINGREQ is sent, so nothing has to be answered.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disabled_keep_alive_never_times_out() {
    let (_broker, mut client, mut peer) = client(0).await;
    let recv = tokio::spawn(async move { client.recv().await.map(drop) });

    assert_eq!(peer.next_packet_raw(LONG).await, None);
    assert!(!recv.is_finished());

    peer.send(&pingresp()).await;
    recv.await.unwrap().unwrap();
}

/// The answer was received by the socket in time, but the application was doing something else.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slow_application_is_not_a_dead_connection() {
    let (_broker, mut client, mut peer) = client(1).await;
    // They are read together, so the next calls don't need to read the socket
    peer.send(&publish_qos0("a/b", b"payload").repeat(3)).await;

    for _ in 0..3 {
        recv_and_ack(&mut client).await;
        // The timer ticks at half of the keep alive
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    peer.expect_ping().await;
    peer.send(&pingresp()).await;
    tokio::time::sleep(KEEP_ALIVE).await;

    assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));
    recv_ping(&mut client, &mut peer).await;
}

/// The writers waiting for an acknowledgement continue after the reconnection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn waiting_writer_is_woken_up() {
    let (broker, client, _peer) = client(1).await;
    let sent = send_publish(&client, b"payload", qos1).await;
    let (mut reader, writer) = client.split();

    let waiting = publish_later(&writer, [b"waiting"], qos1).await;
    assert_eq!(recv_err(&mut reader).await, TIMED_OUT);
    assert!(!waiting.is_finished());

    let accept = broker.accept_later(connack(true, 0));
    reader.connect(&url(&broker)).await.unwrap();
    let mut peer = accept.await.unwrap().0;
    peer.send(&puback(sent.get())).await;
    assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
    waiting.await.unwrap();
}

/// Nothing can be written, not even the PINGREQ.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn blocked_publish_is_woken_up() {
    let (_broker, client, _peer) = client(1).await;
    let (mut reader, writer) = client.split();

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
    assert_eq!(recv_err(&mut reader).await, TIMED_OUT);
    let elapsed = start.elapsed();
    assert!(elapsed < max, "{elapsed:?}");
    assert!(publish.await.unwrap().is_err());
}

/// The server is reading, but it can't receive the PINGREQ before the rest of the packet.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slow_upload_is_not_interrupted() {
    let (_broker, client, peer) = client(1).await;
    let (mut reader, writer) = client.split();
    let recv = tokio::spawn(async move { recv_err(&mut reader).await });

    // About 3 seconds
    let peer = peer.read_slowly(BIG, 128 * 1024, Duration::from_millis(12));
    let start = Instant::now();
    let payload = vec![0x42; BIG];
    writer
        .publish(PublishBuilder::new("a/b", &payload))
        .await
        .unwrap();

    assert!(start.elapsed() > 2 * KEEP_ALIVE, "{:?}", start.elapsed());
    assert!(!recv.is_finished());
    drop(peer.await.unwrap());
}

/// The time waited is not lost with the future.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_recv_detects_a_silent_server() {
    let (_broker, mut client, _peer) = client(1).await;

    let start = Instant::now();
    let kind = loop {
        let recv = tokio::time::timeout(Duration::from_millis(30), recv_err(&mut client));

        if let Ok(kind) = recv.await {
            break kind;
        }
        assert!(start.elapsed() < LONG);
    };

    assert_eq!(kind, TIMED_OUT);
    assert!(start.elapsed() > KEEP_ALIVE);
}
