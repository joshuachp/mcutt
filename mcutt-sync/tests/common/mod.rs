//! Shared harness for the MQTT v3.1.1 normative statement tests.
//!
//! The tests are black-box: they only use the public API of `mcutt-sync` and talk to it through a mock
//! broker over a loopback TCP socket. Every packet the client sends is decoded here, independently
//! from the crate internals.

#![allow(dead_code, unused_macros)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::num::NonZero;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mcutt_sync::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_sync::mcutt_packets::v3::publish::PublishAck;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishQos;
use mcutt_sync::{Connection, Receiver};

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

/// Default timeout to wait for a packet from the client.
pub const WAIT: Duration = Duration::from_millis(1000);
/// Short timeout used to check that nothing was sent.
///
/// The client is synchronous: anything it sends is already written to the loopback socket when
/// the call returns, so a short wait is enough.
pub const SHORT: Duration = Duration::from_millis(50);
/// Timeout for a whole networked test.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout passed to [`Connection::create`].
pub const CONN_TIMEOUT: Duration = Duration::from_secs(5);

/// Returns a non zero packet identifier.
pub fn pkid(id: u16) -> NonZero<u16> {
    NonZero::new(id).expect("pkid must be non zero")
}

/// Runs the test body in a separate thread, failing if it doesn't complete in [`TEST_TIMEOUT`].
///
/// A hang in the library (e.g. a `recv` that never returns) becomes a test failure.
pub fn timed<T, F>(f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    struct Done(mpsc::Sender<()>);

    impl Drop for Done {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    let (tx, rx) = mpsc::channel();

    let handle = std::thread::spawn(move || {
        let _done = Done(tx);

        f()
    });

    if rx.recv_timeout(TEST_TIMEOUT).is_err() {
        panic!("test timed out after {TEST_TIMEOUT:?} (the client probably hung)");
    }

    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Mock MQTT broker listening on the loopback.
pub struct MockBroker {
    listener: TcpListener,
}

impl MockBroker {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock broker");

        Self { listener }
    }

    pub fn addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("mock broker addr")
    }

    pub fn accept(&self) -> MockPeer {
        let (stream, _) = self.listener.accept().expect("accept client");

        stream.set_nodelay(true).expect("nodelay");

        MockPeer { stream }
    }

    /// Creates a client connected at the TCP level, without sending the CONNECT.
    pub fn client(&self) -> (Client, MockPeer) {
        let client = Connection::create(self.addr(), CONN_TIMEOUT).expect("client connection");
        let peer = self.accept();

        (client, peer)
    }
}

/// Server side of a client connection.
pub struct MockPeer {
    stream: TcpStream,
}

