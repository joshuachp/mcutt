//! Shared harness for the tests of the embedded client.
//!
//! The tests are black-box: they only use the public API of `mcutt-embedded` and talk to it through a
//! mock broker, see the `mcutt-test` crate. The sockets are the ones of tokio.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::num::NonZero;
use std::sync::{Arc, Mutex};

use embassy_time::Duration;
use mcutt_embedded::embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use mcutt_embedded::embedded_io_async::{ErrorType, Read, Write};
use mcutt_embedded::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::PublishAck;
use mcutt_embedded::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_embedded::{
    ClientBuilder, Connect, ConnectError, Error, HeaplessStore, Receiver, Sender, Split,
};
use socket2::SockRef;
use tokio::net::{TcpSocket, TcpStream};

pub use mcutt_test::*;

#[cfg(feature = "flash")]
pub mod flash;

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

/// Runs the closure with a stack bigger than the one of the tests.
///
/// It's for the clients and the stores that are not on the heap yet, since they have big buffers.
pub fn with_big_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    const STACK: usize = 128 * 1024 * 1024;

    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, f)
            .expect("thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Socket of tokio, it can be connected again.
pub struct TokioConnector {
    addr: SocketAddr,
    socket: Mutex<Option<Arc<TcpStream>>>,
}

impl TokioConnector {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            socket: Mutex::new(None),
        }
    }

    fn socket(&self) -> std::io::Result<Arc<TcpStream>> {
        let socket = self.socket.lock().unwrap();

        socket
            .clone()
            .ok_or_else(|| std::io::ErrorKind::NotConnected.into())
    }
}

pub struct TokioReader<'a>(&'a TokioConnector);
pub struct TokioWriter<'a>(&'a TokioConnector);

impl Split for TokioConnector {
    type Reader<'a> = TokioReader<'a>;
    type Writer<'a> = TokioWriter<'a>;

    fn split(&mut self) -> (TokioReader<'_>, TokioWriter<'_>) {
        (TokioReader(self), TokioWriter(self))
    }
}

impl ErrorType for TokioReader<'_> {
    type Error = std::io::Error;
}

impl ErrorType for TokioWriter<'_> {
    type Error = std::io::Error;
}

impl Read for TokioReader<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let socket = self.0.socket()?;

        loop {
            socket.readable().await?;

            match socket.try_read(buf) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                res => return res,
            }
        }
    }
}

