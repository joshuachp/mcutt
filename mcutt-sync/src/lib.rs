//! Sync client implementation using the [`mio`] [`TcpStream`](mio::net::TcpStream).
//!
//! The [`Client`] is created by a [builder](Client::builder), and connects to an `mqtt://` or
//! `mqtts://` [URL](BrokerUrl). The second one uses TLS, it needs the `rustls` feature.
//!
//! No thread is spawned by the client: the packets are read, and the PINGREQ for the keep alive are
//! sent, only by [`Receiver::recv`]. This is also needed to detect that the Server doesn't answer
//! anymore. So the application must always call it, also if it only sends messages.
//!
//! # Example
//!
//! Subscribes to a topic, then prints and acknowledges the messages:
//!
//! ```no_run
//! use mcutt_sync::mcutt_packets::v3::packet::Packet;
//! use mcutt_sync::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
//! use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
//! use mcutt_sync::{BrokerUrl, Client, MemoryStore, Receiver, Sender};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;
//!
//!     let mut client = Client::builder("client-id")
//!         .store(MemoryStore::new())
//!         .without_tls()
//!         .build()?;
//!
//!     let connack = client.connect(&broker)?.error_for_code()?;
//!
//!     // Otherwise the broker still has the subscriptions
//!     if !connack.session_present() {
//!         client.subscribe(&[SubscribeFilter {
//!             topic: "sensors/temperature",
//!             qos: RequestedQos::AtLeastOnce,
//!         }])?;
//!     }
//!
//!     loop {
//!         let ack = match client.recv()? {
//!             Packet::Publish(publish) => {
//!                 println!("{}: {:?}", publish.topic(), publish.payload());
//!
//!                 publish.ack()
//!             }
//!             _ => None,
//!         };
//!
//!         // Acknowledge the message once it's processed
//!         if let Some(ack) = ack {
//!             client.ack(ack)?;
//!         }
//!     }
//! }
//! ```
//!
//! # Sending and receiving
//!
//! The client can be used from a single thread, or [split](Client::split) to send and receive from different
//! ones. The [`WriterHalf`] can be cloned, to send from many threads.
//!
//! A message with QoS 1 or 2 needs a packet identifier, see [`Sender`] for how it's used:
//!
//! ```no_run
//! # use mcutt_sync::mcutt_core::bytes::Error;
//! use mcutt_sync::mcutt_packets::v3::packet::Packet;
//! use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
//! use mcutt_sync::{Client, Receiver, Sender};
//!
//! # fn example(client: Client) -> Result<(), Error> {
//! let (mut reader, writer) = client.split();
//!
//! let receiver = std::thread::spawn(move || -> Result<(), Error> {
//!     loop {
//!         // Also receives the acknowledgements of the messages sent
//!         if let Packet::PubAck(puback) = reader.recv()? {
//!             println!("{puback}");
//!         }
//!     }
//! });
//!
//! let pkid = writer.reserve_pkid()?;
//! let qos = PublishQos::AtLeastOnce { pkid, dup: false };
//! writer.publish(PublishBuilder::new("sensors/temperature", b"21.5").qos(qos))?;
//! # let _ = receiver;
//! # Ok(())
//! # }
//! ```
//!
//! # Reconnection
//!
//! The client never reconnects by itself. When [`Receiver::recv`] fails because the connection is lost,
//! call [`Client::connect`] again, or [`ReaderHalf::connect`] if it's split. The [`Backoff`] calculates how
//! long to wait between the attempts:
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use mcutt_sync::mcutt_core::bytes::Error;
//! use mcutt_sync::mcutt_packets::v3::connect::ack::ConnAck;
//! use mcutt_sync::{Backoff, BrokerUrl, Client};
//!
//! /// Subscribes if there is no session, then receives until the connection is lost.
//! fn receive(client: &mut Client, connack: ConnAck) -> Result<(), Error> {
//!     // Like in the first example
//! #   let _ = (client, connack);
//! #   Ok(())
//! }
//!
//! fn run(mut client: Client, broker: BrokerUrl) {
//!     let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));
//!
//!     loop {
//!         let res = client.connect(&broker).and_then(|connack| connack.error_for_code());
//!
//!         match res {
//!             Ok(connack) => {
//!                 backoff.reset();
//!
//!                 if let Err(err) = receive(&mut client, connack) {
//!                     eprintln!("connection lost: {err}");
//!                 }
//!             }
//!             Err(err) => eprintln!("couldn't connect: {err}"),
//!         }
//!
//!         std::thread::sleep(backoff.next_delay());
//!     }
//! }
//! ```
//!
//! In the meantime the messages with QoS 1 and 2 are kept in the store. They are sent after the
//! reconnection, with the ones not acknowledged before it, unless the client uses a
//! [clean session](ClientBuilder::clean_session). The subscriptions are not stored by the client: subscribe
//! again if the Server doesn't have the session.
//!
//! # Limits
//!
//! The [`Options`] limit the messages in flight and the size of the packets. By default they are:
//!
//! - 64 messages with QoS 1 or 2 sent and not acknowledged, see [`Options::max_inflight`].
//! - 256 KiB for each packet, see [`Options::max_receive_size`] and [`Options::max_send_size`]. A bigger
//!   message received is acknowledged and skipped.
//!
//! # Feature flags
//!
//! - `rustls`: Enables the TLS connections, using [rustls](https://docs.rs/rustls). The application must
//!   choose the crypto provider.
//! - `tracing` _(default)_: Logs with [tracing](https://docs.rs/tracing). It's the only one with the spans.
//! - `log`: Logs with [log](https://docs.rs/log).
//!
//! Only one crate is used to log, `tracing` if both are enabled.
//!
//! The store that uses an SQLite database is enabled by the `sqlite` feature of [`mcutt_store`].

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]

