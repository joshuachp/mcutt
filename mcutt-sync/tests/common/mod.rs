//! Shared harness for the MQTT v3.1.1 normative statement tests.
//!
//! The tests are black-box: they only use the public API of `mcutt-sync` and talk to it through a mock
//! broker, see the `mcutt-test` crate.

#![allow(dead_code, unused_macros)]

use std::num::NonZero;

use mcutt_sync::mcutt_core::bytes::Error;
use mcutt_sync::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_sync::mcutt_packets::v3::publish::PublishAck;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_store::{MemoryStore, Store};
use mcutt_sync::{
    BrokerUrl, ClientBuilder, NeedsStore, Options, Receiver, Sender, TlsChosen, WriterHalf,
};

pub use mcutt_test::*;

/// Declares ignored tests for statements that only apply to an MQTT Server.
///
/// The `fn` keyword is kept in the invocation so the coverage test can find the name.
macro_rules! server_side {
    ($($(#[$meta:meta])* fn $name:ident;)*) => {
        $(
            $(#[$meta])*
            #[test]
            #[ignore = "server-side requirement"]
            fn $name() {}
        )*
    };
}

/// Declares ignored tests for client statements the public API cannot express yet.
macro_rules! unsupported {
    ($reason:literal, $($(#[$meta:meta])* fn $name:ident;)*) => {
        $(
            $(#[$meta])*
            #[test]
            #[ignore = $reason]
            fn $name() {}
        )*
    };
}

/// Client type used in the tests.
pub type Client = mcutt_sync::Client;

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
pub fn connected(builder: Builder) -> (MockBroker, Client, MockPeer, RawPacket) {
    connected_with(builder.store(MemoryStore::new()), false)
}

fn connected_with<T: Store + Send>(
    builder: ClientBuilder<T, TlsChosen>,
    session_present: bool,
) -> (MockBroker, mcutt_sync::Client<T>, MockPeer, RawPacket) {
    let broker = MockBroker::new();
    let accept = broker.accept_later(connack(session_present, 0));

    let mut client = builder.build().expect("valid settings");
    client.connect(&url(&broker)).expect("client connect");

    let (peer, connect) = accept.join().expect("broker thread");

    (broker, client, peer, connect)
}

/// Connects a new client, the broker sends the bytes instead of the CONNACK.
///
/// It returns the result of the connection.
pub fn connect_answered(builder: Builder, answer: Vec<u8>) -> (Result<ConnAck, Error>, MockPeer) {
    let broker = MockBroker::new();
    let accept = broker.accept_later(answer);

    let mut client = builder
        .store(MemoryStore::new())
        .build()
        .expect("valid settings");
    let res = client.connect(&url(&broker));

    (res, accept.join().expect("broker thread").0)
}

/// Connects a default client with a valid client id and a clean session.
pub fn default_client() -> (MockBroker, Client, MockPeer) {
    let (broker, client, peer, _connect) = connected(builder().clean_session());

    (broker, client, peer)
}

/// Client id used by [`resume`] and [`default_client`].
pub const CLIENT_ID: &str = "mcutt-test";

/// Connects a new client with the store of a previous one, without a clean session.
pub fn resume<T: Store + Send>(
    store: T,
    session_present: bool,
) -> (MockBroker, mcutt_sync::Client<T>, MockPeer) {
    connect_with_store(store, builder(), session_present)
}

/// Connects a new client with the store of a previous one.
pub fn connect_with_store<T: Store + Send>(
    store: T,
    builder: Builder,
    session_present: bool,
) -> (MockBroker, mcutt_sync::Client<T>, MockPeer) {
    let (broker, client, peer, _connect) = connected_with(builder.store(store), session_present);

    (broker, client, peer)
}

/// Connects a client with the limits, a new store and a clean session.
pub fn client_with(options: Options) -> (MockBroker, Client, MockPeer) {
    let builder = builder().clean_session().options(options);
    let (broker, client, peer, _connect) = connected(builder);

    (broker, client, peer)
}

/// The broker sends the bytes: the client MUST reject them and close the Network Connection.
pub fn assert_rejected_and_closed(bytes: Vec<u8>) {
    let (_broker, mut client, mut peer) = default_client();

    peer.send(&bytes);

    assert!(
        client.recv().is_err(),
        "the client must reject the packet: {bytes:02x?}"
    );
    peer.assert_closed();
}

/// Reserves a packet identifier and publishes to `a/b` with it.
pub fn send_publish<S: Sender>(
    sender: &S,
    payload: &[u8],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> NonZero<u16> {
    let pkid = sender.reserve_pkid().expect("free pkid");

    sender
        .publish(PublishBuilder::new("a/b", payload).qos(qos(pkid)))
        .expect("send PUBLISH");

    pkid
}

/// Publishes to `a/b` from another thread, checking that it waits.
pub fn publish_later<const N: usize>(
    writer: &WriterHalf,
    payloads: [&'static [u8]; N],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> std::thread::JoinHandle<[NonZero<u16>; N]> {
    let writer = writer.clone();
    let publish =
        std::thread::spawn(move || payloads.map(|payload| send_publish(&writer, payload, qos)));

    std::thread::sleep(SHORT);
    assert!(!publish.is_finished(), "the publish must be waiting");

    publish
}

/// Receives a PINGRESP, so the identifier of the acknowledgement received before it is released.
pub fn recv_ping(client: &mut impl mcutt_sync::Receiver, peer: &mut MockPeer) {
    use mcutt_sync::mcutt_packets::v3::packet::Packet;

    peer.send(&pingresp());

    let pkt = client.recv().expect("recv PINGRESP");
    assert!(
        matches!(pkt, Packet::PingResp(_)),
        "expected PINGRESP, got {pkt}"
    );
}

/// Receives a PUBLISH, returning its topic and payload.
pub fn recv_publish(client: &mut Client) -> (String, Vec<u8>, Option<PublishAck>) {
    use mcutt_sync::Receiver;
    use mcutt_sync::mcutt_packets::v3::packet::Packet;

    let pkt = client.recv().expect("recv PUBLISH");

    let Packet::Publish(p) = pkt else {
        panic!("expected PUBLISH, got {pkt}");
    };

    (p.topic().to_string(), p.payload().to_vec(), p.ack())
}

/// Acknowledges a received PUBLISH as the application, if it has QoS 1 or 2.
pub fn ack_publish(client: &Client, ack: Option<PublishAck>) {
    if let Some(ack) = ack {
        client.ack(ack).expect("ack PUBLISH");
    }
}

/// Receives a PUBLISH and acknowledges it as the application, returning the topic and payload.
pub fn recv_and_ack(client: &mut Client) -> (String, Vec<u8>) {
    let (topic, payload, ack) = recv_publish(client);

    ack_publish(client, ack);

    (topic, payload)
}

/// Calls `recv` until the sentinel PUBLISH is received, returning what was surfaced before it.
pub fn recv_until_sentinel(client: &mut Client) -> Vec<Received> {
    use mcutt_sync::Receiver;
    use mcutt_sync::mcutt_packets::v3::packet::Packet;

    let mut out = Vec::new();

    loop {
        let pkt = client.recv().expect("recv before the sentinel");

        match pkt {
            Packet::Publish(p) if p.topic() == SENTINEL => return out,
            Packet::Publish(p) => {
                out.push(Received::Publish {
                    topic: p.topic().to_string(),
                    payload: p.payload().to_vec(),
                });

                let ack = p.ack();
                ack_publish(client, ack);
            }
            other => out.push(Received::Other(other.to_string())),
        }
    }
}

/// Receives a PUBREC and handles it, so the PUBREL is sent.
pub fn recv_pubrec(client: &mut impl mcutt_sync::Receiver, peer: &mut MockPeer, pkid: u16) {
    use mcutt_sync::mcutt_packets::v3::packet::Packet;

    peer.send(&pubrec(pkid));

    let pkt = client.recv().expect("recv PUBREC");
    assert!(
        matches!(pkt, Packet::PubRec(_)),
        "expected PUBREC, got {pkt}"
    );

    recv_ping(client, peer);
}

/// Checks the next packet, that must be a PUBLISH.
#[track_caller]
pub fn assert_publish(peer: &mut MockPeer, pkid: NonZero<u16>, dup: bool, payload: &[u8]) {
    let publish = peer.expect_packet("PUBLISH").publish();

    assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), dup));
    assert_eq!(publish.payload, payload);
}
