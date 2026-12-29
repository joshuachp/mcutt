//! Connections using TLS.
#![cfg(feature = "rustls")]

mod common;

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mcutt_sync::mcutt_core::bytes::ErrorKind;
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_sync::rustls::version::{TLS12, TLS13};
use mcutt_sync::rustls::{ClientConfig, SupportedProtocolVersion};
use mcutt_sync::{
    BrokerUrl, Client, ClientBuilder, MemoryStore, Options, Receiver, Sender, TlsChosen,
};
use mcutt_test::tls::{ServerTls, client_config};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::{CLIENT_ID, CONN_TIMEOUT, SHORT, WAIT, recv_and_ack, send_publish, url};
use mcutt_test::{
    MockBroker, MockPeer, connack, pingresp, puback, pubcomp, publish_qos0, publish_qos1, pubrec,
    qos1, qos2, timed,
};

/// Too big for the socket buffers.
const BIG: usize = 32 * 1024 * 1024;

fn builder(config: Arc<ClientConfig>) -> ClientBuilder<MemoryStore, TlsChosen> {
    Client::builder(CLIENT_ID)
        .store(MemoryStore::new())
        .timeout(CONN_TIMEOUT)
        .tls_config(config)
}

/// Connects a client without a clean session.
fn client_with(server: &ServerTls, keep_alive: u16) -> (MockBroker, Client, MockPeer) {
    let broker = MockBroker::tls(server);
    let accept = broker.accept_later(connack(false, 0));
    let options = Options::new()
        .max_send_size(2 * BIG)
        .max_receive_size(2 * BIG);

    let mut client = builder(server.client_config())
        .keep_alive(KeepAlive::from(keep_alive))
        .options(options)
        .build()
        .unwrap();
    client.connect(&url(&broker)).unwrap();

    let (peer, _) = accept.join().unwrap();

    (broker, client, peer)
}

fn client() -> (MockBroker, Client, MockPeer) {
    client_with(&ServerTls::new(), 60)
}

/// Connects a client that trusts only the certificates of the system, or the ones of the server.
fn connect_err(broker: &MockBroker, server: Option<&ServerTls>) -> ErrorKind {
    let config = server.map_or_else(|| client_config(None), ServerTls::client_config);
    let mut client = builder(config).build().unwrap();

    client.connect(&tls_url(broker)).unwrap_err().kind()
}

/// Returns a `mqtts` URL, also if the broker is not using TLS.
fn tls_url(broker: &MockBroker) -> BrokerUrl {
    format!("mqtts://{}", broker.addr()).parse().unwrap()
}

const INVALID_DATA: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::InvalidData);
const TIMED_OUT: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::TimedOut);

#[rstest]
#[case::tls12(&TLS12)]
#[case::tls13(&TLS13)]
fn sends_and_receives(#[case] version: &'static SupportedProtocolVersion) {
    timed(move || {
        let (_broker, mut client, mut peer) =
            client_with(&ServerTls::with_versions(&[version]), 60);

        client.publish(PublishBuilder::new("a/b", b"qos0")).unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"qos0");

        let pkid = send_publish(&client, b"qos1", qos1);
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"qos1");
        peer.send(&puback(pkid.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));

        let pkid = send_publish(&client, b"qos2", qos2);
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"qos2");
        peer.send(&pubrec(pkid.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));
        assert_eq!(peer.expect_packet("PUBREL").pkid(), pkid.get());
        peer.send(&pubcomp(pkid.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubComp(_)));

        peer.send(&publish_qos1("a/b", 7, false, b"received"));
        assert_eq!(recv_and_ack(&mut client).1, b"received");
        assert_eq!(peer.expect_packet("PUBACK").pkid(), 7);

        client.disconnect().unwrap();
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
        peer.assert_closed();
    });
}

/// The next packets are already decrypted, the socket is not readable again.
#[test]
fn receives_many_packets_of_the_same_record() {
    timed(|| {
        let (_broker, mut client, mut peer) = client();

        let packets: Vec<u8> = (0..100)
            .flat_map(|i| publish_qos0("a/b", &[i; 100]))
            .collect();
        peer.send(&packets);

        for i in 0..100 {
            assert_eq!(recv_and_ack(&mut client).1, [i; 100]);
        }
    });
}

