//! Connectors for embassy-net and embedded-tls, using two network stacks in memory.
//!
//! The second stack forwards the connections to the mock broker.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::SystemTime;

use mcutt_embedded::embassy_futures::select::{Either, select};
use mcutt_embedded::embassy_futures::yield_now;
use mcutt_embedded::embassy_net::driver::{
    Capabilities, Driver, HardwareAddress, LinkState, RxToken, TxToken,
};
use mcutt_embedded::embassy_net::tcp::{self, TcpSocket};
use mcutt_embedded::embassy_net::udp::{PacketMetadata, UdpSocket};
use mcutt_embedded::embassy_net::{
    Config, Ipv4Address, Ipv4Cidr, Runner, Stack, StackResources, StaticConfigV4,
};
use mcutt_embedded::embassy_sync::blocking_mutex::raw::NoopRawMutex;
use mcutt_embedded::embedded_io_async::Write;
use mcutt_embedded::embedded_tls::pki::CertVerifier;
use mcutt_embedded::embedded_tls::{
    self, Aes128GcmSha256, Certificate, CryptoProvider, CryptoRngCore, MaxFragmentLength,
    TlsConfig, TlsVerifier, UnsecureProvider,
};
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::{
    Connect, ConnectError, Receiver, Sender, Split, TcpConnector, TcpError, TlsBuffers,
    TlsConnector, TlsError,
};
use mcutt_test::tls::ServerTls;
use pretty_assertions::assert_eq;
use rand_core::OsRng;
use rstest::rstest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use self::common::{
    AsyncBroker, AsyncPeer, CLIENT_ID, TEST_TIMEOUT, TestStore, connack, publish_qos1, qos1,
    unacked,
};

const MTU: usize = 576;
const PORT: u16 = 1883;
const HOST: &str = "10.0.0.2";

/// Packets in one direction.
#[derive(Default)]
struct Pipe {
    packets: VecDeque<Vec<u8>>,
    waker: Option<Waker>,
}

/// Network interface connected to the one of the other stack.
struct Cable {
    rx: Arc<Mutex<Pipe>>,
    tx: Arc<Mutex<Pipe>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a Mutex<Pipe>);

impl RxToken for Rx {
    fn consume<R, F>(mut self, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        f(&mut self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut packet = vec![0; len];
        let res = f(&mut packet);

        let mut pipe = self.0.lock().unwrap();
        pipe.packets.push_back(packet);
        if let Some(waker) = pipe.waker.take() {
            waker.wake();
        }

        res
    }
}

impl Driver for Cable {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, cx: &mut Context<'_>) -> Option<(Rx, Tx<'_>)> {
        let mut pipe = self.rx.lock().unwrap();

        match pipe.packets.pop_front() {
            Some(packet) => Some((Rx(packet), Tx(&self.tx))),
            None => {
                pipe.waker = Some(cx.waker().clone());

                None
            }
        }
    }

    fn transmit(&mut self, _cx: &mut Context<'_>) -> Option<Tx<'_>> {
        Some(Tx(&self.tx))
    }

    fn link_state(&mut self, _cx: &mut Context<'_>) -> LinkState {
        LinkState::Up
    }

    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::default();
        capabilities.max_transmission_unit = MTU;

        capabilities
    }

    fn hardware_address(&self) -> HardwareAddress {
        HardwareAddress::Ip
    }
}

fn stack(address: [u8; 4], cable: Cable, seed: u64) -> (Stack<'static>, Runner<'static, Cable>) {
    let config = Config::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(Ipv4Address::from(address), 24),
        gateway: None,
        dns_servers: [Ipv4Address::new(10, 0, 0, 2)].into_iter().collect(),
    });
    let resources = Box::leak(Box::new(StackResources::<8>::new()));

    mcutt_embedded::embassy_net::new(cable, config, resources, seed)
}

/// Address that never answers.
const UNREACHABLE: [u8; 4] = [10, 0, 0, 3];
/// Name with more than one address, the first one is [`UNREACHABLE`].
const NAME: &str = "broker.test";