use std::borrow::Borrow;
use std::io::{BufWriter, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mcutt_core::bytes::{Decode, Encode, Error, ErrorKind};
use mcutt_core::logging::{debug, info, trace, warn};
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::connect::{Connect, KeepAlive};
use mcutt_packets::v3::disconnect::Disconnect;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::ping::PingReq;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, PublishAck, Response};
use mcutt_packets::v3::subscribe::Subscribe;
use mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::frame::{Frame, FrameBuffer};
use mcutt_session::{
    AllocSession as Session, Liveness, Resend, State, Status, Transport, closed_error,
};
use mcutt_store::Store;

use self::builder::Config;
use self::semaphore::{Permit, ReaderGuard, Semaphore};
use self::stream::Stream;
use self::sys::Timer;
use self::writer::SocketWriter;

pub use self::builder::ClientBuilder;
pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_session::rand;
pub use mcutt_session::{Backoff, BrokerUrl, NeedsStore, NeedsTls, Options, Percentage, TlsChosen};
pub use mcutt_store;
pub use mcutt_store::MemoryStore;
#[cfg(feature = "rustls")]
pub use rustls;
pub use url;

mod builder;
mod semaphore;
mod stream;
mod sys;
#[cfg(feature = "rustls")]
mod tls;
mod writer;

/// Size of the buffer to write a packet, a bigger payload is not copied.
const WRITE_BUFFER: usize = 1024;

/// Sends packet to the broker.
///
/// # Sending a PUBLISH
///
/// A PUBLISH with QoS 1 or 2 needs a packet identifier, so the application knows which message it's
/// for before it's sent:
///
/// 1. Get an identifier with [`Sender::reserve_pkid`], and associate it to the message.
/// 2. Send the message with [`Sender::publish`].
/// 3. When [`Receiver::recv`] returns the acknowledgement for the identifier, mark the message as
///    sent. It's the PUBACK for QoS 1. For QoS 2 it's the PUBREC, but the identifier is still in use
///    until the PUBCOMP.
///
/// The identifier can be reserved again only after the next call to [`Receiver::recv`], so the
/// application must be done with the acknowledgement before it.
///
/// The packets not acknowledged are kept in the [`Store`]. Without a clean session, they are sent
/// again automatically by [`ReaderHalf::connect`], or on the next connection created with the same
/// store, see [`ClientBuilder::store`].
///
/// # Lost connection
///
/// The connection is lost when [`Receiver::recv`] returns an I/O error or a protocol violation, or
/// if a packet can't be written. It's also lost if the Server stops answering for a whole
/// [keep alive](ClientBuilder::keep_alive), but only while calling [`Receiver::recv`]. Until the
/// client [reconnects](ReaderHalf::connect):
///
/// - A PUBLISH with QoS 1 or 2 is stored, and it's sent after the reconnection.
/// - The other packets can't be sent, it's an error with [`ErrorKind::Closed`].
///
/// # Acknowledgements
///
/// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
/// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
pub trait Sender {
    /// Reserves a packet identifier for a PUBLISH with QoS 1 or 2.
    ///
    /// It's in use until the PUBLISH is acknowledged, or [`Sender::release_pkid`] is called. It can
    /// be reserved before connecting.
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error>;

    /// Releases a packet identifier that will not be used.
    ///
    /// It's an error if it's not reserved, or if the PUBLISH was already sent.
    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Sends a PUBLISH packet.
    ///
    /// The packet identifier of a PUBLISH with QoS 1 or 2 must be reserved with
    /// [`Sender::reserve_pkid`]. On success the packet is in the [`Store`] until it's acknowledged,
    /// but it could still have to be sent if the connection is lost. On error it was not accepted,
    /// and the identifier is still reserved.
    ///
    /// If there are already [`Options::max_inflight`] PUBLISH with QoS 1 or 2 not acknowledged, the
    /// [`WriterHalf`] waits for the next PUBACK or PUBCOMP, in the order of the calls. If many can be
    /// sent at the same time, the order is guaranteed only for the ones of the same thread. They are
    /// received by [`Receiver::recv`], so it must be called from another thread. It's an error if the
    /// [`ReaderHalf`] is dropped, or if the connection is closed.
    ///
    /// The packets stored while the connection is lost are in flight too. No acknowledgement can be
    /// received in the meantime, so it doesn't wait and returns an error with
    /// [`ErrorKind::MaxInflight`].
    ///
    /// The [`Client`] can't receive while it's sending, so it doesn't wait and returns an error
    /// with [`ErrorKind::MaxInflight`]. Nothing is sent and the identifier is still reserved: call
    /// [`Receiver::recv`] until the next acknowledgement and try again.
    ///
    /// A packet bigger than [`Options::max_send_size`] is an error with [`ErrorKind::PacketTooBig`].
    ///
    /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
    /// flag. It's not needed on a new connection, since the Client already does it.
    fn publish(&self, publish: PublishBuilder) -> Result<(), Error>;

    /// Sends a PUBLISH packet, limiting how long to wait if there are too many in flight.
    ///
    /// After the timeout it's an error with [`ErrorKind::MaxInflight`]: nothing is sent and the
    /// identifier is still reserved. With [`Duration::ZERO`] it never waits for an acknowledgement.
    ///
    /// The timeout is not for writing the packet, that uses the one of the connection. It could also
    /// have to wait for the packet that another thread is writing. Otherwise see
    /// [`Sender::publish`], the [`Client`] never waits.
    fn publish_timeout(&self, publish: PublishBuilder, timeout: Duration) -> Result<(), Error>;

