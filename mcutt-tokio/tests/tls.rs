//! Connections using TLS.
#![cfg(feature = "rustls")]

mod common;

use std::net::TcpListener;
use std::num::NonZero;
use std::time::{Duration, Instant};

use mcutt_test::tls::{ServerTls, client_config, server_name};
use mcutt_tokio::mcutt_core::bytes::{Error, ErrorKind};
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_store::MemoryStore;
use mcutt_tokio::rustls::SupportedProtocolVersion;
use mcutt_tokio::rustls::version::{TLS12, TLS13};
use mcutt_tokio::{Connection, Options, Receiver, Sender, Tls};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::{CLIENT_ID, CONN_TIMEOUT, SHORT, WAIT, timed};
use mcutt_test::{
    MockBroker, MockPeer, connack, pingresp, puback, pubcomp, publish_qos0, publish_qos1, pubrec,
    qos1, qos2,
};

type Client = Connection;

/// Too big for the socket buffers.
const BIG: usize = 32 * 1024 * 1024;

fn connect(keep_alive: u16) -> ConnectBuilder<'static> {
    ConnectBuilder::create(CLIENT_ID)
        .unwrap()
        .keepalive(KeepAlive::from(keep_alive))
}

/// Connects a client without a clean session.
async fn client_with(server: &ServerTls, keep_alive: u16) -> (MockBroker, Client, MockPeer) {
    let broker = MockBroker::tls(server);
    let accept = broker.accept_later(connack(false, 0));
    let options = Options::new()
        .max_send_size(2 * BIG)
        .max_receive_size(2 * BIG);

    let mut client = Connection::create_tls_with_options(
        broker.addr(),
        CONN_TIMEOUT,
        Tls::new(server.client_config(), server_name()),
        MemoryStore::new(),
        options,
    )
    .await
    .unwrap();
    client.connect(connect(keep_alive)).await.unwrap();

    let (peer, _) = accept.join().unwrap();

    (broker, client, peer)
}

async fn client() -> (MockBroker, Client, MockPeer) {
    client_with(&ServerTls::new(), 60).await
}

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

/// Receives a PUBLISH and acknowledges it, returning the payload.
async fn recv_payload(client: &mut Client) -> Vec<u8> {
    let packet = client.recv().await.unwrap();
    let Packet::Publish(publish) = packet else {
        panic!("expected PUBLISH, got {packet}");
    };
    let payload = publish.payload().to_vec();

    if let Some(ack) = publish.ack() {
        client.ack(ack).await.unwrap();
    }

    payload
}

async fn create(broker: &MockBroker, tls: Tls) -> Result<Client, Error> {
    Connection::create_tls(broker.addr(), CONN_TIMEOUT, tls).await
}

const INVALID_DATA: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::InvalidData);
const TIMED_OUT: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::TimedOut);