/// Answers the DNS queries, only [`NAME`] exists.
async fn dns(stack: Stack<'_>) {
    let (mut rx_meta, mut tx_meta) = ([PacketMetadata::EMPTY; 4], [PacketMetadata::EMPTY; 4]);
    let (mut rx, mut tx) = ([0; 1024], [0; 1024]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx, &mut tx_meta, &mut tx);
    socket.bind(53).unwrap();

    let mut buf = [0; 512];
    loop {
        let (len, from) = socket.recv_from(&mut buf).await.unwrap();
        let query = &buf[..len];
        let exists = query[12..].starts_with(b"\x06broker\x04test\0");

        // Response with the same question
        let mut answer = query.to_vec();
        answer[2] = 0x81;
        answer[3] = if exists { 0x80 } else { 0x83 };
        if exists {
            answer[7] = 2;
            for addr in [UNREACHABLE, [10, 0, 0, 2]] {
                // Pointer to the name, type A, class IN, TTL and length
                answer.extend([0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                answer.extend(addr);
            }
        }
        socket.send_to(&answer, from).await.unwrap();
    }
}

/// Bytes sent by the client.
type Sent = Arc<Mutex<Vec<u8>>>;

/// Forwards each connection to the broker, some bytes at a time.
async fn forward(stack: Stack<'_>, broker: std::net::SocketAddr, chunk: usize, sent: &Sent) {
    loop {
        let (mut rx, mut tx) = ([0; 2048], [0; 2048]);
        let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);
        socket.set_nagle_enabled(false);
        socket.accept(PORT).await.unwrap();

        let mut stream = TcpStream::connect(broker).await.unwrap();
        stream.set_nodelay(true).unwrap();

        {
            let (mut from_broker, mut to_broker) = stream.split();
            let (mut from_client, mut to_client) = socket.split();

            let download = async {
                let mut buf = vec![0; chunk];
                while let Ok(read @ 1..) = from_broker.read(&mut buf).await {
                    if to_client.write_all(&buf[..read]).await.is_err() {
                        break;
                    }
                    // So the client can receive them alone
                    yield_now().await;
                }
            };
            let upload = async {
                let mut buf = vec![0; chunk];
                while let Ok(read @ 1..) = from_client.read(&mut buf).await {
                    sent.lock().unwrap().extend(&buf[..read]);
                    if to_broker.write_all(&buf[..read]).await.is_err() {
                        break;
                    }
                }
            };
            select(download, upload).await;
        }

        socket.close();
        let _ = socket.flush().await;
    }
}

/// Runs the two stacks and the test.
async fn with_stacks<F, Fut>(broker: AsyncBroker, chunk: usize, test: F)
where
    F: FnOnce(Stack<'static>, AsyncBroker) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    with_recorded_stacks(broker, chunk, |stack, broker, _| test(stack, broker)).await;
}

/// Like [`with_stacks`], but it also records the bytes sent by the client.
async fn with_recorded_stacks<F, Fut>(broker: AsyncBroker, chunk: usize, test: F)
where
    F: FnOnce(Stack<'static>, AsyncBroker, Sent) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (up, down) = <(Arc<Mutex<Pipe>>, Arc<Mutex<Pipe>>)>::default();
    let cable = Cable {
        rx: Arc::clone(&down),
        tx: Arc::clone(&up),
    };
    let (client, mut client_runner) = stack([10, 0, 0, 1], cable, 1);
    let (server, mut server_runner) = stack([10, 0, 0, 2], Cable { rx: up, tx: down }, 2);
    let addr = broker.addr();
    let sent = Sent::default();

    tokio::select! {
        // The server must listen before the client connects
        biased;

        // One listens for the next connection while another one is closing
        _ = async {
            tokio::join!(
                forward(server, addr, chunk, &sent),
                forward(server, addr, chunk, &sent),
                forward(server, addr, chunk, &sent),
            )
        } => {}
        () = dns(server) => {}
        _ = client_runner.run() => {}
        _ = server_runner.run() => {}
        () = test(client, broker, Arc::clone(&sent)) => {}
    }
}

fn tcp(stack: Stack<'static>, host: &'static str) -> TcpConnector<'static> {
    // Smaller than the packets
    TcpConnector::new(
        stack,
        (host, PORT),
        Box::leak(Box::new([0; 700])),
        Box::leak(Box::new([0; 700])),
    )
}

/// Provider that verifies the certificates.
struct Provider {
    verifier: CertVerifier<'static, Aes128GcmSha256, SystemTime, 4096>,
}

impl Provider {
    fn new(tls: &ServerTls) -> Self {
        let authority = Box::leak(tls.authority().to_vec().into_boxed_slice());

        Self {
            verifier: CertVerifier::new(Certificate::X509(&*authority)),
        }
    }
}

impl CryptoProvider for Provider {
    type CipherSuite = Aes128GcmSha256;
    type Signature = &'static [u8];

    fn rng(&mut self) -> impl CryptoRngCore {
        OsRng
    }

    fn verifier(
        &mut self,
    ) -> Result<&mut impl TlsVerifier<Aes128GcmSha256>, embedded_tls::TlsError> {
        Ok(&mut self.verifier)
    }
}

