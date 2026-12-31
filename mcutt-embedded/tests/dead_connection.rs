//! Detection of a Server that doesn't answer the PINGREQ.

mod common;

use std::time::{Duration, Instant};

use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::connect::KeepAlive;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::{Error, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;
use tokio::task::JoinHandle;

use self::common::*;

/// Keep alive of the tests, it's the shortest one.
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Longer than the time to detect a dead connection.
const LONG: Duration = Duration::from_secs(3);
/// Too big for the socket buffers.
const BIG: usize = TX / 4 * 3;
/// Send buffer of the client for a slow server, it must contain [`SLOW_BIG`].
const SLOW_TX: usize = 8 * 1024 * 1024;
/// Payload read by a slow server in about 3 seconds, see [`read_slowly`].
///
/// It must be a lot bigger than the buffers of the system. The socket could be writable again only after a
/// big part of them is read, for example on macOS, and it must take a lot less than the keep alive.
const SLOW_BIG: usize = 4 * 1024 * 1024;

/// Connects a client with a keep alive in seconds.
async fn client(keep_alive: u16) -> (AsyncBroker, Duplex<'static>, AsyncPeer) {
    let builder = builder()
        .keep_alive(KeepAlive::from(keep_alive))
        .max_inflight(pkid(1));
    let (broker, client, peer, _connect) = connected(builder).await;

    (broker, client, peer)
}

/// Connects a client with the shortest keep alive to a slow server, the client is never dropped.
async fn slow_client() -> (AsyncBroker, Duplex<'static, TestStore, SLOW_TX>, AsyncPeer) {
    let broker = AsyncBroker::new();
    let client = Box::leak(build_sized(builder().keep_alive(KeepAlive::from(1))));
    let connector = Box::leak(Box::new(connector(&broker)));

    let (client, peer, _connect) = connect(client, connector, &broker, false).await;

    (broker, client, peer)
}

/// Reads [`SLOW_BIG`] bytes from another task, a few at a time.
fn read_slowly(peer: AsyncPeer) -> JoinHandle<AsyncPeer> {
    peer.read_slowly(SLOW_BIG, 16 * 1024, Duration::from_millis(12))
}

/// Receives until the first error.
async fn recv_err(client: &mut impl Receiver<Error = Error>) -> Error {
    loop {
        if let Err(err) = client.recv().await {
            return err;
        }
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn silent_server_is_detected() {
    let broker = AsyncBroker::new();
    let mut client = build(builder().keep_alive(KeepAlive::from(1)));
    let mut connector = connector(&broker);

    for _ in 0..2 {
        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, true).await;

        let pings = tokio::spawn(async move {
            peer.expect_ping().await;

            (Instant::now(), peer)
        });
        assert!(matches!(recv_err(&mut connection).await, Error::TimedOut));
        let end = Instant::now();
        let (ping, mut peer) = pings.await.unwrap();

        // The whole keep alive, the PINGREQ is received a bit later than when it was sent
        let elapsed = end - ping;
        assert!(
            elapsed > KEEP_ALIVE.mul_f32(0.9) && elapsed < KEEP_ALIVE.mul_f32(1.5),
            "{elapsed:?}"
        );

        // It can't connect while waiting
        let pkid = connection.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        let err = connection.publish(publish).await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
        connection.release_pkid(pkid).unwrap();
        peer.assert_closed().await;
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
    drop(client);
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
    let (mut reader, writer) = split(client);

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
    assert!(matches!(recv_err(&mut reader).await, Error::TimedOut));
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

/// The writers don't wait for an acknowledgement that can never be received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn waiting_writer_is_woken_up() {
    let (_broker, client, _peer) = client(1).await;
    send_publish(&client, b"payload", qos1).await;
    let (mut reader, writer) = split(client);

    let waiting = tokio::spawn(async move {
        let pkid = writer.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

        writer.publish(publish).await.unwrap_err().mqtt_kind()
    });

    assert!(matches!(recv_err(&mut reader).await, Error::TimedOut));
    tokio::time::sleep(SHORT).await;
    // For the next connection
    assert!(!waiting.is_finished());
    drop(reader);
    assert_eq!(waiting.await.unwrap(), Some(ErrorKind::Closed));
}

/// Nothing can be written, not even the PINGREQ.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn blocked_publish_is_woken_up() {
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
}

/// The server is reading, but it can't receive the PINGREQ before the rest of the packet.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slow_upload_is_not_interrupted() {
    let (_broker, client, peer) = slow_client().await;
    let (mut reader, writer) = Box::leak(Box::new(client)).split();
    let recv = tokio::spawn(async move { recv_err(&mut reader).await });

    let peer = read_slowly(peer);
    let start = Instant::now();
    let payload = vec![0x42; SLOW_BIG];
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

    assert!(matches!(kind, Error::TimedOut));
    assert!(start.elapsed() > KEEP_ALIVE);
}

/// The connection can't receive while it's sending, so the keep alive must be checked by the send.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn blocked_connection_is_lost() {
    let (_broker, client, _peer) = client(1).await;
    let payload = vec![0x42; BIG];

    let publish = client.publish(PublishBuilder::new("a/b", &payload));
    let res = tokio::time::timeout(LONG, publish).await;

    assert!(matches!(res, Ok(Err(Error::TimedOut))), "{res:?}");
}

/// The Server is slow, but it's reading.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slow_upload_of_the_connection_is_not_interrupted() {
    let (_broker, client, peer) = slow_client().await;

    let peer = read_slowly(peer);
    let start = Instant::now();
    let payload = vec![0x42; SLOW_BIG];
    client
        .publish(PublishBuilder::new("a/b", &payload))
        .await
        .unwrap();

    assert!(start.elapsed() > 2 * KEEP_ALIVE, "{:?}", start.elapsed());
    drop(peer.await.unwrap());
}
