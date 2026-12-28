//! Shared harness for the MQTT v3.1.1 normative statement tests.
//!
//! The tests are black-box: they only use the public API of `mcutt-tokio` and talk to it through a mock
//! broker, see the `mcutt-test` crate.

#![allow(dead_code)]

use std::num::NonZero;

use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::PublishAck;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_store::MemoryStore;
use mcutt_tokio::{Connection, Options, Receiver, Sender};

pub use mcutt_test::*;

/// Runs the test in a runtime, failing if it doesn't complete in time.
///
/// The [`MockPeer`] blocks the thread, so the runtime needs other ones for the spawned tasks.
pub fn timed<T, F, Fut>(f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T>,
{
    mcutt_test::timed(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(f())
    })
}

/// Client connection type used in the tests.
pub type Client = Connection;

/// Opens a client connection to the broker.
pub trait BrokerClient {
    /// Creates a client connected at the TCP level, without sending the CONNECT.
    fn client(&self) -> impl Future<Output = (Client, MockPeer)> + Send;
}

impl BrokerClient for MockBroker {
    async fn client(&self) -> (Client, MockPeer) {
        let client = Connection::create(self.addr(), CONN_TIMEOUT)
            .await
            .expect("client connection");
        let peer = self.accept();

        (client, peer)
    }
}

/// Connects a new client to a new broker and returns the CONNECT that was sent.
///
/// The broker answers with a successful CONNACK.
pub async fn connected(builder: ConnectBuilder<'_>) -> (MockBroker, Client, MockPeer, RawPacket) {
    let broker = MockBroker::new();
    let (mut client, mut peer) = broker.client().await;

    // Write the CONNACK before the CONNECT is sent, the bytes will wait in the socket buffer.
    peer.send(&connack(false, 0));

    client.connect(builder).await.expect("client connect");

    let connect = peer.expect_packet("CONNECT");
    assert_eq!(connect.packet_type(), 1, "first packet must be CONNECT");

    (broker, client, peer, connect)
}

/// Connects a default client with a valid client id and a clean session.
pub async fn default_client() -> (MockBroker, Client, MockPeer) {
    let builder = ConnectBuilder::create(CLIENT_ID)
        .expect("valid client id")
        .clean_session();

    let (broker, client, peer, _connect) = connected(builder).await;

    (broker, client, peer)
}

/// Client id used by [`resume`] and [`default_client`].
pub const CLIENT_ID: &str = "mcutt-test";

/// Connects a new client with the store of a previous one, without a clean session.
pub async fn resume(store: MemoryStore, session_present: bool) -> (MockBroker, Client, MockPeer) {
    let connect = ConnectBuilder::create(CLIENT_ID).expect("valid client id");

    connect_with_store(store, connect, session_present).await
}

/// Connects a new client with the store of a previous one.
pub async fn connect_with_store(
    store: MemoryStore,
    connect: ConnectBuilder<'_>,
    session_present: bool,
) -> (MockBroker, Client, MockPeer) {
    connect_with_options(store, connect, session_present, Options::new()).await
}

/// Connects a new client with the store of a previous one and the limits.
pub async fn connect_with_options(
    store: MemoryStore,
    connect: ConnectBuilder<'_>,
    session_present: bool,
    options: Options,
) -> (MockBroker, Client, MockPeer) {
    let broker = MockBroker::new();
    let mut client = Connection::create_with_options(broker.addr(), CONN_TIMEOUT, store, options)
        .await
        .expect("client connection");
    let mut peer = broker.accept();

    peer.send(&connack(session_present, 0));
    client.connect(connect).await.expect("client connect");
    peer.expect_packet("CONNECT");

    (broker, client, peer)
}

/// Connects a client with the limits, a new store and a clean session.
pub async fn client_with(options: Options) -> (MockBroker, Client, MockPeer) {
    let connect = ConnectBuilder::create(CLIENT_ID)
        .expect("valid client id")
        .clean_session();

    connect_with_options(MemoryStore::new(), connect, false, options).await
}

/// The broker sends the bytes: the client MUST reject them and close the Network Connection.
pub fn assert_rejected_and_closed(bytes: Vec<u8>) {
    timed(move || async move {
        let (_broker, mut client, mut peer) = default_client().await;

        peer.send(&bytes);

        assert!(
            client.recv().await.is_err(),
            "the client must reject the packet: {bytes:02x?}"
        );
        peer.assert_closed();
    });
}

/// Reserves a packet identifier and publishes to `a/b` with it.
pub async fn send_publish(
    client: &Client,
    payload: &[u8],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> NonZero<u16> {
    let pkid = client.reserve_pkid().expect("free pkid");

    client
        .publish(PublishBuilder::new("a/b", payload).qos(qos(pkid)))
        .await
        .expect("send PUBLISH");

    pkid
}

/// Receives a PINGRESP, so the identifier of the acknowledgement received before it is released.
pub async fn recv_ping(client: &mut Client, peer: &mut MockPeer) {
    peer.send(&pingresp());

    let pkt = client.recv().await.expect("recv PINGRESP");
    assert!(
        matches!(pkt, Packet::PingResp(_)),
        "expected PINGRESP, got {pkt}"
    );
}

/// Receives a PUBLISH, returning its topic and payload.
pub async fn recv_publish(client: &mut Client) -> (String, Vec<u8>, Option<PublishAck>) {
    let pkt = client.recv().await.expect("recv PUBLISH");

    let Packet::Publish(p) = pkt else {
        panic!("expected PUBLISH, got {pkt}");
    };

    (p.topic().to_string(), p.payload().to_vec(), p.ack())
}

/// Acknowledges a received PUBLISH as the application, if it has QoS 1 or 2.
pub async fn ack_publish(client: &Client, ack: Option<PublishAck>) {
    if let Some(ack) = ack {
        client.ack(ack).await.expect("ack PUBLISH");
    }
}

/// Receives a PUBLISH and acknowledges it as the application, returning the topic and payload.
pub async fn recv_and_ack(client: &mut Client) -> (String, Vec<u8>) {
    let (topic, payload, ack) = recv_publish(client).await;

    ack_publish(client, ack).await;

    (topic, payload)
}

/// Calls `recv` until the sentinel PUBLISH is received, returning what was surfaced before it.
pub async fn recv_until_sentinel(client: &mut Client) -> Vec<Received> {
    let mut out = Vec::new();

    loop {
        let pkt = client.recv().await.expect("recv before the sentinel");

        match pkt {
            Packet::Publish(p) if p.topic() == SENTINEL => return out,
            Packet::Publish(p) => {
                out.push(Received::Publish {
                    topic: p.topic().to_string(),
                    payload: p.payload().to_vec(),
                });

                let ack = p.ack();
                ack_publish(client, ack).await;
            }
            other => out.push(Received::Other(other.to_string())),
        }
    }
}