fn tls<P: CryptoProvider>(
    stack: Stack<'static>,
    name: &'static str,
    provider: P,
) -> TlsConnector<'static, P, 16640, 1024> {
    TlsConnector::new(
        tcp(stack, HOST),
        name,
        TlsConfig::new(),
        provider,
        Box::leak(Box::new(TlsBuffers::new())),
    )
}

type Client = mcutt_embedded::Client<'static, NoopRawMutex, TestStore, 8192, 8192>;

fn client() -> Box<Client> {
    common::with_big_stack(|| {
        let builder = mcutt_embedded::Client::builder(CLIENT_ID).store(TestStore::new());

        Box::new(builder.build().unwrap())
    })
}

/// Polls the future only once.
///
/// Dropping it must have no effect, whatever it's waiting for.
async fn once<F: Future>(future: F) -> Option<F::Output> {
    // The second one lets the other futures run
    match select(future, yield_now()).await {
        Either::First(out) => Some(out),
        Either::Second(()) => None,
    }
}

const MESSAGES: u16 = 30;

fn payload(id: u16) -> Vec<u8> {
    // Also bigger than a TLS record sent
    vec![u8::try_from(id).unwrap(); 100 * usize::from(id)]
}

/// Sends the messages and answers the ones of the client.
fn serve(mut peer: AsyncPeer) -> tokio::task::JoinHandle<AsyncPeer> {
    tokio::spawn(async move {
        for id in 1..=MESSAGES {
            peer.send(&publish_qos1("a/b", id, false, &payload(id)))
                .await;
        }

        let (mut acks, mut publishes) = (0, 0);
        while acks < MESSAGES || publishes < MESSAGES {
            let packet = peer.expect_packet("PUBLISH or PUBACK").await;
            if packet.packet_type() == 4 {
                acks += 1;
                assert_eq!(packet.pkid(), acks);
            } else {
                publishes += 1;
                assert_eq!(packet.publish().payload, payload(publishes));
                peer.send(&common::puback(packet.pkid())).await;
            }
        }

        peer
    })
}