    /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
    fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error>;

    /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
    fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>;

    /// Acknowledges the last PUBLISH with QoS 1 or 2 returned by [`Receiver::recv`].
    ///
    /// The Client MUST acknowledge every PUBLISH it receives, even if it doesn't process it
    /// [MQTT-4.5.0-2]. A PUBLISH must be acknowledged before receiving the next packet, so the
    /// acknowledgements are sent in the order the PUBLISH packets were received [MQTT-4.6.0-2]
    /// [MQTT-4.6.0-3].
    ///
    /// Use [`Publish::ack`] to create the acknowledgement. It's an error if it doesn't match the
    /// PUBLISH waiting for one.
    fn ack(&self, ack: PublishAck) -> Result<(), Error>;

    /// Sends a DISCONNECT packet.
    ///
    /// The Network Connection is closed after the packet is sent, and the client can't reconnect. If
    /// the connection is lost nothing is sent, but a [`ReaderHalf::connect`] in progress or called
    /// later fails with [`ErrorKind::Closed`].
    fn disconnect(&self) -> Result<(), Error>;
}

/// Receives packet from the broker.
pub trait Receiver {
    /// Receives and parses a packet.
    ///
    /// A PUBLISH with QoS 1 or 2 must be acknowledged with [`Sender::ack`] before the next call,
    /// otherwise an error is returned. A duplicate PUBLISH with QoS 2 is acknowledged by the Client
    /// and not returned [MQTT-4.3.3-2]. Neither is an acknowledgement that doesn't match a packet
    /// sent.
    ///
    /// On any other error the Network Connection is closed. Use [`ReaderHalf::connect`] or
    /// [`Client::connect`] to open a new one.
    ///
    /// If nothing is received for a whole [keep alive](ClientBuilder::keep_alive) after a PINGREQ,
    /// the connection is dead and the error is a [`TimedOut`](std::io::ErrorKind::TimedOut) one.
    fn recv(&mut self) -> Result<Packet<'_>, Error>;
}

/// Opens the socket trying the addresses in order, returning the writer and the reader.
// TODO: use non blocking connect
fn connect_socket(
    addr: (&str, u16),
    timeout: Duration,
    transport: &Transport,
) -> Result<(Stream, Stream), Error> {
    let open = |addr| -> std::io::Result<_> {
        let deadline = Instant::now().checked_add(timeout);
        let socket = TcpStream::connect_timeout(&addr, timeout)?;
        socket.set_nodelay(true)?;

        Stream::open(socket, deadline, transport)
    };

    let addrs = addr
        .to_socket_addrs()
        .map_err(|error| Error::from_io(&error, "while resolving the address"))?;

    let mut last_error = Error::new(ErrorKind::Invalid, "socket addrs");

    for addr in addrs {
        match open(addr) {
            Ok(sockets) => return Ok(sockets),
            Err(error) => {
                debug!("couldn't connect to {}: {}", addr, error);

                last_error = Error::from_io(&error, "while opening socket");
            }
        }
    }

    Err(last_error)
}

/// Checks that a packet can be encoded, without sending it.
fn check_packet<P, V>(value: &V) -> Result<(), Error>
where
    P: Encode<V>,
    V: ?Sized,
{
    P::write_sync(&mut std::io::sink(), value).map(drop)
}

/// The MQTT client, for both reading and writing.
///
/// Create it with [`Client::builder`], then open the Network Connection with [`Client::connect`].
///
/// The [`Store`] keeps the packets sent until they are acknowledged.
#[derive(Debug)]
pub struct Client<T = MemoryStore> {
    writer: WriterHalf<T>,
    reader: ReaderHalf<T>,
}

impl Client {
    /// Returns the builder of a client.
    ///
    /// The [store](ClientBuilder::store) and if it [uses TLS](ClientBuilder::without_tls) must be
    /// chosen before building it, the other settings have a default.
    ///
    /// An empty client id needs a [clean session](ClientBuilder::clean_session).
    ///
    /// ```no_run
    /// use mcutt_sync::{BrokerUrl, Client, MemoryStore};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;
    ///
    /// let mut client = Client::builder("client-id")
    ///     .store(MemoryStore::new())
    ///     .without_tls()
    ///     .build()?;
    /// client.connect(&broker)?.error_for_code()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn builder(client_id: impl Into<String>) -> ClientBuilder {
        ClientBuilder::new(client_id.into())
    }
}

impl<T> Client<T>
where
    T: Store,
{
    /// Creates a client that is not connected.
    fn create(config: Config, tls: TlsChosen, options: Options, store: T) -> Result<Self, Error> {
        let buf = FrameBuffer::with_capacity(options.get_max_receive_size())
            .ok_or(Error::new(ErrorKind::Invalid, "max receive size"))?;

        let shared = Shared::new(store, options)?;
        shared.check_connect(&config.settings.packet()?)?;

        let writer = Arc::new(shared);
        let reader = ReaderHalf::create(buf, config, tls, Arc::clone(&writer))?;

        Ok(Self {
            writer: WriterHalf { shared: writer },
            reader,
        })
    }

    /// Connects to the broker, for the first time or after the connection was lost.
    ///
    /// See [`ReaderHalf::connect`].
    pub fn connect(&mut self, broker: &BrokerUrl) -> Result<ConnAck, Error> {
        self.reader.connect(broker)
    }

    /// Sends a PUBLISH packet.
    ///
    /// See [`Sender::publish`].
    pub fn publish(&self, publish: PublishBuilder) -> Result<(), Error> {
        self.writer.shared.publish(publish)
    }

    /// Splits the connection to send and receive from different threads.
    ///
    /// The [`WriterHalf`] can be cloned. The Network Connection is closed when all the halves are
    /// dropped, or by [`Sender::disconnect`].
    ///
    /// It should be called after [`Client::connect`], since no packet can be sent before it.
    ///
    /// [`Receiver::recv`] has to wait while another thread is writing a packet. If the Server stops
    /// reading until the Client does, the write times out and the connection is closed.
    #[must_use]
    pub fn split(self) -> (ReaderHalf<T>, WriterHalf<T>) {
        (self.reader, self.writer)
    }

    /// Closes the connection, returning the store with the packets not acknowledged.
    ///
    /// Pass it to [`ClientBuilder::store`] to continue the session on a new connection.
    ///
    /// The DISCONNECT is not sent, call [`Sender::disconnect`] before it if needed.
    #[must_use]
    pub fn into_store(self) -> T {
        let Self { writer, reader } = self;
        drop(reader);

        writer
            .into_store()
            .expect("the state is shared only between the two halves")
    }
}

