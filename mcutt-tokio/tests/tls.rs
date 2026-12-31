//! Connections using TLS.
#![cfg(feature = "rustls")]

mod common;

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mcutt_test::tls::{ServerTls, client_config};
use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::rustls::version::{TLS12, TLS13};
use mcutt_tokio::rustls::{ClientConfig, SupportedProtocolVersion};
use mcutt_tokio::{
    BrokerUrl, Client, ClientBuilder, MemoryStore, Options, Receiver, Sender, TlsChosen,
};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::{
    CLIENT_ID, CONN_TIMEOUT, SHORT, WAIT, assert_writers_in_order, publish_later, recv_and_ack,
    send_publish, url,
};
use mcutt_test::{
    AsyncBroker, AsyncPeer, TEST_TIMEOUT, connack, pingresp, puback, pubcomp, publish_qos0,
    publish_qos1, pubrec, qos1, qos2,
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
async fn client_with(server: &ServerTls, keep_alive: u16) -> (AsyncBroker, Client, AsyncPeer) {
    let broker = AsyncBroker::tls(server);
    let accept = broker.accept_later(connack(false, 0));
    let options = Options::new()
        .max_send_size(2 * BIG)
        .max_receive_size(2 * BIG);

    let mut client = builder(server.client_config())
        .keep_alive(KeepAlive::from(keep_alive))
        .options(options)
        .build()
        .unwrap();
    client.connect(&url(&broker)).await.unwrap();

    let (peer, _) = accept.await.unwrap();

    (broker, client, peer)
}

async fn client() -> (AsyncBroker, Client, AsyncPeer) {
    client_with(&ServerTls::new(), 60).await
}

/// Connects a client that trusts only the certificates of the system, or the ones of the server.
async fn connect_err(broker: &AsyncBroker, server: Option<&ServerTls>) -> ErrorKind {
    let config = server.map_or_else(|| client_config(None), ServerTls::client_config);
    let mut client = builder(config).build().unwrap();

    client.connect(&tls_url(broker)).await.unwrap_err().kind()
}

/// Returns a `mqtts` URL, also if the broker is not using TLS.
fn tls_url(broker: &AsyncBroker) -> BrokerUrl {
    format!("mqtts://{}", broker.addr()).parse().unwrap()
}

const INVALID_DATA: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::InvalidData);
const TIMED_OUT: ErrorKind = ErrorKind::StdIo(std::io::ErrorKind::TimedOut);