/// Exchanges the messages in both directions, dropping all the futures each time they wait.
async fn exchange<C: Split>(connector: &mut C, broker: AsyncBroker) {
    let mut client = client();
    let mut duplex = client.duplex(connector).unwrap();
    let (mut reader, writer) = duplex.split();

    // Also on the next connections, with the same halves
    for connection in 0..4 {
        let accept = broker.accept_later(connack(false, 0));
        assert!(reader.connect().await.is_ok());
        let server = serve(accept.await.unwrap().0);

        let (mut received, mut acked, mut sent) = (0, 0, 0);
        let mut ack = None;
        let mut publishing = None;

        while received < MESSAGES || acked < MESSAGES || ack.is_some() {
            if let Some(pending) = ack {
                // It could be sent, but then the next one is an error
                if once(writer.ack(pending)).await.is_some() {
                    ack = None;
                }
            } else if let Some(packet) = once(reader.recv()).await {
                match packet.unwrap() {
                    Packet::Publish(publish) => {
                        received += 1;
                        assert_eq!(publish.payload(), payload(received));
                        ack = publish.ack();
                    }
                    Packet::PubAck(_) => acked += 1,
                    packet => panic!("unexpected {packet}"),
                }
            }

            if publishing.is_none() && sent < MESSAGES {
                sent += 1;
                publishing = Some((writer.reserve_pkid().unwrap(), payload(sent)));
            }
            if let Some((pkid, payload)) = &publishing {
                let publish = PublishBuilder::new("a/b", payload).qos(qos1(*pkid));
                // The same for the PUBLISH
                if once(writer.publish(publish)).await.is_some() {
                    publishing = None;
                }
            }
        }

        // The last PUBACK could still be in the buffer
        while !server.is_finished() {
            assert!(once(reader.recv()).await.is_none());
        }
        let mut peer = server.await.unwrap();

        if connection % 2 == 0 {
            // Closed by the Server
            drop(peer);
        } else {
            // Closed by the client, for a protocol violation
            peer.send(&connack(false, 0)).await;
        }
        assert!(reader.recv().await.is_err());
    }

    drop(reader);
    drop(duplex);
    let sent = common::with_big_stack(|| unacked(&client.into_store()));
    assert_eq!(sent, []);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn tcp_loses_nothing(#[values(7, 2048)] chunk: usize) {
    with_stacks(AsyncBroker::new(), chunk, |stack, broker| async move {
        exchange(&mut tcp(stack, HOST), broker).await;
    })
    .await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn tls_loses_nothing(#[values(7, 2048)] chunk: usize) {
    let server = ServerTls::new();

    with_stacks(AsyncBroker::tls(&server), chunk, move |stack, broker| {
        let provider = Provider::new(&server);

        async move { exchange(&mut tls(stack, "localhost", provider), broker).await }
    })
    .await;
}

/// The DISCONNECT is sent even if the connection is dropped immediately after it.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_is_sent() {
    let server = ServerTls::new();

    with_stacks(AsyncBroker::tls(&server), 2048, move |stack, broker| {
        let provider = Provider::new(&server);

        async move {
            let mut client = client();
            let mut connector = tls(stack, "localhost", provider);
            let accept = broker.accept_later(connack(false, 0));
            let mut duplex = client.duplex(&mut connector).unwrap();
            duplex.connect().await.unwrap();
            let mut peer = accept.await.unwrap().0;

            duplex.disconnect().await.unwrap();
            drop(duplex);
            connector.flush().await.unwrap();
            drop(connector);

            let packet = tokio::spawn(async move {
                let packet = peer.expect_packet("DISCONNECT").await;
                peer.assert_closed().await;

                packet
            });
            assert_eq!(packet.await.unwrap().header, 0xE0);
        }
    })
    .await;
}

/// The connector can be used again after its future was dropped at any point.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn dropped_connect_can_be_retried() {
    with_stacks(AsyncBroker::new(), 2048, |stack, broker| async move {
        let mut connector = tcp(stack, HOST);

        for polls in 0..20 {
            let (mut reader, _writer) = connector.split();
            let mut connect = Box::pin(reader.connect());
            for _ in 0..polls {
                if once(&mut connect).await.is_some() {
                    break;
                }
            }
        }

        let mut client = client();
        // The dropped connections could still be waiting to be accepted
        let answer = tokio::spawn(async move {
            loop {
                let mut peer = broker.accept().await;
                if peer.next_packet(common::WAIT).await.is_some() {
                    peer.send(&connack(false, 0)).await;

                    return peer;
                }
            }
        });
        let mut duplex = client.duplex(&mut connector).unwrap();
        loop {
            match duplex.connect().await.map(drop) {
                Ok(()) => break,
                // Nothing is listening while all the tasks still forward the dropped connections
                Err(ConnectError::Connector(TcpError::Connect(
                    tcp::ConnectError::ConnectionReset,
                ))) => yield_now().await,
                Err(err) => panic!("{err}"),
            }
        }
        answer.await.unwrap();
    })
    .await;
}

/// The connection of the TLS connector is dropped at any point, also in the middle of the handshake.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn dropped_tls_connect_can_be_retried() {
    let server = ServerTls::new();

    with_stacks(AsyncBroker::tls(&server), 2048, move |stack, broker| {
        let provider = Provider::new(&server);

        async move {
            // A dropped one fails in its handshake
            tokio::spawn(async move {
                loop {
                    let mut peer = broker.accept().await;
                    tokio::spawn(async move {
                        if peer.next_packet(common::WAIT).await.is_some() {
                            peer.send(&connack(false, 0)).await;
                            tokio::time::sleep(common::WAIT).await;
                        }
                    });
                }
            });

            let mut connector = tls(stack, "localhost", provider);
            let mut client = client();
            let mut duplex = client.duplex(&mut connector).unwrap();

            let mut dropped = 0;
            for polls in 0..60 {
                let mut connect = Box::pin(duplex.connect());
                let mut connected = false;
                for _ in 0..polls {
                    if let Some(res) = once(&mut connect).await {
                        connected = res.is_ok();
                        break;
                    }
                }
                drop(connect);

                if connected {
                    break;
                }
                dropped += 1;
            }
            assert!(dropped > 5, "{dropped}");

            if duplex.connect().await.is_err() {
                // The other tasks still forward the dropped connections, or it was already connected
                while duplex.recv().await.is_ok() {}
                while duplex.connect().await.is_err() {
                    yield_now().await;
                }
            }
            let publish = PublishBuilder::new("a/b", b"payload");
            duplex.publish(publish).await.unwrap();
        }
    })
    .await;
}

