//! Shared harness for the MQTT v3.1.1 normative statement tests.
//!
//! The tests are black-box: they only use the public API of `mcutt-sync` and talk to it through a mock
//! broker, see the `mcutt-test` crate.

#![allow(dead_code, unused_macros)]

use std::num::NonZero;

use mcutt_sync::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_sync::mcutt_packets::v3::publish::PublishAck;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_store::MemoryStore;
use mcutt_sync::{Connection, Options, Receiver};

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

/// Client connection type used in the tests.
pub type Client = Connection<mio::net::TcpStream>;

/// Opens a client connection to the broker.
pub trait BrokerClient {
    /// Creates a client connected at the TCP level, without sending the CONNECT.
    fn client(&self) -> (Client, MockPeer);
}

impl BrokerClient for MockBroker {
    fn client(&self) -> (Client, MockPeer) {
        let client = Connection::create(self.addr(), CONN_TIMEOUT).expect("client connection");
        let peer = self.accept();

        (client, peer)
    }
}

/// Connects a new client to a new broker and returns the CONNECT that was sent.
///
/// The broker answers with a successful CONNACK.
pub fn connected(builder: ConnectBuilder<'_>) -> (MockBroker, Client, MockPeer, RawPacket) {
    let broker = MockBroker::new();
    let (mut client, mut peer) = broker.client();

    // Write the CONNACK before the CONNECT is sent, the bytes will wait in the socket buffer.
    peer.send(&connack(false, 0));

    client.connect(builder).expect("client connect");

    let connect = peer.expect_packet("CONNECT");
    assert_eq!(connect.packet_type(), 1, "first packet must be CONNECT");

    (broker, client, peer, connect)
}

/// Connects a default client with a valid client id and a clean session.
pub fn default_client() -> (MockBroker, Client, MockPeer) {
    let builder = ConnectBuilder::create(CLIENT_ID)
        .expect("valid client id")
        .clean_session();

    let (broker, client, peer, _connect) = connected(builder);

    (broker, client, peer)
}

/// Client id used by [`resume`] and [`default_client`].
pub const CLIENT_ID: &str = "mcutt-test";

/// Connects a new client with the store of a previous one, without a clean session.
pub fn resume(store: MemoryStore, session_present: bool) -> (MockBroker, Client, MockPeer) {
    let connect = ConnectBuilder::create(CLIENT_ID).expect("valid client id");

    connect_with_store(store, connect, session_present)
}

/// Connects a new client with the store of a previous one.
pub fn connect_with_store(
    store: MemoryStore,
    connect: ConnectBuilder<'_>,
    session_present: bool,
) -> (MockBroker, Client, MockPeer) {
    connect_with_options(store, connect, session_present, Options::new())
}

/// Connects a new client with the store of a previous one and the limits.
pub fn connect_with_options(
    store: MemoryStore,
    connect: ConnectBuilder<'_>,
    session_present: bool,
    options: Options,
) -> (MockBroker, Client, MockPeer) {
    let broker = MockBroker::new();
    let mut client = Connection::create_with_options(broker.addr(), CONN_TIMEOUT, store, options)
        .expect("client connection");
    let mut peer = broker.accept();

    peer.send(&connack(session_present, 0));
    client.connect(connect).expect("client connect");
    peer.expect_packet("CONNECT");

    (broker, client, peer)
}

/// Connects a client with the limits, a new store and a clean session.
pub fn client_with(options: Options) -> (MockBroker, Client, MockPeer) {
    let connect = ConnectBuilder::create(CLIENT_ID)
        .expect("valid client id")
        .clean_session();

    connect_with_options(MemoryStore::new(), connect, false, options)
}

/// The broker sends the bytes: the client MUST reject them and close the Network Connection.
pub fn assert_rejected_and_closed(bytes: Vec<u8>) {
    timed(move || {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&bytes);

        assert!(
            client.recv().is_err(),
            "the client must reject the packet: {bytes:02x?}"
        );
        peer.assert_closed();
    });
}

/// Reserves a packet identifier and publishes to `a/b` with it.
pub fn send_publish(
    client: &Client,
    payload: &[u8],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> NonZero<u16> {
    use mcutt_sync::Sender;

    let pkid = client.reserve_pkid().expect("free pkid");

    client
        .publish(PublishBuilder::new("a/b", payload).qos(qos(pkid)))
        .expect("send PUBLISH");

    pkid
}

/// Receives a PINGRESP, so the identifier of the acknowledgement received before it is released.
pub fn recv_ping(client: &mut Client, peer: &mut MockPeer) {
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
    use mcutt_sync::Sender;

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
