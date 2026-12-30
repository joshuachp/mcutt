//! Shared harness for the tests of the embedded client.
//!
//! The tests are black-box: they only use the public API of `mcutt-embedded` and talk to it through a
//! mock broker, see the `mcutt-test` crate. The sockets are the ones of tokio.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::num::NonZero;

use embassy_time::Duration;
use mcutt_embedded::embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use mcutt_embedded::embedded_io_async::{ErrorType, Read, Write};
use mcutt_embedded::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::PublishAck;
use mcutt_embedded::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_embedded::{
    ClientBuilder, ConnectError, Connector, HeaplessStore, Receiver, Sender, Split,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::net::tcp::{ReadHalf, WriteHalf};

pub use mcutt_test::*;

/// Discards the logs of `defmt`, that needs a global logger to link.
#[cfg(feature = "defmt")]
mod logger {
    #[defmt::global_logger]
    struct Logger;

    // SAFETY: nothing is written, so there is no state to protect
    unsafe impl defmt::Logger for Logger {
        fn acquire() {}

        unsafe fn flush() {}

        unsafe fn release() {}

        unsafe fn write(_bytes: &[u8]) {}
    }

    defmt::timestamp!("");

    /// Called by the crates that panic with `defmt`, it fails the test.
    #[defmt::panic_handler]
    fn panic() -> ! {
        panic!("a dependency panicked, the message was logged with defmt")
    }
}

/// Stack of the threads, the buffers of the clients are stored in it.
const STACK: usize = 256 * 1024 * 1024;

/// Opens the connections using tokio.
#[derive(Debug, Clone, Copy)]
pub struct TokioConnector(pub SocketAddr);

pub struct TokioConn(tokio::net::TcpStream);
pub struct TokioReader<'a>(ReadHalf<'a>);
pub struct TokioWriter<'a>(WriteHalf<'a>);

impl Connector for TokioConnector {
    type Error = std::io::Error;
    type Conn<'a> = TokioConn;

    async fn connect(&mut self) -> Result<TokioConn, std::io::Error> {
        let socket = TcpSocket::new_v4()?;
        // So it's full after a small packet
        socket.set_send_buffer_size(4096)?;

        socket.connect(self.0).await.map(TokioConn)
    }
}

impl ErrorType for TokioConn {
    type Error = std::io::Error;
}

impl ErrorType for TokioReader<'_> {
    type Error = std::io::Error;
}

impl ErrorType for TokioWriter<'_> {
    type Error = std::io::Error;
}

impl Read for TokioReader<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf).await
    }
}

impl Write for TokioWriter<'_> {
    async fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf).await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Split for TokioConn {
    type Reader<'a> = TokioReader<'a>;
    type Writer<'a> = TokioWriter<'a>;

    fn split(&mut self) -> (TokioReader<'_>, TokioWriter<'_>) {
        let (reader, writer) = self.0.split();

        (TokioReader(reader), TokioWriter(writer))
    }
}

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
        let res = std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_stack_size(STACK)
                    .enable_all()
                    .build()
                    .expect("tokio runtime")
                    .block_on(f())
            })
            .expect("test thread")
            .join();

        res.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Slots of the [`TestStore`].
pub const SLOTS: usize = 64;
/// Longest payload in the [`TestStore`].
pub const PAYLOAD: usize = 4096;
/// Identifiers of the PUBLISH with QoS 2 in the [`TestStore`].
pub const RECEIVED: usize = 32;

/// Size of the biggest packet received.
pub const RX: usize = 8 * 1024;
/// Size of the biggest packet sent, more than the buffers of the sockets.
pub const TX: usize = 8 * 1024 * 1024;

pub type TestStore = HeaplessStore<SLOTS, 64, PAYLOAD, RECEIVED>;
pub type TestMutex = CriticalSectionRawMutex;

/// Types used in the tests, the store can be another one.
pub type Client<T = TestStore> = mcutt_embedded::Client<'static, TestMutex, T, RX, TX>;
pub type Connection<'a, T = TestStore> =
    mcutt_embedded::Connection<'a, TokioConn, TestMutex, T, RX, TX>;

/// Client with a connection, for the tests shared with the other async clients.
pub type Connected = Connection<'static>;

/// Checks that the connection is closed when it's dropped, the socket is never closed before.
pub fn assert_closed(client: Connected, peer: &mut MockPeer) {
    drop(client);
    peer.assert_closed();
}

pub type ReaderHalf<'d, 'a> = mcutt_embedded::ReaderHalf<
    'd,
    'a,
    TokioReader<'a>,
    TokioWriter<'a>,
    TestMutex,
    TestStore,
    RX,
    TX,
>;
pub type WriterHalf<'d, 'a> =
    mcutt_embedded::WriterHalf<'d, 'a, TokioWriter<'a>, TestMutex, TestStore, TX>;