#[rstest]
#[case::tls12(&TLS12)]
#[case::tls13(&TLS13)]
fn sends_and_receives(#[case] version: &'static SupportedProtocolVersion) {
    timed(move || async move {
        let (_broker, mut client, mut peer) =
            client_with(&ServerTls::with_versions(&[version]), 60).await;

        client
            .publish(PublishBuilder::new("a/b", b"qos0"))
            .await
            .unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"qos0");

        let pkid = publish(&client, b"qos1", qos1).await;
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"qos1");
        peer.send(&puback(pkid.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

        let pkid = publish(&client, b"qos2", qos2).await;
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"qos2");
        peer.send(&pubrec(pkid.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
        assert_eq!(peer.expect_packet("PUBREL").pkid(), pkid.get());
        peer.send(&pubcomp(pkid.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

        peer.send(&publish_qos1("a/b", 7, false, b"received"));
        assert_eq!(recv_payload(&mut client).await, b"received");
        assert_eq!(peer.expect_packet("PUBACK").pkid(), 7);

        client.disconnect().await.unwrap();
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
        peer.assert_closed();
    });
}

/// The next packets are already decrypted, the socket is not readable again.
#[test]
fn receives_many_packets_of_the_same_record() {
    timed(|| async move {
        let (_broker, mut client, mut peer) = client().await;

        let packets: Vec<u8> = (0..100)
            .flat_map(|i| publish_qos0("a/b", &[i; 100]))
            .collect();
        peer.send(&packets);

        for i in 0..100 {
            assert_eq!(recv_payload(&mut client).await, [i; 100]);
        }
    });
}

#[test]
fn receives_a_packet_split_in_many_records() {
    timed(|| async move {
        let (_broker, mut client, peer) = client().await;

        let peer = peer.send_slowly(publish_qos0("a/b", b"payload"), 1, Duration::from_millis(1));
        assert_eq!(recv_payload(&mut client).await, b"payload");
        peer.join().unwrap();
    });
}

/// It doesn't fit in a record, nor in the buffers of the socket.
#[test]
fn sends_and_receives_a_big_packet() {
    timed(|| async move {
        let (_broker, client, mut peer) = client().await;
        let payload: Vec<u8> = (0..BIG).map(|i| (i % 251) as u8).collect();

        let sender = tokio::spawn({
            let payload = payload.clone();
            async move {
                client
                    .publish(PublishBuilder::new("a/b", &payload))
                    .await
                    .unwrap();

                client
            }
        });
        let packet = peer.next_packet(4 * WAIT).expect("PUBLISH").publish();
        assert!(packet.payload == payload);

        let mut client = sender.await.unwrap();
        let packet = publish_qos0("a/b", &payload);
        let peer = std::thread::spawn(move || {
            peer.send(&packet);

            peer
        });
        assert!(recv_payload(&mut client).await == payload);
        peer.join().unwrap();
    });
}

/// The reader must not wait for a writer that is blocked, the server could be waiting for it.
#[test]
fn receives_while_a_write_is_blocked() {
    timed(|| async move {
        let (_broker, client, mut peer) = client().await;
        let (mut reader, writer) = client.split();

        let sender = tokio::spawn(async move {
            writer
                .publish(PublishBuilder::new("a/b", &vec![0x42; BIG]))
                .await
                .unwrap();

            writer
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!sender.is_finished());

        for _ in 0..100 {
            peer.send(&publish_qos0("a/b", &[0x24; 1000]));
            assert!(matches!(reader.recv().await.unwrap(), Packet::Publish(_)));
        }

        let packet = peer.next_packet(4 * WAIT).expect("PUBLISH").publish();
        assert_eq!(packet.payload.len(), BIG);
        sender.await.unwrap();
    });
}

#[test]
fn halves_are_used_by_many_threads() {
    const COUNT: usize = 500;

    timed(|| async move {
        let (_broker, client, mut peer) = client().await;
        let (mut reader, writer) = client.split();

        let writers: Vec<_> = (0..4)
            .map(|_| {
                let writer = writer.clone();
                tokio::spawn(async move {
                    for _ in 0..COUNT {
                        writer
                            .publish(PublishBuilder::new("a/b", &[0x42; 300]))
                            .await
                            .unwrap();
                    }
                })
            })
            .collect();
        peer.send_repeatedly(publish_qos0("c/d", b"payload"), Duration::ZERO);
        let recv = tokio::spawn(async move {
            for _ in 0..COUNT {
                assert!(matches!(reader.recv().await.unwrap(), Packet::Publish(_)));
            }

            reader
        });

        for _ in 0..4 * COUNT {
            assert_eq!(peer.expect_packet("PUBLISH").publish().payload, [0x42; 300]);
        }
        for writer in writers {
            writer.await.unwrap();
        }
        recv.await.unwrap();
    });
}

#[test]
fn keys_can_be_changed() {
    timed(|| async move {
        let (_broker, mut client, mut peer) = client().await;

        for _ in 0..3 {
            peer.refresh_keys();
            peer.send(&publish_qos0("a/b", b"received"));
            assert_eq!(recv_payload(&mut client).await, b"received");

            client
                .publish(PublishBuilder::new("a/b", b"sent"))
                .await
                .unwrap();
            assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"sent");
        }
    });
}

/// It uses the same settings, also after a failed attempt.
#[test]
fn reconnects_and_sends_the_stored_packets() {
    timed(|| async move {
        let (broker, mut client, mut peer) = client().await;

        for _ in 0..3 {
            let unacked = publish(&client, b"unacked", qos1).await;
            peer.expect_packet("PUBLISH");

            peer.shutdown();
            assert!(client.recv().await.is_err());
            let queued = publish(&client, b"queued", qos1).await;

            // The certificate is not trusted
            let other = MockBroker::tls(&ServerTls::new());
            let accept = other.accept_thread();
            let err = client
                .reconnect(other.addr(), CONN_TIMEOUT, connect(60))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), INVALID_DATA);
            accept.join().unwrap();

            let accept = broker.accept_later(connack(true, 0));
            client
                .reconnect(broker.addr(), CONN_TIMEOUT, connect(60))
                .await
                .unwrap();
            peer = accept.join().unwrap().0;

            for (pkid, dup) in [(unacked, true), (queued, false)] {
                let publish = peer.expect_packet("PUBLISH").publish();
                assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), dup));
                peer.send(&puback(pkid.get()));
                assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
            }
        }
    });
}