#[test]
fn receives_a_packet_split_in_many_records() {
    timed(|| {
        let (_broker, mut client, peer) = client();

        let peer = peer.send_slowly(publish_qos0("a/b", b"payload"), 1, Duration::from_millis(1));
        assert_eq!(recv_and_ack(&mut client).1, b"payload");
        peer.join().unwrap();
    });
}

/// It doesn't fit in a record, nor in the buffers of the socket.
#[test]
fn sends_and_receives_a_big_packet() {
    timed(|| {
        let (_broker, client, mut peer) = client();
        let payload: Vec<u8> = (0..BIG).map(|i| (i % 251) as u8).collect();

        let sender = std::thread::spawn({
            let payload = payload.clone();
            move || {
                client
                    .publish(PublishBuilder::new("a/b", &payload))
                    .unwrap();

                client
            }
        });
        let packet = peer.next_packet(4 * WAIT).expect("PUBLISH").publish();
        assert!(packet.payload == payload);

        let mut client = sender.join().unwrap();
        let packet = publish_qos0("a/b", &payload);
        let peer = std::thread::spawn(move || {
            peer.send(&packet);

            peer
        });
        assert!(recv_and_ack(&mut client).1 == payload);
        peer.join().unwrap();
    });
}

/// The reader must not wait for a writer that is blocked, the server could be waiting for it.
#[test]
fn receives_while_a_write_is_blocked() {
    timed(|| {
        let (_broker, client, mut peer) = client();
        let (mut reader, writer) = client.split();

        let sender = std::thread::spawn(move || {
            writer
                .publish(PublishBuilder::new("a/b", &vec![0x42; BIG]))
                .unwrap();

            writer
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!sender.is_finished());

        for _ in 0..100 {
            peer.send(&publish_qos0("a/b", &[0x24; 1000]));
            assert!(matches!(reader.recv().unwrap(), Packet::Publish(_)));
        }

        let packet = peer.next_packet(4 * WAIT).expect("PUBLISH").publish();
        assert_eq!(packet.payload.len(), BIG);
        sender.join().unwrap();
    });
}

#[test]
fn halves_are_used_by_many_threads() {
    const COUNT: usize = 500;

    timed(|| {
        let (_broker, client, mut peer) = client();
        let (mut reader, writer) = client.split();

        let writers: Vec<_> = (0..4)
            .map(|_| {
                let writer = writer.clone();
                std::thread::spawn(move || {
                    for _ in 0..COUNT {
                        writer
                            .publish(PublishBuilder::new("a/b", &[0x42; 300]))
                            .unwrap();
                    }
                })
            })
            .collect();
        peer.send_repeatedly(publish_qos0("c/d", b"payload"), Duration::ZERO);
        let recv = std::thread::spawn(move || {
            for _ in 0..COUNT {
                assert!(matches!(reader.recv().unwrap(), Packet::Publish(_)));
            }

            reader
        });

        for _ in 0..4 * COUNT {
            assert_eq!(peer.expect_packet("PUBLISH").publish().payload, [0x42; 300]);
        }
        for writer in writers {
            writer.join().unwrap();
        }
        recv.join().unwrap();
    });
}

/// The broker must not hang if the client stops receiving, or neither can send.
#[test]
fn peer_reads_while_its_writes_are_blocked() {
    timed(|| {
        let (_broker, client, mut peer) = client();

        peer.send_repeatedly(publish_qos0("c/d", &[0x42; 16 * 1024]), Duration::ZERO);
        // Until the buffers of the socket are full
        std::thread::sleep(Duration::from_millis(500));

        client.publish(PublishBuilder::new("a/b", b"sent")).unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"sent");
    });
}

#[test]
fn keys_can_be_changed() {
    timed(|| {
        let (_broker, mut client, mut peer) = client();

        for _ in 0..3 {
            peer.refresh_keys();
            peer.send(&publish_qos0("a/b", b"received"));
            assert_eq!(recv_and_ack(&mut client).1, b"received");

            client.publish(PublishBuilder::new("a/b", b"sent")).unwrap();
            assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"sent");
        }
    });
}