impl MockPeer {
    /// Writes raw bytes to the client.
    pub fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write to client");
        self.stream.flush().expect("flush to client");
    }

    fn read_exact_until(&mut self, buf: &mut [u8], deadline: Instant) -> Result<(), ReadError> {
        let mut filled = 0;

        while filled < buf.len() {
            let now = Instant::now();
            if now >= deadline {
                return Err(ReadError::Timeout);
            }

            self.stream
                .set_read_timeout(Some(deadline - now))
                .expect("set read timeout");

            match self.stream.read(&mut buf[filled..]) {
                Ok(0) => return Err(ReadError::Closed),
                Ok(n) => filled += n,
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err(ReadError::Timeout);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::BrokenPipe
                    ) =>
                {
                    return Err(ReadError::Closed);
                }
                Err(err) => panic!("error reading from client: {err}"),
            }
        }

        Ok(())
    }

    fn read_packet_until(&mut self, deadline: Instant) -> Result<RawPacket, ReadError> {
        let mut header = [0u8; 1];
        self.read_exact_until(&mut header, deadline)?;

        let mut len: usize = 0;
        let mut shift = 0;
        loop {
            let mut byte = [0u8; 1];
            self.read_exact_until(&mut byte, deadline)?;

            len |= usize::from(byte[0] & 0x7F) << shift;
            shift += 7;

            if byte[0] & 0x80 == 0 {
                break;
            }

            assert!(shift < 28, "malformed remaining length sent by the client");
        }

        let mut body = vec![0u8; len];
        self.read_exact_until(&mut body, deadline)?;

        Ok(RawPacket {
            header: header[0],
            body,
        })
    }

    /// Reads the next packet, skipping PINGREQ packets.
    pub fn next_packet(&mut self, timeout: Duration) -> Option<RawPacket> {
        let deadline = Instant::now() + timeout;

        loop {
            match self.read_packet_until(deadline) {
                Ok(pkt) if pkt.header == 0xC0 && pkt.body.is_empty() => continue,
                Ok(pkt) => return Some(pkt),
                Err(_) => return None,
            }
        }
    }

    /// Reads the next packet, including PINGREQ packets.
    pub fn next_packet_raw(&mut self, timeout: Duration) -> Option<RawPacket> {
        self.read_packet_until(Instant::now() + timeout).ok()
    }

    /// Reads the next packet, panicking if none arrives.
    pub fn expect_packet(&mut self, what: &str) -> RawPacket {
        self.next_packet(WAIT)
            .unwrap_or_else(|| panic!("expected {what} from the client, nothing was received"))
    }

    /// Asserts the client doesn't send any (non PINGREQ) packet.
    pub fn assert_no_packet(&mut self, timeout: Duration) {
        if let Some(pkt) = self.next_packet(timeout) {
            panic!("expected no packet from the client, got {pkt:?}");
        }
    }

    /// Returns true if the client closed the network connection within the timeout.
    ///
    /// Any packet sent by the client in the meantime is discarded.
    pub fn is_closed(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        loop {
            match self.read_packet_until(deadline) {
                Ok(_) => continue,
                Err(ReadError::Closed) => return true,
                Err(ReadError::Timeout) => return false,
            }
        }
    }

    /// Asserts the client refused to send a packet: the call failed and nothing was written.
    pub fn assert_rejected<T, E>(&mut self, res: Result<T, E>, what: impl std::fmt::Display) {
        assert!(res.is_err(), "{what}");

        self.assert_no_packet(SHORT);
    }

    /// Asserts the client closed the network connection.
    pub fn assert_closed(&mut self) {
        assert!(
            self.is_closed(WAIT),
            "the client MUST close the network connection"
        );
    }

    /// Sends the bytes from another thread after the delay.
    ///
    /// Used to unblock a client waiting in `recv` that correctly didn't surface a packet.
    pub fn send_delayed(&self, bytes: Vec<u8>, delay: Duration) {
        let mut stream = self.stream.try_clone().expect("clone peer stream");

        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let _ = stream.write_all(&bytes);
        });
    }

    /// Keeps sending the bytes from another thread, until the connection is closed.
    pub fn send_repeatedly(&self, bytes: Vec<u8>, interval: Duration) {
        let mut stream = self.stream.try_clone().expect("clone peer stream");

        std::thread::spawn(move || {
            while stream.write_all(&bytes).is_ok() {
                std::thread::sleep(interval);
            }
        });
    }

    /// Closes the server side of the connection.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Debug)]
enum ReadError {
    Timeout,
    Closed,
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
    let builder = ConnectBuilder::create("mcutt-test")
        .expect("valid client id")
        .clean_session();

    let (broker, client, peer, _connect) = connected(builder);

    (broker, client, peer)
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

/// QoS 1 for a first delivery.
pub const QOS1: PublishQos = PublishQos::AtLeastOnce { dup: false };

/// QoS 2 for a first delivery.
pub const QOS2: PublishQos = PublishQos::ExactlyOnce { dup: false };

/// Packet received from the client.
#[derive(Clone, PartialEq, Eq)]
pub struct RawPacket {
    pub header: u8,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for RawPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RawPacket {{ type: {}, flags: {:04b}, body: {:02x?} }}",
            self.packet_type(),
            self.flags(),
            self.body
        )
    }
}

