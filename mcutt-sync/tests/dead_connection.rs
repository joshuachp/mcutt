//! Detection of a Server that doesn't answer the PINGREQ.

mod common;

use std::num::NonZero;
use std::time::{Duration, Instant};

use mcutt_sync::mcutt_core::bytes::ErrorKind;
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_sync::mcutt_store::MemoryStore;
use mcutt_sync::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

const TIMED_OUT: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::TimedOut);
/// Keep alive of the tests, it's the shortest one.
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Longer than the time to detect a dead connection.
const LONG: Duration = Duration::from_secs(3);

/// Connects a client with a keep alive in seconds.
fn client(keep_alive: u16) -> (MockBroker, Client, MockPeer) {
    let options = Options::new().max_inflight(NonZero::new(1).unwrap());

    let builder = builder()
        .keep_alive(KeepAlive::from(keep_alive))
        .options(options);

    connect_with_store(MemoryStore::new(), builder, false)
}

/// Receives until the first error.
fn recv_err<R: Receiver>(client: &mut R) -> ErrorKind {
    loop {
        if let Err(err) = client.recv() {
            return err.kind();
        }
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn silent_server_is_detected() {
    let (broker, client, mut peer) = client(1);
    let (mut reader, writer) = client.split();

    for _ in 0..2 {
        let recv = std::thread::spawn(move || {
            let kind = recv_err(&mut reader);

            (reader, kind, Instant::now())
        });
        peer.expect_ping();
        let ping = Instant::now();

        let (returned, kind, end) = recv.join().unwrap();
        reader = returned;
        assert_eq!(kind, TIMED_OUT);
        // The whole keep alive, the PINGREQ is received a bit later than when it was sent
        let elapsed = end - ping;
        assert!(
            elapsed > KEEP_ALIVE.mul_f32(0.9) && elapsed < KEEP_ALIVE.mul_f32(1.5),
            "{elapsed:?}"
        );
        peer.assert_closed();

        // It waits until the client reconnects
        let publish = publish_later(&writer, [b"payload"], qos1);

        let accept = broker.accept_later(connack(true, 0));
        reader.connect(&url(&broker)).unwrap();
        peer = accept.join().unwrap().0;
        let [pkid] = publish.join().unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
        peer.send(&puback(pkid.get()));
        assert!(matches!(reader.recv().unwrap(), Packet::PubAck(_)));
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
fn answered_pings_keep_the_connection_open() {
    let (_broker, mut client, peer) = client(1);
    let pings = peer.answer_pings();

    let start = Instant::now();
    while start.elapsed() < LONG {
        assert!(matches!(client.recv().unwrap(), Packet::PingResp(_)));
    }

    client.disconnect().unwrap();
    assert!(pings.join().unwrap() >= 3);
}

/// The server is alive even if the PINGRESP is not received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn any_packet_is_an_answer() {
    let (_broker, mut client, peer) = client(1);
    peer.send_repeatedly(publish_qos0("a/b", b"payload"), Duration::from_millis(300));

    let start = Instant::now();
    while start.elapsed() < LONG {
        assert!(matches!(client.recv().unwrap(), Packet::Publish(_)));
    }
}

/// The PINGRESP can arrive only after the whole packet.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn slow_packet_is_an_answer() {
    let (_broker, mut client, peer) = client(1);
    let bytes = publish_qos0("a/b", &[0x42; 100]);
    let chunk = bytes.len().div_ceil(15);
    let peer = peer.send_slowly(bytes, chunk, Duration::from_millis(200));

    let start = Instant::now();
    let (_, payload) = recv_and_ack(&mut client);
    assert_eq!(payload, [0x42; 100]);
    assert!(start.elapsed() > 2 * KEEP_ALIVE);
    peer.join().unwrap();
}

/// A PINGREQ is sent even if there are other packets, since they don't have an answer.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn silent_server_is_detected_while_publishing() {
    let (_broker, client, mut peer) = client(1);
    let (mut reader, writer) = client.split();

    let publish = std::thread::spawn(move || {
        let publish = PublishBuilder::new("a/b", b"payload");
        while writer.publish(publish).is_ok() {
            std::thread::sleep(Duration::from_millis(20));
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
    assert_eq!(recv_err(&mut reader), TIMED_OUT);
    assert!(start.elapsed() < LONG);

    // The other ones are not needed
    assert_eq!(server.join().unwrap(), 1);
    publish.join().unwrap();
}

/// With the keep alive disabled no PINGREQ is sent, so nothing has to be answered.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn disabled_keep_alive_never_times_out() {
    let (_broker, mut client, mut peer) = client(0);
    let recv = std::thread::spawn(move || client.recv().map(drop));

    assert_eq!(peer.next_packet_raw(LONG), None);
    assert!(!recv.is_finished());

    peer.send(&pingresp());
    recv.join().unwrap().unwrap();
}

/// The answer was received by the socket in time, but the application was doing something else.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn slow_application_is_not_a_dead_connection() {
    let (_broker, mut client, mut peer) = client(1);
    // They are read together, so the next calls don't need to read the socket
    peer.send(&publish_qos0("a/b", b"payload").repeat(3));

    for _ in 0..3 {
        recv_and_ack(&mut client);
        // The timer ticks at half of the keep alive
        std::thread::sleep(Duration::from_millis(600));
    }
    peer.expect_ping();
    peer.send(&pingresp());
    std::thread::sleep(KEEP_ALIVE);

    assert!(matches!(client.recv().unwrap(), Packet::PingResp(_)));
    recv_ping(&mut client, &mut peer);
}

/// The writers waiting for an acknowledgement continue after the reconnection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn waiting_writer_is_woken_up() {
    let (broker, client, _peer) = client(1);
    let sent = send_publish(&client, b"payload", qos1);
    let (mut reader, writer) = client.split();

    let waiting = publish_later(&writer, [b"waiting"], qos1);
    assert_eq!(recv_err(&mut reader), TIMED_OUT);
    assert!(!waiting.is_finished());

    let accept = broker.accept_later(connack(true, 0));
    reader.connect(&url(&broker)).unwrap();
    let mut peer = accept.join().unwrap().0;
    peer.send(&puback(sent.get()));
    assert!(matches!(reader.recv().unwrap(), Packet::PubAck(_)));
    waiting.join().unwrap();
}