/// Splits a connection for different tasks, it's never closed.
pub fn split(
    connection: Connection<'static>,
) -> (ReaderHalf<'static, 'static>, WriterHalf<'static, 'static>) {
    Box::leak(Box::new(Box::leak(Box::new(connection)).duplex())).split()
}

/// Builder without a store, most of the tests use a new one.
pub type Builder = ClientBuilder<'static>;

/// Client id used by [`builder`].
pub const CLIENT_ID: &str = "mcutt-test";

/// Returns a builder with the default client id.
pub fn builder() -> Builder {
    builder_for(CLIENT_ID)
}

/// Returns a builder with another client id.
pub fn builder_for(client_id: &'static str) -> Builder {
    mcutt_embedded::Client::builder(client_id)
        .timeout(Duration::try_from(CONN_TIMEOUT).expect("valid timeout"))
}

/// Returns the connector for the broker.
pub fn connector(broker: &MockBroker) -> TokioConnector {
    TokioConnector(broker.addr())
}

/// Builds a client on the heap.
pub fn build(builder: ClientBuilder<'static, TestStore>) -> Box<Client> {
    Box::new(builder.build().expect("valid settings"))
}

/// Connects the client, the broker answers with a successful CONNACK.
pub async fn connect<'a>(
    client: &'a mut Client,
    connector: &'a mut TokioConnector,
    broker: &MockBroker,
    session_present: bool,
) -> (Connection<'a>, MockPeer, RawPacket) {
    let accept = broker.accept_later(connack(session_present, 0));
    let connection = client.connect(connector).await.expect("client connect");
    let (peer, connect) = accept.join().expect("broker thread");

    (connection, peer, connect)
}

/// Connects a new client to a new broker and returns the CONNECT that was sent.
///
/// The client is never dropped, so the connection can be moved.
pub async fn connected(builder: Builder) -> (MockBroker, Connection<'static>, MockPeer, RawPacket) {
    let broker = MockBroker::new();
    let client = Box::leak(build(builder.store(TestStore::new())));
    let connector = Box::leak(Box::new(connector(&broker)));

    let (connection, peer, connect) = connect(client, connector, &broker, false).await;

    (broker, connection, peer, connect)
}

/// Connects a new client, the broker sends the bytes instead of the CONNACK.
///
/// It returns the result of the connection.
pub async fn connect_answered(
    builder: Builder,
    answer: Vec<u8>,
) -> (Result<ConnAck, ConnectError<std::io::Error>>, MockPeer) {
    let broker = MockBroker::new();
    let accept = broker.accept_later(answer);

    let mut client = build(builder.store(TestStore::new()));
    let mut connector = connector(&broker);
    let res = client
        .connect(&mut connector)
        .await
        .map(|connection| *connection.connack());

    (res, accept.join().expect("broker thread").0)
}

/// Connects a default client with a valid client id and a clean session.
pub async fn default_client() -> (MockBroker, Connection<'static>, MockPeer) {
    let (broker, client, peer, _connect) = connected(builder().clean_session()).await;

    (broker, client, peer)
}

/// Connects a client with a limit for the PUBLISH in flight.
pub async fn client_with(max_inflight: u16) -> (MockBroker, Connection<'static>, MockPeer) {
    let max = NonZero::new(max_inflight).expect("valid limit");
    let builder = builder().clean_session().max_inflight(max);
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
        drop(client);
        peer.assert_closed();
    });
}

/// Reserves a packet identifier and publishes to `a/b` with it.
pub async fn send_publish<S: Sender>(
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
pub async fn recv_ping(client: &mut impl Receiver, peer: &mut MockPeer) {
    peer.send(&pingresp());

    let pkt = client.recv().await.expect("recv PINGRESP");
    assert!(
        matches!(pkt, Packet::PingResp(_)),
        "expected PINGRESP, got {pkt}"
    );
}

/// Receives a PUBLISH, returning its topic and payload.
pub async fn recv_publish(client: &mut impl Receiver) -> (String, Vec<u8>, Option<PublishAck>) {
    let pkt = client.recv().await.expect("recv PUBLISH");

    let Packet::Publish(p) = pkt else {
        panic!("expected PUBLISH, got {pkt}");
    };

    (p.topic().to_string(), p.payload().to_vec(), p.ack())
}

/// Acknowledges a received PUBLISH as the application, if it has QoS 1 or 2.
pub async fn ack_publish(client: &impl Sender, ack: Option<PublishAck>) {
    if let Some(ack) = ack {
        client.ack(ack).await.expect("ack PUBLISH");
    }
}

/// Receives a PUBLISH and acknowledges it as the application, returning the topic and payload.
pub async fn recv_and_ack(client: &mut (impl Receiver + Sender)) -> (String, Vec<u8>) {
    let (topic, payload, ack) = recv_publish(client).await;

    ack_publish(client, ack).await;

    (topic, payload)
}

/// Calls `recv` until the sentinel PUBLISH is received, returning what was surfaced before it.
pub async fn recv_until_sentinel(client: &mut (impl Receiver + Sender)) -> Vec<Received> {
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