impl RawPacket {
    pub fn packet_type(&self) -> u8 {
        self.header >> 4
    }

    pub fn flags(&self) -> u8 {
        self.header & 0x0F
    }

    pub fn cursor(&self) -> Cursor<'_> {
        Cursor { buf: &self.body }
    }

    /// Returns the packet identifier of an ack, (un)subscribe or QoS > 0 PUBLISH packet.
    pub fn pkid(&self) -> u16 {
        if self.packet_type() == 3 {
            return self
                .publish()
                .pkid
                .unwrap_or_else(|| panic!("QoS 0 PUBLISH has no pkid: {self:?}"));
        }

        self.cursor().u16()
    }

    /// Decodes a PUBLISH packet.
    pub fn publish(&self) -> PublishInfo {
        assert_eq!(self.packet_type(), 3, "expected PUBLISH, got {self:?}");

        let qos = (self.flags() >> 1) & 0b11;
        let mut c = self.cursor();
        let topic = c.bytes_u16();
        let pkid = (qos > 0).then(|| c.u16());

        PublishInfo {
            dup: self.flags() & 0b1000 != 0,
            qos,
            retain: self.flags() & 0b1 != 0,
            topic,
            pkid,
            payload: c.rest().to_vec(),
        }
    }

    /// Decodes a CONNECT packet.
    pub fn connect(&self) -> ConnectInfo {
        assert_eq!(self.packet_type(), 1, "expected CONNECT, got {self:?}");

        let mut c = self.cursor();
        let protocol_name = c.bytes_u16();
        let protocol_level = c.u8();
        let flags = c.u8();
        let keep_alive = c.u16();
        let client_id = c.bytes_u16();

        let (will_topic, will_message) = if flags & 0b0000_0100 != 0 {
            (Some(c.bytes_u16()), Some(c.bytes_u16()))
        } else {
            (None, None)
        };
        let username = (flags & 0b1000_0000 != 0).then(|| c.bytes_u16());
        let password = (flags & 0b0100_0000 != 0).then(|| c.bytes_u16());

        ConnectInfo {
            protocol_name,
            protocol_level,
            flags,
            keep_alive,
            client_id,
            will_topic,
            will_message,
            username,
            password,
            trailing: c.rest().to_vec(),
        }
    }
}

/// Decoded PUBLISH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishInfo {
    pub dup: bool,
    pub qos: u8,
    pub retain: bool,
    pub topic: Vec<u8>,
    pub pkid: Option<u16>,
    pub payload: Vec<u8>,
}

/// Decoded CONNECT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectInfo {
    pub protocol_name: Vec<u8>,
    pub protocol_level: u8,
    pub flags: u8,
    pub keep_alive: u16,
    pub client_id: Vec<u8>,
    pub will_topic: Option<Vec<u8>>,
    pub will_message: Option<Vec<u8>>,
    pub username: Option<Vec<u8>>,
    pub password: Option<Vec<u8>>,
    pub trailing: Vec<u8>,
}

impl ConnectInfo {
    pub const CLEAN_SESSION: u8 = 0b0000_0010;
    pub const WILL_FLAG: u8 = 0b0000_0100;
    pub const WILL_QOS: u8 = 0b0001_1000;
    pub const WILL_RETAIN: u8 = 0b0010_0000;
    pub const PASSWORD: u8 = 0b0100_0000;
    pub const USERNAME: u8 = 0b1000_0000;
    pub const RESERVED: u8 = 0b0000_0001;
}

/// Cursor over the bytes of a packet.
pub struct Cursor<'a> {
    buf: &'a [u8],
}

impl<'a> Cursor<'a> {
    pub fn u8(&mut self) -> u8 {
        let (first, rest) = self.buf.split_first().expect("missing byte");
        self.buf = rest;
        *first
    }

    pub fn u16(&mut self) -> u16 {
        let hi = self.u8();
        let lo = self.u8();
        u16::from_be_bytes([hi, lo])
    }