#[rstest]
#[case::tls12(&TLS12)]
#[case::tls13(&TLS13)]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn sends_and_receives(#[case] version: &'static SupportedProtocolVersion) {
    let (_broker, mut client, mut peer) =
        client_with(&ServerTls::with_versions(&[version]), 60).await;

    client
        .publish(PublishBuilder::new("a/b", b"qos0"))
        .await
        .unwrap();
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"qos0"
    );

    let pkid = send_publish(&client, b"qos1", qos1).await;
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"qos1"
    );
    peer.send(&puback(pkid.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

    let pkid = send_publish(&client, b"qos2", qos2).await;
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"qos2"
    );
    peer.send(&pubrec(pkid.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), pkid.get());
    peer.send(&pubcomp(pkid.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

    peer.send(&publish_qos1("a/b", 7, false, b"received")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"received");
    assert_eq!(peer.expect_packet("PUBACK").await.pkid(), 7);

    client.disconnect().await.unwrap();
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    peer.assert_closed().await;
}

/// The next packets are already decrypted, the socket is not readable again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn receives_many_packets_of_the_same_record() {
    let (_broker, mut client, mut peer) = client().await;

    let packets: Vec<u8> = (0..100)
        .flat_map(|i| publish_qos0("a/b", &[i; 100]))
        .collect();
    peer.send(&packets).await;

    for i in 0..100 {
        assert_eq!(recv_and_ack(&mut client).await.1, [i; 100]);
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn receives_a_packet_split_in_many_records() {
    let (_broker, mut client, peer) = client().await;

    let peer = peer.send_slowly(publish_qos0("a/b", b"payload"), 1, Duration::from_millis(1));
    assert_eq!(recv_and_ack(&mut client).await.1, b"payload");
    peer.await.unwrap();
}

/// It doesn't fit in a record, nor in the buffers of the socket.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn sends_and_receives_a_big_packet() {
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
    let packet = peer.next_packet(4 * WAIT).await.expect("PUBLISH").publish();
    assert!(packet.payload == payload);

    let mut client = sender.await.unwrap();
    let packet = publish_qos0("a/b", &payload);
    let peer = tokio::spawn(async move {
        peer.send(&packet).await;

        peer
    });
    assert!(recv_and_ack(&mut client).await.1 == payload);
    peer.await.unwrap();
}

/// The reader must not wait for a writer that is blocked, the server could be waiting for it.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn receives_while_a_write_is_blocked() {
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
        peer.send(&publish_qos0("a/b", &[0x24; 1000])).await;
        assert!(matches!(reader.recv().await.unwrap(), Packet::Publish(_)));
    }

    let packet = peer.next_packet(4 * WAIT).await.expect("PUBLISH").publish();
    assert_eq!(packet.payload.len(), BIG);
    sender.await.unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn many_writers_keep_their_order() {
    let (_broker, client, mut peer) = client().await;
    let (_reader, writer) = client.split();

    assert_writers_in_order(writer, &mut peer).await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn halves_are_used_by_many_threads() {
    const COUNT: usize = 500;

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
        assert_eq!(
            peer.expect_packet("PUBLISH").await.publish().payload,
            [0x42; 300]
        );
    }
    for writer in writers {
        writer.await.unwrap();
    }
    recv.await.unwrap();
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn keys_can_be_changed() {
    let (_broker, mut client, mut peer) = client().await;

    for _ in 0..3 {
        peer.refresh_keys().await;
        peer.send(&publish_qos0("a/b", b"received")).await;
        assert_eq!(recv_and_ack(&mut client).await.1, b"received");

        client
            .publish(PublishBuilder::new("a/b", b"sent"))
            .await
            .unwrap();
        assert_eq!(
            peer.expect_packet("PUBLISH").await.publish().payload,
            b"sent"
        );
    }
}

/// It uses the same settings, also after a failed attempt.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn reconnects_and_sends_the_stored_packets() {
    let (broker, client, mut peer) = client().await;
    let (mut client, writer) = client.split();

    for _ in 0..3 {
        let unacked = send_publish(&writer, b"unacked", qos1).await;
        peer.expect_packet("PUBLISH").await;

        peer.shutdown();
        assert!(client.recv().await.is_err());
        let waiting = publish_later(&writer, [b"waiting"], qos1).await;

        // The certificate is not trusted
        let other = AsyncBroker::tls(&ServerTls::new());
        let accept = other.accept_task();
        let err = client.connect(&url(&other)).await.unwrap_err();
        assert_eq!(err.kind(), INVALID_DATA);
        accept.await.unwrap();

        let accept = broker.accept_later(connack(true, 0));
        client.connect(&url(&broker)).await.unwrap();
        peer = accept.await.unwrap().0;

        let publish = peer.expect_packet("PUBLISH").await.publish();
        assert_eq!((publish.pkid, publish.dup), (Some(unacked.get()), true));
        let [waiting] = waiting.await.unwrap();
        let publish = peer.expect_packet("PUBLISH").await.publish();
        assert_eq!((publish.pkid, publish.dup), (Some(waiting.get()), false));

        for pkid in [unacked, waiting] {
            peer.send(&puback(pkid.get())).await;
            assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
        }
    }
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn keep_alive_detects_a_silent_server() {
    let (_broker, mut client, mut peer) = client_with(&ServerTls::new(), 1).await;
    let recv = tokio::spawn(async move {
        assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));

        client.recv().await.map(drop).unwrap_err().kind()
    });

    peer.expect_ping().await;
    peer.send(&pingresp()).await;
    peer.expect_ping().await;

    assert_eq!(recv.await.unwrap(), TIMED_OUT);
    peer.assert_closed().await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn untrusted_certificate_is_refused() {
    let broker = AsyncBroker::tls(&ServerTls::new());
    let accept = broker.accept_task();

    assert_eq!(connect_err(&broker, None).await, INVALID_DATA);
    accept.await.unwrap().assert_closed().await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn certificate_for_another_name_is_refused() {
    let server = ServerTls::with_name("example.com");
    let broker = AsyncBroker::tls(&server);
    let accept = broker.accept_task();

    assert_eq!(connect_err(&broker, Some(&server)).await, INVALID_DATA);
    accept.await.unwrap().assert_closed().await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn handshake_has_a_timeout() {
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
    let err = client.connect(&broker).await.unwrap_err();

    assert_eq!(err.kind(), TIMED_OUT);
    assert!(start.elapsed() >= TIMEOUT - SHORT && start.elapsed() < 5 * TIMEOUT);
}

/// The broker is not using TLS.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn plain_text_answer_is_refused() {
    let broker = AsyncBroker::new();
    let accept = tokio::spawn({
        let accept = broker.accept_task();
        async move {
            let mut peer = accept.await.unwrap();
            peer.send(&connack(false, 0).repeat(10)).await;

            peer
        }
    });

    assert_eq!(connect_err(&broker, None).await, INVALID_DATA);
    accept.await.unwrap();
}

/// The bytes already encrypted are not lost with the future.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn cancelled_publish_is_completed_by_the_next_packet() {
    let (_broker, mut client, mut peer) = client().await;
    let payload = vec![0x42; BIG];

    let publish = client.publish(PublishBuilder::new("big", &payload));
    let res = tokio::time::timeout(Duration::from_millis(200), publish).await;
    assert!(res.is_err(), "the publish must be waiting for the peer");

    let server = tokio::spawn(async move {
        let big = peer.next_packet(4 * WAIT).await.expect("PUBLISH").publish();
        assert!(big.payload == vec![0x42; BIG]);
        assert_eq!(
            peer.expect_packet("PUBLISH").await.publish().payload,
            b"next"
        );
        peer.send(&pingresp()).await;
        assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
        peer.assert_closed().await;
    });

    client
        .publish(PublishBuilder::new("a/b", b"next"))
        .await
        .unwrap();
    assert!(matches!(client.recv().await.unwrap(), Packet::PingResp(_)));
    client.disconnect().await.unwrap();
    server.await.unwrap();
}

/// The DISCONNECT is sent after all the other bytes.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_waits_for_a_slow_server() {
    let (_broker, client, mut peer) = client().await;
    let payload = vec![0x42; BIG];

    let publish = client.publish(PublishBuilder::new("big", &payload));
    let res = tokio::time::timeout(Duration::from_millis(100), publish).await;
    assert!(res.is_err(), "the publish must be waiting for the peer");

    let disconnect = tokio::spawn(async move { client.disconnect().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!disconnect.is_finished());

    let big = peer.next_packet(4 * WAIT).await.expect("PUBLISH").publish();
    assert_eq!(big.payload.len(), BIG);
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    peer.assert_closed().await;
    disconnect.await.unwrap().unwrap();
}

/// The server reads less than what is encrypted at once, but it's not dead.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn slow_upload_is_not_interrupted() {
    const KEEP_ALIVE: Duration = Duration::from_secs(1);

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
    drop(peer.await.unwrap());
}

/// It never falls back to TCP.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn needs_a_configuration() {
    let broker = AsyncBroker::new();
    let mut client = common::builder().store(MemoryStore::new()).build().unwrap();

    let err = client.connect(&tls_url(&broker)).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);
    broker.assert_no_client().await;

    // The client can still be used
    let accept = broker.accept_later(connack(false, 0));
    client.connect(&url(&broker)).await.unwrap();
    accept.await.unwrap();
}

/// The scheme of each URL selects how to connect.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn changes_from_tcp_to_tls() {
    let server = ServerTls::new();
    let mut client = builder(server.client_config()).build().unwrap();

    for broker in [
        AsyncBroker::new(),
        AsyncBroker::tls(&server),
        AsyncBroker::new(),
    ] {
        let accept = broker.accept_later(connack(false, 0));
        client.connect(&url(&broker)).await.unwrap();
        let (mut peer, _) = accept.await.unwrap();

        peer.send(&publish_qos0("a/b", b"payload")).await;
        assert_eq!(recv_and_ack(&mut client).await.1, b"payload");

        peer.shutdown();
        assert!(client.recv().await.is_err());
    }
}
