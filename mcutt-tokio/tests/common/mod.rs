//! Shared harness for the MQTT v3.1.1 normative statement tests.
//!
//! The tests are black-box: they only use the public API of `mcutt-tokio` and talk to it through a mock
//! broker, see the `mcutt-test` crate.

#![allow(dead_code)]

use std::num::NonZero;

use mcutt_tokio::mcutt_core::bytes::Error;
use mcutt_tokio::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::PublishAck;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_store::{MemoryStore, Store};
use mcutt_tokio::{BrokerUrl, ClientBuilder, NeedsStore, Options, Receiver, Sender, TlsChosen};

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

/// Client type used in the tests.
pub type Client = mcutt_tokio::Client;

/// Client with a connection, for the tests shared with the other async clients.
pub type Connected = Client;

/// Checks that the client closed the connection by itself, it's dropped only after it.
pub fn assert_closed(client: Connected, peer: &mut MockPeer) {
    peer.assert_closed();
    drop(client);
}

/// Returns the URL of the broker.
pub fn url(broker: &MockBroker) -> BrokerUrl {
    broker.url().parse().expect("valid URL")
}

/// Builder without a store, most of the tests use a new one.
pub type Builder = ClientBuilder<NeedsStore, TlsChosen>;

/// Returns a builder with the default client id.
pub fn builder() -> Builder {
    builder_for(CLIENT_ID)
}

/// Returns a builder with another client id.
pub fn builder_for(client_id: &str) -> Builder {
    Client::builder(client_id)
        .without_tls()
        .timeout(CONN_TIMEOUT)
}

/// Connects a new client to a new broker and returns the CONNECT that was sent.
///
/// The broker answers with a successful CONNACK.
pub async fn connected(builder: Builder) -> (MockBroker, Client, MockPeer, RawPacket) {
    connected_with(builder.store(MemoryStore::new()), false).await
}

async fn connected_with<T: Store + Send>(
    builder: ClientBuilder<T, TlsChosen>,
    session_present: bool,
) -> (MockBroker, mcutt_tokio::Client<T>, MockPeer, RawPacket) {
    let broker = MockBroker::new();
    let accept = broker.accept_later(connack(session_present, 0));

    let mut client = builder.build().expect("valid settings");
    client.connect(&url(&broker)).await.expect("client connect");

    let (peer, connect) = accept.join().expect("broker thread");

    (broker, client, peer, connect)
}

/// Connects a new client, the broker sends the bytes instead of the CONNACK.
///
/// It returns the result of the connection.
pub async fn connect_answered(
    builder: Builder,
    answer: Vec<u8>,
) -> (Result<ConnAck, Error>, MockPeer) {
    let broker = MockBroker::new();
    let accept = broker.accept_later(answer);

    let mut client = builder
        .store(MemoryStore::new())
        .build()
        .expect("valid settings");
    let res = client.connect(&url(&broker)).await;

    (res, accept.join().expect("broker thread").0)
}

/// Connects a default client with a valid client id and a clean session.
pub async fn default_client() -> (MockBroker, Client, MockPeer) {
    let (broker, client, peer, _connect) = connected(builder().clean_session()).await;

    (broker, client, peer)
}

/// Client id used by [`resume`] and [`default_client`].
pub const CLIENT_ID: &str = "mcutt-test";

/// Connects a new client with the store of a previous one, without a clean session.
pub async fn resume<T: Store + Send>(
    store: T,
    session_present: bool,
) -> (MockBroker, mcutt_tokio::Client<T>, MockPeer) {
    connect_with_store(store, builder(), session_present).await
}

/// Connects a new client with the store of a previous one.
pub async fn connect_with_store<T: Store + Send>(
    store: T,
    builder: Builder,
    session_present: bool,
) -> (MockBroker, mcutt_tokio::Client<T>, MockPeer) {
    let (broker, client, peer, _connect) =
        connected_with(builder.store(store), session_present).await;

    (broker, client, peer)
}

/// Connects a client with the limits, a new store and a clean session.
pub async fn client_with(options: Options) -> (MockBroker, Client, MockPeer) {
    let builder = builder().clean_session().options(options);
    let (broker, client, peer, _connect) = connected(builder).await;

    (broker, client, peer)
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
pub async fn send_publish<S: Sender + Sync>(
    sender: &S,
    payload: &[u8],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> NonZero<u16> {
    let pkid = sender.reserve_pkid().expect("free pkid");

    sender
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