/// It uses the same settings, also after a failed attempt.
#[test]
fn reconnects_and_sends_the_stored_packets() {
    timed(|| {
        let (broker, mut client, mut peer) = client();

        for _ in 0..3 {
            let unacked = send_publish(&client, b"unacked", qos1);
            peer.expect_packet("PUBLISH");

            peer.shutdown();
            assert!(client.recv().is_err());
            let queued = send_publish(&client, b"queued", qos1);

            // The certificate is not trusted
            let other = MockBroker::tls(&ServerTls::new());
            let accept = other.accept_thread();
            let err = client.connect(&url(&other)).unwrap_err();
            assert_eq!(err.kind(), INVALID_DATA);
            accept.join().unwrap();

            let accept = broker.accept_later(connack(true, 0));
            client.connect(&url(&broker)).unwrap();
            peer = accept.join().unwrap().0;

            for (pkid, dup) in [(unacked, true), (queued, false)] {
                let publish = peer.expect_packet("PUBLISH").publish();
                assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), dup));
                peer.send(&puback(pkid.get()));
                assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));
            }
        }
    });
}

#[test]
fn keep_alive_detects_a_silent_server() {
    timed(|| {
        let (_broker, mut client, mut peer) = client_with(&ServerTls::new(), 1);
        let recv = std::thread::spawn(move || {
            assert!(matches!(client.recv().unwrap(), Packet::PingResp(_)));

            client.recv().map(drop).unwrap_err().kind()
        });

        peer.expect_ping();
        peer.send(&pingresp());
        peer.expect_ping();

        assert_eq!(recv.join().unwrap(), TIMED_OUT);
        peer.assert_closed();
    });
}

#[test]
fn untrusted_certificate_is_refused() {
    timed(|| {
        let broker = MockBroker::tls(&ServerTls::new());
        let accept = broker.accept_thread();

        assert_eq!(connect_err(&broker, None), INVALID_DATA);
        accept.join().unwrap().assert_closed();
    });
}

#[test]
fn certificate_for_another_name_is_refused() {
    timed(|| {
        let server = ServerTls::with_name("example.com");
        let broker = MockBroker::tls(&server);
        let accept = broker.accept_thread();

        assert_eq!(connect_err(&broker, Some(&server)), INVALID_DATA);
        accept.join().unwrap().assert_closed();
    });
}

#[test]
fn handshake_has_a_timeout() {
    timed(|| {
        const TIMEOUT: Duration = Duration::from_millis(300);

        // The connection is accepted by the system, but nothing answers
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let broker: BrokerUrl = format!("mqtts://{addr}").parse().unwrap();
        let mut client = builder(client_config(None))
            .timeout(TIMEOUT)
            .build()
            .unwrap();

        let start = Instant::now();
        let err = client.connect(&broker).unwrap_err();

        assert_eq!(err.kind(), TIMED_OUT);
        assert!(start.elapsed() >= TIMEOUT - SHORT && start.elapsed() < 5 * TIMEOUT);
    });
}

/// The broker is not using TLS.
#[test]
fn plain_text_answer_is_refused() {
    timed(|| {
        let broker = MockBroker::new();
        let accept = std::thread::spawn({
            let accept = broker.accept_thread();
            move || {
                let mut peer = accept.join().unwrap();
                peer.send(&connack(false, 0).repeat(10));

                peer
            }
        });

        assert_eq!(connect_err(&broker, None), INVALID_DATA);
        accept.join().unwrap();
    });
}

/// It never falls back to TCP.
#[test]
fn needs_a_configuration() {
    timed(|| {
        let broker = MockBroker::new();
        let mut client = common::builder().store(MemoryStore::new()).build().unwrap();

        let err = client.connect(&tls_url(&broker)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
        broker.assert_no_client();

        // The client can still be used
        let accept = broker.accept_later(connack(false, 0));
        client.connect(&url(&broker)).unwrap();
        accept.join().unwrap();
    });
}

/// The scheme of each URL selects how to connect.
#[test]
fn changes_from_tcp_to_tls() {
    timed(|| {
        let server = ServerTls::new();
        let mut client = builder(server.client_config()).build().unwrap();

        for broker in [
            MockBroker::new(),
            MockBroker::tls(&server),
            MockBroker::new(),
        ] {
            let accept = broker.accept_later(connack(false, 0));
            client.connect(&url(&broker)).unwrap();
            let (mut peer, _) = accept.join().unwrap();

            peer.send(&publish_qos0("a/b", b"payload"));
            assert_eq!(recv_and_ack(&mut client).1, b"payload");

            peer.shutdown();
            assert!(client.recv().is_err());
        }
    });
}