impl<T> Sender for Client<T>
where
    T: Store,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.writer.reserve_pkid()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.writer.release_pkid(pkid)
    }

    fn publish(&self, publish: PublishBuilder) -> Result<(), Error> {
        // The reader is borrowed too, so no acknowledgement can be received while waiting
        self.writer.shared.publish(publish)
    }

    fn publish_timeout(&self, publish: PublishBuilder, _timeout: Duration) -> Result<(), Error> {
        self.publish(publish)
    }

    fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.writer.subscribe(filters)
    }

    fn unsubscribe<F, U>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f U>,
        U: Borrow<str>,
    {
        self.writer.unsubscribe(filters)
    }

    fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.writer.shared.ack(ack)
    }

    fn disconnect(&self) -> Result<(), Error> {
        self.writer.shared.disconnect()
    }
}

impl<T> Receiver for Client<T>
where
    T: Store,
{
    fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader.recv()
    }
}

/// Writer half of an MQTT connection.
///
/// It can be cloned to send packets from many threads.
#[derive(Debug)]
pub struct WriterHalf<T = MemoryStore> {
    shared: Arc<Shared<T>>,
}

impl<T> WriterHalf<T>
where
    T: Store,
{
    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Client::into_store`].
    #[must_use]
    pub fn into_store(self) -> Option<T> {
        Arc::into_inner(self.shared).map(Shared::into_store)
    }
}

impl<T> Clone for WriterHalf<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Sender for WriterHalf<T>
where
    T: Store,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        lock(&self.shared.session)?.reserve()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        lock(&self.shared.session)?.release(pkid)
    }

    fn publish(&self, publish: PublishBuilder) -> Result<(), Error> {
        self.shared.publish_wait(publish, None)
    }

    fn publish_timeout(&self, publish: PublishBuilder, timeout: Duration) -> Result<(), Error> {
        // Without a deadline if it's too far to be represented
        self.shared
            .publish_wait(publish, Instant::now().checked_add(timeout))
    }

    fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.shared.subscribe(filters)
    }

    fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        self.shared.unsubscribe(filters)
    }

    fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.shared.ack(ack)
    }

    fn disconnect(&self) -> Result<(), Error> {
        self.shared.disconnect()
    }
}

/// State shared by the halves of a connection.
#[derive(Debug)]
struct Shared<T> {
    /// A packet was sent since the last keep alive tick.
    sent_flag: AtomicBool,
    /// Locked only to read it or to change it with a transition.
    ///
    /// No other mutex is locked and nothing waits in the meantime, so it can be locked after any of
    /// the other ones.
    status: Mutex<Status>,
    /// Must not be locked after `writer`.
    session: Mutex<Session<T>>,
    /// Locked while writing a packet, so it's not interleaved with the ones of other threads.
    ///
    /// The socket is replaced only while it's locked, so an error of the previous one can't close the
    /// new connection.
    writer: Mutex<Option<SocketWriter>>,
    /// Socket of the writer.
    ///
    /// Locked only to clone or replace it, so it can be closed during a write.
    to_shutdown: Mutex<Option<Arc<Stream>>>,
    options: Options,
    /// Slots for the PUBLISH in flight.
    inflight: Arc<Semaphore>,
}

/// Locks a mutex of the connection.
fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, Error> {
    mutex
        .lock()
        .map_err(|_| Error::new(ErrorKind::Invalid, "connection state poisoned"))
}

impl<T> Shared<T> {
    fn new(store: T, options: Options) -> Result<Self, Error>
    where
        T: Store,
    {
        let session = Session::new(store);

        // They are counted even over the limit
        let inflight = Semaphore::new(options.get_max_inflight());
        inflight.set_used(session.in_flight()?);

        Ok(Self {
            sent_flag: AtomicBool::new(false),
            status: Mutex::new(Status::new()),
            session: Mutex::new(session),
            writer: Mutex::new(None),
            to_shutdown: Mutex::new(None),
            options,
            inflight: Arc::new(inflight),
        })
    }

    fn into_store(self) -> T
    where
        T: Store,
    {
        self.session
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_store()
    }

    fn lock_status(&self) -> MutexGuard<'_, Status> {
        // It's always valid, it's replaced only after the transition succeeded
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn status(&self) -> Status {
        *self.lock_status()
    }

    fn state(&self) -> State {
        self.status().state()
    }

    /// Changes the status with a transition, returning whether there was one.
    fn update(&self, transition: impl FnOnce(Status) -> Option<Status>) -> bool {
        let mut status = self.lock_status();

        transition(*status).map(|new| *status = new).is_some()
    }

    /// Changes the status with a transition that could fail, returning the new one.
    fn try_update(
        &self,
        transition: impl FnOnce(Status) -> Result<Status, Error>,
    ) -> Result<Status, Error> {
        let mut status = self.lock_status();

        *status = transition(*status)?;

        Ok(*status)
    }

    /// Checks that the CONNECT was accepted and the connection is still open.
    fn ensure_connected(&self) -> Result<(), Error> {
        self.state().ensure_connected()
    }

    /// Closes the Network Connection if the closure accepts the state, the client can't reconnect.
    ///
    /// No other packet can be sent after it returns `true`. It's `false` if it was already closed.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn close_if(&self, accept: impl FnOnce(State) -> bool) -> bool {
        let closed = self.update(|status| status.close().filter(|_| accept(status.state())));

        if closed {
            self.shutdown();
            self.inflight.close();

            info!("connection closed");
        }

        closed
    }

    /// Closes the Network Connection after an error, the client can reconnect.
    ///
    /// It does nothing if it's already closed, or replaced by a new one.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn lose(&self, epoch: u64) {
        if !self.update(|status| status.lose(epoch)) {
            return;
        }

        self.shutdown();
        self.inflight.set_down(true);

        info!("connection lost");
    }

    fn shutdown(&self) {
        // It's always valid, nothing can panic while it's locked
        let stream = self
            .to_shutdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(stream) = stream else {
            return;
        };

        if let Err(error) = stream.shutdown() {
            // The connection could already be closed by the peer
            debug!("couldn't shutdown the socket: {}", error);
        }
    }

    /// Closes the Network Connection if the result is an error.
    fn close_on_err<O>(&self, epoch: u64, res: Result<O, Error>) -> Result<O, Error> {
        res.inspect_err(|err| {
            warn!("closing the connection on error: {}", err);

            self.lose(epoch);
        })
    }

    /// Closes the Network Connection if writing to it failed.
    ///
    /// A packet is validated before anything is written, so other errors leave the stream intact
    /// and the connection usable. An I/O error could leave a partially written packet.
    fn close_on_write_err<O>(&self, epoch: u64, res: Result<O, Error>) -> Result<O, Error> {
        res.inspect_err(|err| {
            if err.is_io() {
                warn!("closing the connection on write error: {}", err);

                self.lose(epoch);
            }
        })
    }

    /// Sends a PINGREQ packet, if the connection is open.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn ping(&self) -> Result<(), Error> {
        if self.state() != State::Connected {
            return Ok(());
        }

        // The PINGREQ is a sent packet too, it sets the flag
        self.write_packet::<PingReq, _>(&())?;

        debug!("PINGREQ packet sent");

        Ok(())
    }

    /// Encodes and sends a packet on a connected connection.
    fn send<P, V>(&self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        let mut writer = lock(&self.writer)?;

        // After the lock, the connection could be lost or replaced by a new one while waiting for it
        let status = self.status();
        status.state().ensure_connected()?;

        self.write_locked::<P, V>(&mut writer, status.epoch(), value)
    }

    /// Encodes and writes a packet, also before the CONNACK.
    fn write_packet<P, V>(&self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        let mut writer = lock(&self.writer)?;

        // It could be closed by another thread while waiting for the lock
        let status = self.status();
        if !status.state().is_open() {
            return Err(closed_error());
        }

        self.write_locked::<P, V>(&mut writer, status.epoch(), value)
    }

    /// Encodes and writes a packet, waiting for the socket to be writable.
    ///
    /// The epoch must be read while the writer is locked, so it's the one of its socket.
    fn write_locked<P, V>(
        &self,
        writer: &mut Option<SocketWriter>,
        epoch: u64,
        value: &V,
    ) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        let Some(writer) = writer else {
            return Err(closed_error());
        };
        // The fields of the packet are written one by one, each would be a different TLS record
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER, writer);

        let res = P::write_sync(&mut writer, value).and_then(|_| {
            writer
                .flush()
                .map_err(|error| Error::from_io(&error, "while flushing the writer"))
        });

        // Discards the bytes left after an error, or they would be written when it's dropped
        let _ = writer.into_parts();

        self.close_on_write_err(epoch, res)?;

        self.sent_flag.store(true, Ordering::Release);

        Ok(())
    }

    /// Checks that the CONNECT is valid and it can be sent with the packets stored.
    fn check_connect(&self, connect: &ConnectBuilder<'_>) -> Result<(), Error>
    where
        T: Store,
    {
        lock(&self.session)?.check_session(connect)?;
        self.options.check_send_size::<Connect, _>(connect)?;

        check_packet::<Connect, _>(connect)
    }

    /// Sets the socket of a new connection, replacing the one that was lost.
    ///
    /// Returns the epoch of the connection.
    fn replace(&self, writer: SocketWriter) -> Result<u64, Error>
    where
        T: Store,
    {
        lock(&self.session)?.reset()?;

        let mut current = lock(&self.writer)?;

        *self
            .to_shutdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(writer.stream()));
        *current = Some(writer);
        self.sent_flag.store(false, Ordering::Release);

        // After the socket is replaced, so it's closed by a concurrent disconnect
        self.try_update(Status::start)
            .map(Status::epoch)
            .inspect_err(|_| self.shutdown())
    }

    /// Updates the session for the CONNACK, and sends the packets stored.
    ///
    /// The session is locked until the state changes. A PUBLISH of another thread is either stored
    /// before, or sent after the ones stored.
    fn resume_session(
        &self,
        epoch: u64,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
    ) -> Result<(), Error>
    where
        T: Store,
    {
        let mut session = lock(&self.session)?;

        self.inflight
            .release_many(session.connected(connect, connack)?.discarded);

        while session.resend(|packet| match packet {
            Resend::Publish(publish) => self.write_packet::<Publish, _>(&publish),
            Resend::PubRel(response) => self.respond(response),
        })? {}

        self.try_update(|status| status.accept(epoch))?;

        self.inflight.set_down(false);

        Ok(())
    }

    /// Sends the response to a received packet.
    fn respond(&self, response: Response) -> Result<(), Error> {
        self.write_packet::<Response, _>(&response)?;

        debug!("response sent: {:?}", response);

        Ok(())
    }
}

impl<T> Shared<T>
where
    T: Store,
{
    /// Sends a PUBLISH packet, without waiting if there are too many in flight.
    fn publish(&self, publish: PublishBuilder) -> Result<(), Error> {
        self.publish_with(publish, Semaphore::try_acquire)
    }

    /// Sends a PUBLISH packet, waiting until the deadline if there are too many in flight.
    fn publish_wait(
        &self,
        publish: PublishBuilder,
        deadline: Option<Instant>,
    ) -> Result<(), Error> {
        self.publish_with(publish, |inflight| inflight.acquire(deadline))
    }

    /// Sends a PUBLISH packet, calling the closure if it needs a slot.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all, fields(payload_bytes = publish.payload_len())))]
    fn publish_with<'s, F>(&'s self, publish: PublishBuilder, acquire: F) -> Result<(), Error>
    where
        F: FnOnce(&'s Semaphore) -> Result<Permit<'s>, Error>,
    {
        self.state().ensure_can_publish()?;
        // Before waiting, since it could never be sent
        self.options.check_send_size::<Publish, _>(&publish)?;

        if publish.pkid().is_some() {
            // The session is not locked while waiting, or the acknowledgements can't be handled
            let needs_slot = lock(&self.session)?.needs_slot(&publish)?;
            let permit = needs_slot.then(|| acquire(&self.inflight)).transpose()?;

            let taken = self.publish_or_queue(&publish, permit.is_some())?;

            if let Some(permit) = permit.filter(|_| taken) {
                permit.forget();
            }
        } else {
            self.send::<Publish, _>(&publish)?;
        }

        debug!("PUBLISH packet sent: {}", publish.publish_qos());

        Ok(())
    }

    /// Sends a PUBLISH with QoS 1 or 2, or stores it if the connection is lost.
    ///
    /// Returns whether the slot was taken.
    fn publish_or_queue(&self, publish: &PublishBuilder, has_slot: bool) -> Result<bool, Error> {
        // The state can't change to connected while it's locked
        let mut session = lock(&self.session)?;

        if self.state() == State::Connected {
            let res = session.publish(publish, has_slot, || self.send::<Publish, _>(publish));

            match res {
                // Lost before writing it
                Err(err) if err.kind() == ErrorKind::Closed => {}
                res => return res,
            }
        }

        // Nothing would ever send it
        if self.state() == State::Closed || self.inflight.is_reader_dropped() {
            return Err(closed_error());
        }

        // Or every reconnection would fail
        check_packet::<Publish, _>(publish)?;

        debug!("connection lost, storing the PUBLISH");

        session.queue(publish, has_slot)
    }

    /// Subscribes to one or more topic
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.ensure_connected()?;

        let pkid = lock(&self.session)?.subscribe(|pkid| {
            let packet = SubscribeBuilder::new(pkid, filters);
            self.options.check_send_size::<Subscribe, _>(&packet)?;

            self.send::<Subscribe, _>(&packet)
        })?;

        debug!("SUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    /// Unsubscribe to one or more topics
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        self.ensure_connected()?;

        let pkid = lock(&self.session)?.unsubscribe(|pkid| {
            let packet = UnsubscribeBuilder::new(pkid, filters);
            self.options.check_send_size::<Unsubscribe, _>(&packet)?;

            self.send::<Unsubscribe, _>(&packet)
        })?;

        debug!("UNSUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    /// Acknowledges the last PUBLISH received.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        lock(&self.session)?.ack(ack, || self.send::<PublishAck, _>(&ack))?;

        debug!("PUBLISH acknowledged: {}", ack);

        Ok(())
    }

    /// Sends the DISCONNECT and closes the Network Connection [MQTT-3.14.4-1].
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn disconnect(&self) -> Result<(), Error> {
        loop {
            match self.state() {
                state @ (State::Init | State::Closed) => return state.ensure_connected(),
                State::Connecting | State::Lost => {
                    // Otherwise the DISCONNECT must be sent, or another thread closed it
                    if self.close_if(|state| state != State::Connected) {
                        return Ok(());
                    }
                }
                State::Connected => {
                    let mut writer = lock(&self.writer)?;

                    let status = self.status();
                    if status.state() != State::Connected {
                        continue;
                    }

                    let res = self.write_locked::<Disconnect, _>(&mut writer, status.epoch(), &());

                    // No other packet can be sent after a DISCONNECT [MQTT-3.14.4-2]. It's still
                    // locked, so the other threads can't send one in the meantime.
                    self.close_if(|_| true);

                    return res;
                }
            }
        }
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<T = MemoryStore> {
    poll: mio::Poll,
    events: mio::Events,
    timer: Timer,
    /// Detects a dead connection, if the keep alive is enabled.
    liveness: Option<Liveness<Instant>>,
    buf: FrameBuffer<Box<[u8]>>,
    /// Empty until the first connection.
    inner: Option<Stream>,
    config: Arc<Config>,
    tls: TlsChosen,
    shared: Arc<Shared<T>>,
    _guard: ReaderGuard,
}

impl<T> ReaderHalf<T> {
    const READER: mio::Token = mio::Token(0);
    const TIMER: mio::Token = mio::Token(1);

    fn create(
        buf: FrameBuffer<Box<[u8]>>,
        config: Config,
        tls: TlsChosen,
        shared: Arc<Shared<T>>,
    ) -> Result<Self, Error> {
        let poll =
            mio::Poll::new().map_err(|error| Error::from_io(&error, "while creating poll"))?;
        // Disarmed, it's armed with the keep alive after the CONNECT
        let timer = Timer::new(poll.registry(), Self::TIMER)
            .map_err(|error| Error::from_io(&error, "while creating timer"))?;

        Ok(ReaderHalf {
            buf,
            inner: None,
            config: Arc::new(config),
            tls,
            timer,
            liveness: None,
            poll,
            events: mio::Events::with_capacity(128),
            _guard: ReaderGuard(Arc::clone(&shared.inflight)),
            shared,
        })
    }

    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Client::into_store`].
    #[must_use]
    pub fn into_store(self) -> Option<T>
    where
        T: Store,
    {
        Arc::into_inner(self.shared).map(Shared::into_store)
    }

    /// Starts the keep alive, see [`Liveness`].
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn set_keep_alive(&mut self, keep_alive: KeepAlive) -> Result<(), Error> {
        self.liveness = Liveness::new(keep_alive);

        self.timer
            .set(self.liveness.as_ref().map(Liveness::interval))
            .map_err(|error| Error::from_io(&error, "while setting interval time"))
    }

    /// Reads until the current packet is complete.
    ///
    /// Keeps track of the bytes read, the rest of the packet could still have to arrive.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn read(&mut self) -> Result<(), Error> {
        let Some(inner) = &mut self.inner else {
            return Err(closed_error());
        };

        while let Some(space) = self.buf.unfilled()? {
            let read = match inner.read(space) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(Error::from_io(&error, "while reading"));
                }
            };

            if read == 0 {
                return Err(Error::new(
                    ErrorKind::StdIo(std::io::ErrorKind::UnexpectedEof),
                    "while reading",
                ));
            }

            self.buf.advance(read);

            if let Some(liveness) = &mut self.liveness {
                liveness.progress();
            }
        }

        Ok(())
    }

    /// Sends the PINGREQ if it's needed after a tick of the timer.
    fn handle_tick(&mut self) -> Result<(), Error> {
        let Some(liveness) = &mut self.liveness else {
            return Ok(());
        };

        if liveness.tick(self.shared.sent_flag.swap(false, Ordering::AcqRel)) {
            self.shared.ping()?;
            // After the write, since it could wait for another one
            liveness.pinged(Instant::now());
        }

        Ok(())
    }

    /// Checks if a packet can still arrive, returning how long to wait for it.
    ///
    /// It must be called when there is nothing to read.
    fn time_left(&self, deadline: Option<Instant>) -> Result<Duration, Error> {
        const POLL: Duration = Duration::from_millis(100);

        let answer = self.liveness.as_ref().and_then(Liveness::deadline);
        let mut wait = POLL;

        for (deadline, msg) in [
            (deadline, "while waiting for a packet"),
            (answer, "the server didn't answer the PINGREQ"),
        ] {
            let Some(deadline) = deadline else {
                continue;
            };

            let left = deadline.saturating_duration_since(Instant::now());

            if left.is_zero() {
                return Err(Error::new(
                    ErrorKind::StdIo(std::io::ErrorKind::TimedOut),
                    msg,
                ));
            }

            wait = wait.min(left);
        }

        Ok(wait)
    }

    /// Waits for the next packet, sending the PINGREQ when the timer ticks.
    ///
    /// The events are only used to wake up. A new one is guaranteed only after the source returned
    /// [`WouldBlock`](std::io::ErrorKind::WouldBlock), so both the timer and the socket are always
    /// read before polling.
    ///
    /// It's an error if there is no packet before the deadline, or if the Server doesn't answer the
    /// PINGREQ.
    fn poll_event(&mut self, deadline: Option<Instant>) -> Result<(), Error> {
        loop {
            // Checked before the socket, so the ping is sent even if there is always data to read
            let expired = self
                .timer
                .expired()
                .map_err(|error| Error::from_io(&error, "while reading timer"))?;

            if expired {
                debug!("timer checking for ping");

                self.handle_tick()?;
            }

            match self.read() {
                Ok(()) => break,
                Err(err) if would_block(&err) => {}
                Err(err) => return Err(err),
            }

            // Only after reading, the answer could already be in the socket
            let wait = self.time_left(deadline)?;

            match self.poll.poll(&mut self.events, Some(wait)) {
                Ok(()) => {}
                // By a signal, the socket is checked again
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::from_io(&error, "while polling")),
            }
        }

        Ok(())
    }
}