    pub fn take(&mut self, n: usize) -> &'a [u8] {
        assert!(self.buf.len() >= n, "missing {n} bytes, got {:?}", self.buf);
        let (first, rest) = self.buf.split_at(n);
        self.buf = rest;
        first
    }

    /// Reads a length prefixed binary data or UTF-8 string.
    pub fn bytes_u16(&mut self) -> Vec<u8> {
        let len = self.u16();
        self.take(usize::from(len)).to_vec()
    }

    pub fn str(&mut self) -> String {
        String::from_utf8(self.bytes_u16()).expect("valid UTF-8 string")
    }

    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.buf)
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// Encodes a packet with the given header byte and body.
pub fn packet(header: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![header];

    let mut len = body.len();
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }

    out.extend_from_slice(body);
    out
}

/// Encodes a length prefixed field.
pub fn field(bytes: &[u8]) -> Vec<u8> {
    let len = u16::try_from(bytes.len()).expect("field too long");
    let mut out = len.to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

pub fn connack(session_present: bool, return_code: u8) -> Vec<u8> {
    vec![0x20, 0x02, u8::from(session_present), return_code]
}

/// PUBLISH with the given flags nibble (DUP, QoS, RETAIN).
pub fn publish_raw(flags: u8, topic: &[u8], pkid: Option<u16>, payload: &[u8]) -> Vec<u8> {
    let mut body = field(topic);
    if let Some(pkid) = pkid {
        body.extend_from_slice(&pkid.to_be_bytes());
    }
    body.extend_from_slice(payload);

    packet(0x30 | (flags & 0x0F), &body)
}

pub fn publish_qos0(topic: &str, payload: &[u8]) -> Vec<u8> {
    publish_raw(0, topic.as_bytes(), None, payload)
}

pub fn publish_qos1(topic: &str, pkid: u16, dup: bool, payload: &[u8]) -> Vec<u8> {
    let dup = if dup { 0b1000 } else { 0 };
    publish_raw(dup | 0b0010, topic.as_bytes(), Some(pkid), payload)
}

pub fn publish_qos2(topic: &str, pkid: u16, dup: bool, payload: &[u8]) -> Vec<u8> {
    let dup = if dup { 0b1000 } else { 0 };
    publish_raw(dup | 0b0100, topic.as_bytes(), Some(pkid), payload)
}

/// Packet with only a packet identifier (PUBACK, PUBREC, PUBREL, PUBCOMP, UNSUBACK).
pub fn ack_raw(header: u8, pkid: u16) -> Vec<u8> {
    packet(header, &pkid.to_be_bytes())
}

pub fn puback(pkid: u16) -> Vec<u8> {
    ack_raw(0x40, pkid)
}

pub fn pubrec(pkid: u16) -> Vec<u8> {
    ack_raw(0x50, pkid)
}

pub fn pubrel(pkid: u16) -> Vec<u8> {
    ack_raw(0x62, pkid)
}

pub fn pubcomp(pkid: u16) -> Vec<u8> {
    ack_raw(0x70, pkid)
}

pub fn unsuback(pkid: u16) -> Vec<u8> {
    ack_raw(0xB0, pkid)
}

pub fn suback_raw(header: u8, pkid: u16, codes: &[u8]) -> Vec<u8> {
    let mut body = pkid.to_be_bytes().to_vec();
    body.extend_from_slice(codes);
    packet(header, &body)
}

pub fn suback(pkid: u16, codes: &[u8]) -> Vec<u8> {
    suback_raw(0x90, pkid, codes)
}

pub fn pingresp() -> Vec<u8> {
    vec![0xD0, 0x00]
}

/// Sentinel topic used to unblock the client when checking for an absence of deliveries.
pub const SENTINEL: &str = "mcutt/sentinel";

/// Owned summary of a packet surfaced by [`Receiver::recv`](mcutt_sync::Receiver::recv).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    Publish { topic: String, payload: Vec<u8> },
    Other(String),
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