#[test]
fn keep_alive_detects_a_silent_server() {
    timed(|| async move {
        let (_broker, mut client, mut peer) = client_with(&ServerTls::new(), 1).await;
        let recv = tokio::spawn(async move {
            assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));

            client.recv().await.map(drop).unwrap_err().kind()
        });

        peer.expect_ping();
        peer.send(&pingresp());
        peer.expect_ping();

        assert_eq!(recv.await.unwrap(), TIMED_OUT);
        peer.assert_closed();
    });
}

#[test]
fn untrusted_certificate_is_refused() {
    timed(|| async move {
        let broker = MockBroker::tls(&ServerTls::new());
        let accept = broker.accept_thread();

        let err = create(&broker, Tls::new(client_config(None), server_name()))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), INVALID_DATA);
        accept.join().unwrap().assert_closed();
    });
}

#[test]
fn certificate_for_another_name_is_refused() {
    timed(|| async move {
        let server = ServerTls::new();
        let broker = MockBroker::tls(&server);
        let accept = broker.accept_thread();

        let name = "example.com".try_into().unwrap();
        let err = create(&broker, Tls::new(server.client_config(), name))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), INVALID_DATA);
        accept.join().unwrap().assert_closed();
    });
}

#[test]
fn handshake_has_a_timeout() {
    timed(|| async move {
        const TIMEOUT: Duration = Duration::from_millis(300);

        // The connection is accepted by the system, but nothing answers
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tls = Tls::new(client_config(None), server_name());

        let start = Instant::now();
        let err = Connection::create_tls(listener.local_addr().unwrap(), TIMEOUT, tls)
            .await
            .unwrap_err();

        assert_eq!(err.kind(), TIMED_OUT);
        assert!(start.elapsed() >= TIMEOUT - SHORT && start.elapsed() < 5 * TIMEOUT);
    });
}

/// The broker is not using TLS.
#[test]
fn plain_text_answer_is_refused() {
    timed(|| async move {
        let broker = MockBroker::new();
        let accept = std::thread::spawn({
            let accept = broker.accept_thread();
            move || {
                let mut peer = accept.join().unwrap();
                peer.send(&connack(false, 0).repeat(10));

                peer
            }
        });

        let err = create(&broker, Tls::new(client_config(None), server_name()))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), INVALID_DATA);
        accept.join().unwrap();
    });
}

/// The bytes already encrypted are not lost with the future.
#[test]
fn cancelled_publish_is_completed_by_the_next_packet() {
    timed(|| async move {
        let (_broker, mut client, mut peer) = client().await;
        let payload = vec![0x42; BIG];

        let publish = client.publish(PublishBuilder::new("big", &payload));
        let res = tokio::time::timeout(Duration::from_millis(200), publish).await;
        assert!(res.is_err(), "the publish must be waiting for the peer");

        let server = std::thread::spawn(move || {
            let big = peer.next_packet(4 * WAIT).expect("PUBLISH").publish();
            assert!(big.payload == vec![0x42; BIG]);
            assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"next");
            peer.send(&pingresp());
            assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
            peer.assert_closed();
        });

        client
            .publish(PublishBuilder::new("a/b", b"next"))
            .await
            .unwrap();
        assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));
        client.disconnect().await.unwrap();
        server.join().unwrap();
    });
}

/// The DISCONNECT is sent after all the other bytes.
#[test]
fn disconnect_waits_for_a_slow_server() {
    timed(|| async move {
        let (_broker, client, mut peer) = client().await;
        let payload = vec![0x42; BIG];

        let publish = client.publish(PublishBuilder::new("big", &payload));
        let res = tokio::time::timeout(Duration::from_millis(100), publish).await;
        assert!(res.is_err(), "the publish must be waiting for the peer");

        let disconnect = tokio::spawn(async move { client.disconnect().await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!disconnect.is_finished());

        let big = peer.next_packet(4 * WAIT).expect("PUBLISH").publish();
        assert_eq!(big.payload.len(), BIG);
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
        peer.assert_closed();
        disconnect.await.unwrap().unwrap();
    });
}

/// The server reads less than what is encrypted at once, but it's not dead.
#[test]
fn slow_upload_is_not_interrupted() {
    const KEEP_ALIVE: Duration = Duration::from_secs(1);

    timed(|| async move {
        let (_broker, client, peer) = client_with(&ServerTls::new(), 1).await;
        let (mut reader, writer) = client.split();
        let recv = tokio::spawn(async move { reader.recv().await.map(drop) });

        // About 3 seconds
        let peer = peer.read_slowly(BIG, 128 * 1024, Duration::from_millis(12));
        let start = Instant::now();
        writer
            .publish(PublishBuilder::new("a/b", &vec![0x42; BIG]))
            .await
            .unwrap();

        assert!(start.elapsed() > 2 * KEEP_ALIVE, "{:?}", start.elapsed());
        assert!(!recv.is_finished());
        drop(peer.join().unwrap());
    });
}