impl<T> ReaderHalf<T>
where
    T: Store,
{
    /// Connects to the broker, for the first time or after the connection was lost.
    ///
    /// It opens the Network Connection, sends the CONNECT and waits for the Server's [`ConnAck`]. The
    /// `mqtts` scheme uses the TLS configuration (`ClientBuilder::tls_config`) of the client, and
    /// never falls back to an unencrypted connection.
    ///
    /// Call it again when [`Receiver::recv`] fails. The [`WriterHalf`]s are still valid, and can be
    /// used in the meantime as described in [`Sender`]. It tries only once and it can be called again
    /// if it fails, use [`Backoff`] for the delay between the attempts.
    ///
    /// Without a clean session, the PUBLISH and PUBREL packets not acknowledged are sent again before
    /// it returns, see [`ClientBuilder::store`]. With one they are discarded [MQTT-3.1.2-6]. The
    /// PUBLISH packets stored while the connection was lost are always sent, after the other ones.
    ///
    /// The SUBSCRIBE and UNSUBSCRIBE packets are never sent again. If the
    /// [`ConnAck::session_present`] is `false` the Server lost the subscriptions, so the application
    /// must subscribe again.
    ///
    /// See [`ClientBuilder::timeout`] for how long it can wait.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if the client was closed by [`Sender::disconnect`], it can't connect
    /// again. It's also an error if it's still connected, or for a `mqtts` URL without a TLS
    /// configuration.
    ///
    /// With [`InvalidData`](std::io::ErrorKind::InvalidData) if the TLS handshake fails, for example
    /// if the certificate of the Server is not valid. The reason is logged.
    ///
    /// It's not an error if the Server refused the connection, check the
    /// [`ConnAck::return_code`]. The connection is closed, and this method can be called again.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub fn connect(&mut self, broker: &BrokerUrl) -> Result<ConnAck, Error> {
        self.shared.state().ensure_can_connect()?;

        let transport = self.tls.transport(broker)?;
        let config = Arc::clone(&self.config);
        let Config { settings, timeout } = &*config;

        // The rest was validated when the client was created
        let connect = settings.packet()?;
        lock(&self.shared.session)?.check_session(&connect)?;

        settings.warn_unused_credentials(broker);

        let (writer, reader) = connect_socket(broker.addr(), *timeout, &transport)?;
        let writer = SocketWriter::new(writer, *timeout)
            .map_err(|error| Error::from_io(&error, "while registering the writer"))?;

        self.replace_socket(reader)?;
        let epoch = self.shared.replace(writer)?;

        // Without a deadline if it's too far to be represented
        self.handshake(epoch, &connect, Instant::now().checked_add(*timeout))
    }

    /// Discards the state of the previous socket, and registers the new one.
    fn replace_socket(&mut self, reader: Stream) -> Result<(), Error> {
        let registry = self.poll.registry();

        // Explicitly, since the writer could still have the same socket open
        if let Some(inner) = &mut self.inner
            && let Err(error) = registry.deregister(inner)
        {
            debug!("couldn't deregister the previous socket: {}", error);
        }

        registry
            .register(
                self.inner.insert(reader),
                Self::READER,
                mio::Interest::READABLE,
            )
            .map_err(|error| Error::from_io(&error, "while registering socket"))?;

        self.buf.reset();
        self.liveness = None;

        // Until the CONNACK, discarding a previous tick
        self.timer
            .set(None)
            .and_then(|()| self.timer.expired())
            .map(drop)
            .map_err(|error| Error::from_io(&error, "while stopping the timer"))
    }

    /// Sends the CONNECT and waits for the CONNACK, then sends the packets stored.
    ///
    /// The connection is lost if it fails.
    fn handshake(
        &mut self,
        epoch: u64,
        connect: &ConnectBuilder<'_>,
        deadline: Option<Instant>,
    ) -> Result<ConnAck, Error> {
        let res = self.try_handshake(epoch, connect, deadline);

        self.shared.close_on_err(epoch, res)
    }

    fn try_handshake(
        &mut self,
        epoch: u64,
        connect: &ConnectBuilder<'_>,
        deadline: Option<Instant>,
    ) -> Result<ConnAck, Error> {
        trace!("sending CONNECT packet");

        self.shared.write_packet::<Connect, _>(connect)?;

        trace!("waiting for CONNACK packet");

        self.poll_event(deadline)?;
        let connack = *ConnAck::consume(self.buf.packet()?)?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            self.shared.lose(epoch);

            return Ok(connack);
        }

        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        self.set_keep_alive(connect.get_keepalive())?;

        self.shared.resume_session(epoch, connect, &connack)?;

        Ok(connack)
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    fn read_next(&mut self) -> Result<(), Error> {
        loop {
            self.buf.consume();

            self.poll_event(None)?;

            let bytes = match self.buf.frame() {
                Frame::Packet(bytes) => bytes,
                Frame::Skipped(publish) => {
                    let response = lock(&self.shared.session)?.skip(&publish)?;

                    if let Some(response) = response {
                        self.shared.respond(response)?;
                    }

                    continue;
                }
            };

            let packet = Packet::consume(bytes)?;

            let mut session = lock(&self.shared.session)?;
            let handled = session.handle(&packet)?;

            let responded = handled
                .response
                .map_or(Ok(()), |response| self.shared.respond(response));

            drop(session);

            if handled.freed {
                self.shared.inflight.release();
            }

            // The session is already updated, so the packet must be delivered even if the connection
            // was lost. The next call returns the error.
            if !handled.deliver {
                responded?;
            }

            if handled.deliver {
                return Ok(());
            }
        }
    }
}

impl<T> Receiver for ReaderHalf<T>
where
    T: Store,
{
    /// Receives from the socket.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn recv(&mut self) -> Result<Packet<'_>, Error> {
        // Only the reader starts a new connection
        let status = self.shared.status();
        status.state().ensure_connected()?;

        lock(&self.shared.session)?.start_recv()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next();
        self.shared.close_on_err(status.epoch(), res)?;

        let pkt = Packet::consume(self.buf.packet()?)?;

        info!("packet received: {}", pkt);

        Ok(pkt)
    }
}

fn would_block(err: &Error) -> bool {
    err.kind() == ErrorKind::StdIo(std::io::ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn error_of_an_old_connection_is_ignored() {
        let shared = Shared::new(MemoryStore::new(), Options::new()).unwrap();

        let old = shared.try_update(Status::start).unwrap().epoch();
        shared.lose(old);
        assert_eq!(shared.state(), State::Lost);

        let new = shared.try_update(Status::start).unwrap().epoch();
        shared.lose(old);
        assert_eq!(shared.state(), State::Connecting);

        shared.lose(new);
        assert_eq!(shared.state(), State::Lost);
    }
}