impl Connect for TokioReader<'_> {
    type ConnectError = std::io::Error;

    async fn connect(&mut self) -> std::io::Result<()> {
        self.close();

        let socket = TcpSocket::new_v4()?;
        // So it's full after a small packet
        socket.set_send_buffer_size(4096)?;
        let socket = socket.connect(self.0.addr).await?;
        *self.0.socket.lock().unwrap() = Some(Arc::new(socket));

        Ok(())
    }

    fn close(&mut self) {
        if let Some(socket) = self.0.socket.lock().unwrap().take() {
            // A future could still be using it, and it could be already closed by the peer
            let _ = SockRef::from(&*socket).shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Write for TokioWriter<'_> {
    async fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let socket = self.0.socket()?;

        loop {
            socket.writable().await?;

            match socket.try_write(buf) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                res => return res,
            }
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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
pub const TX: usize = 1024 * 1024;

pub type TestStore = HeaplessStore<SLOTS, 64, PAYLOAD, RECEIVED>;
pub type TestMutex = CriticalSectionRawMutex;

/// Types used in the tests, the store and the size of the send buffer can be other ones.
pub type Client<T = TestStore, const SIZE: usize = TX> =
    mcutt_embedded::Client<'static, TestMutex, T, RX, SIZE>;
pub type Duplex<'a, T = TestStore, const SIZE: usize = TX> =
    mcutt_embedded::Duplex<'a, TokioReader<'a>, TokioWriter<'a>, TestMutex, T, RX, SIZE>;

/// Client with a connection, for the tests shared with the other async clients.
pub type Connected = Duplex<'static>;

/// Checks that the connection is closed when it's dropped, the socket is never closed before.
pub async fn assert_closed(client: Connected, peer: &mut AsyncPeer) {
    drop(client);
    peer.assert_closed().await;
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

/// Splits a client for different tasks, it's never closed.
pub fn split(
    duplex: Duplex<'static>,
) -> (ReaderHalf<'static, 'static>, WriterHalf<'static, 'static>) {
    Box::leak(Box::new(duplex)).split()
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
pub fn connector(broker: &AsyncBroker) -> TokioConnector {
    TokioConnector::new(broker.addr())
}

/// Builds a client on the heap, with a new store.
pub fn build(builder: Builder) -> Box<Client> {
    build_sized(builder)
}

/// Builds a client with another size of the send buffer, see [`build`].
pub fn build_sized<const SIZE: usize>(builder: Builder) -> Box<Client<TestStore, SIZE>> {
    with_big_stack(|| {
        let builder = builder.store(TestStore::new());

        Box::new(builder.build().expect("valid settings"))
    })
}

/// Connects the client, the broker answers with a successful CONNACK.
pub async fn connect<'a, const SIZE: usize>(
    client: &'a mut Client<TestStore, SIZE>,
    connector: &'a mut TokioConnector,
    broker: &AsyncBroker,
    session_present: bool,
) -> (Duplex<'a, TestStore, SIZE>, AsyncPeer, RawPacket) {
    let mut duplex = client.duplex(connector).expect("valid store");
    let accept = broker.accept_later(connack(session_present, 0));
    let connack = duplex.connect().await.expect("client connect");
    let (peer, connect) = accept.await.expect("broker thread");
    assert_eq!(connack.session_present(), session_present);

    (duplex, peer, connect)
}

/// Connects a new client to a new broker and returns the CONNECT that was sent.
///
/// The client is never dropped, so the connection can be moved.
pub async fn connected(builder: Builder) -> (AsyncBroker, Duplex<'static>, AsyncPeer, RawPacket) {
    let broker = AsyncBroker::new();
    let client = Box::leak(build(builder));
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
) -> (Result<ConnAck, ConnectError<std::io::Error>>, AsyncPeer) {
    let broker = AsyncBroker::new();
    let accept = broker.accept_later(answer);

    let mut client = build(builder);
    let mut connector = connector(&broker);
    let mut duplex = client.duplex(&mut connector).expect("valid store");
    let res = duplex.connect().await;

    (res, accept.await.expect("broker thread").0)
}

/// Connects a default client with a valid client id and a clean session.
pub async fn default_client() -> (AsyncBroker, Duplex<'static>, AsyncPeer) {
    let (broker, client, peer, _connect) = connected(builder().clean_session()).await;

    (broker, client, peer)
}

/// Connects a client with a limit for the PUBLISH in flight.
pub async fn client_with(max_inflight: u16) -> (AsyncBroker, Duplex<'static>, AsyncPeer) {
    let max = NonZero::new(max_inflight).expect("valid limit");
    let builder = builder().clean_session().max_inflight(max);
    let (broker, client, peer, _connect) = connected(builder).await;

    (broker, client, peer)
}

/// The broker sends the bytes: the client MUST reject them and close the Network Connection.
pub async fn assert_rejected_and_closed(bytes: Vec<u8>) {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&bytes).await;

    assert!(
        client.recv().await.is_err(),
        "the client must reject the packet: {bytes:02x?}"
    );
    drop(client);
    peer.assert_closed().await;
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
pub async fn recv_ping(client: &mut impl Receiver<Error = Error>, peer: &mut AsyncPeer) {
    peer.send(&pingresp()).await;

    let pkt = client.recv().await.expect("recv PINGRESP");
    assert!(
        matches!(pkt, Packet::PingResp(_)),
        "expected PINGRESP, got {pkt}"
    );
}

/// Receives a PUBLISH, returning its topic and payload.
pub async fn recv_publish(
    client: &mut impl Receiver<Error = Error>,
) -> (String, Vec<u8>, Option<PublishAck>) {
    let pkt = client.recv().await.expect("recv PUBLISH");

    let Packet::Publish(p) = pkt else {
        panic!("expected PUBLISH, got {pkt}");
    };

    (p.topic().to_string(), p.payload().to_vec(), p.ack())
}

/// Acknowledges a received PUBLISH as the application, if it has QoS 1 or 2.
pub async fn ack_publish(client: &impl Sender<Error = Error>, ack: Option<PublishAck>) {
    if let Some(ack) = ack {
        client.ack(ack).await.expect("ack PUBLISH");
    }
}

/// Receives a PUBLISH and acknowledges it as the application, returning the topic and payload.
pub async fn recv_and_ack(
    client: &mut (impl Receiver<Error = Error> + Sender<Error = Error>),
) -> (String, Vec<u8>) {
    let (topic, payload, ack) = recv_publish(client).await;

    ack_publish(client, ack).await;

    (topic, payload)
}

/// Calls `recv` until the sentinel PUBLISH is received, returning what was surfaced before it.
pub async fn recv_until_sentinel(
    client: &mut (impl Receiver<Error = Error> + Sender<Error = Error>),
) -> Vec<Received> {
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

/// Receives a PUBREC and handles it, so the PUBREL is sent.
pub async fn recv_pubrec(
    client: &mut impl Receiver<Error = Error>,
    peer: &mut AsyncPeer,
    pkid: u16,
) {
    peer.send(&pubrec(pkid)).await;

    let pkt = client.recv().await.expect("recv PUBREC");
    assert!(
        matches!(pkt, Packet::PubRec(_)),
        "expected PUBREC, got {pkt}"
    );

    recv_ping(client, peer).await;
}

/// Checks the next packet, that must be a PUBLISH.
pub async fn assert_publish(peer: &mut AsyncPeer, pkid: NonZero<u16>, dup: bool, payload: &[u8]) {
    let publish = peer.expect_packet("PUBLISH").await.publish();

    assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), dup));
    assert_eq!(publish.payload, payload);
}