/// The Server must have a certificate for the name, signed by the authority.
#[rstest]
#[case::other_name("example.com", false)]
#[case::other_authority("localhost", true)]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn tls_verifies_the_server(#[case] name: &'static str, #[case] other_authority: bool) {
    let server = ServerTls::new();

    with_stacks(AsyncBroker::tls(&server), 2048, move |stack, broker| {
        let trusted = if other_authority {
            ServerTls::new()
        } else {
            server
        };
        let provider = Provider::new(&trusted);

        async move {
            let _accept = broker.accept_task();
            let mut client = client();
            let mut connector = tls(stack, name, provider);

            let err = client
                .duplex(&mut connector)
                .unwrap()
                .connect()
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    ConnectError::Connector(TlsError::Tls(
                        embedded_tls::TlsError::InvalidCertificate
                    ))
                ),
                "{err}"
            );
        }
    })
    .await;
}

/// It's an error, instead of trusting any Server.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn tls_needs_a_verifier() {
    with_stacks(AsyncBroker::new(), 2048, |stack, broker| async move {
        let mut client = client();
        let provider = UnsecureProvider::new::<Aes128GcmSha256>(OsRng);
        let mut connector = tls(stack, "localhost", provider);

        let err = client
            .duplex(&mut connector)
            .unwrap()
            .connect()
            .await
            .unwrap_err();
        assert!(
            matches!(err, ConnectError::Connector(TlsError::NoVerifier)),
            "{err}"
        );
        broker.assert_no_client().await;
    })
    .await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn unknown_host() {
    with_stacks(AsyncBroker::new(), 2048, |stack, _broker| async move {
        let mut client = client();
        let mut connector = tcp(stack, "broker.example.com");

        let err = client
            .duplex(&mut connector)
            .unwrap()
            .connect()
            .await
            .unwrap_err();
        assert!(
            matches!(err, ConnectError::Connector(TcpError::Dns(_))),
            "{err}"
        );
    })
    .await;
}

/// The first address never answers, the next one must be tried before the timeout.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn next_address_is_tried() {
    with_stacks(AsyncBroker::new(), 2048, |stack, broker| async move {
        let mut client = client();
        let mut connector = tcp(stack, NAME);
        let accept = broker.accept_later(connack(false, 0));

        let mut duplex = client.duplex(&mut connector).unwrap();
        let connect = duplex.connect();
        let res = tokio::time::timeout(std::time::Duration::from_secs(8), connect).await;
        assert!(matches!(res, Ok(Ok(_))), "{res:?}");
        accept.await.unwrap();
    })
    .await;
}

/// Returns the length of the encrypted records.
fn records(mut bytes: &[u8]) -> Vec<usize> {
    let mut records = Vec::new();
    while let [kind, _, _, high, low, rest @ ..] = bytes {
        let len = usize::from(u16::from_be_bytes([*high, *low]));
        if *kind == 0x17 {
            records.push(len);
        }
        bytes = rest.get(len..).unwrap_or_default();
    }

    records
}

/// The Server refuses the records that are too big.
#[rstest]
#[case::default(None, 16384)]
#[case::negotiated(Some(MaxFragmentLength::Bits9), 512)]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn tls_records_are_not_too_big(#[case] max: Option<MaxFragmentLength>, #[case] limit: usize) {
    const TX: usize = 32 * 1024;
    let server = ServerTls::new();

    with_recorded_stacks(
        AsyncBroker::tls(&server),
        2048,
        move |stack, broker, sent| {
            let provider = Provider::new(&server);

            async move {
                let mut connector = TlsConnector::new(
                    tcp(stack, HOST),
                    "localhost",
                    TlsConfig::new(),
                    provider,
                    Box::leak(Box::new(TlsBuffers::<16640, TX>::new())),
                );
                if let Some(max) = max {
                    connector = connector.max_fragment_length(max);
                }
                let mut client = common::with_big_stack(|| {
                    let builder =
                        mcutt_embedded::Client::builder(CLIENT_ID).store(TestStore::new());

                    Box::new(builder.build::<NoopRawMutex, 8192, TX>().unwrap())
                });

                let accept = broker.accept_later(connack(false, 0));
                let mut connection = client.duplex(&mut connector).unwrap();
                connection.connect().await.unwrap();
                let mut peer = accept.await.unwrap().0;

                let payload = vec![0x42; limit + 4000];
                let expected = payload.clone();
                let received = tokio::spawn(async move {
                    peer.next_packet(common::WAIT)
                        .await
                        .map(|packet| packet.publish().payload)
                });
                connection
                    .publish(PublishBuilder::new("a/b", &payload))
                    .await
                    .unwrap();
                let received = received.await.unwrap();

                // The type of the content and the tag
                let max = records(&sent.lock().unwrap()).into_iter().max().unwrap();
                assert!(max <= limit + 1 + 16, "{max}");
                assert!(received.is_some_and(|payload| payload == expected));
            }
        },
    )
    .await;
}
