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
//! The messages with QoS 1 and 2 not acknowledged are in the store. They are sent again after the
//! reconnection, before the new ones, if the Server still has the session.
//!
//! It doesn't with a [clean session](ClientBuilder::clean_session), or if it lost it: the
//! [`ConnAck::session_present`](mcutt_packets::v3::connect::ack::ConnAck::session_present) is `false`. The packets
//! are then discarded, and the application must publish again the messages without a PUBACK or PUBREC, see
//! [lost session](mcutt_store#lost-session). It must also subscribe again, since the subscriptions are not
//! stored by the client.
//!
//! To send a new message with QoS 1 or 2, the [`WriterHalf`]s wait for the reconnection. It's not in the
//! store in the meantime, so it's lost if the application exits. The thread that connects can't wait for one of them at the same time.
//! A client that is not split returns an error instead, see [`Sender`].
//!
//! # Limits
//!
//! The [`Options`] limit the messages in flight and the size of the packets. By default they are:
//!
//! - 64 messages with QoS 1 or 2 sent and not acknowledged, see [`Options::max_inflight`].
//! - 256 KiB for each packet received, see [`Options::max_receive_size`]. A bigger message is acknowledged
//!   and skipped.
//! - 64 KiB for each packet sent, see [`Options::max_send_size`].
//!
//! # Send buffer
//!
//! The packets are added to a buffer, and the first thread that is sending writes them to the socket also for
//! the other ones. So the packets of many threads are sent together.
//!
//! Its size is a multiple of the biggest packet, see [`Options::send_buffer`]. By default each client
//! allocates 576 KiB. The methods to send a packet wait if it's full.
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
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZero;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_core::logging::{debug, info, trace, warn};
use mcutt_core::net::blocking::Connect;
use mcutt_core::shared::Lock;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::PublishAck;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::client::{Position, Unavailable};
use mcutt_session::frame::{Frame, FrameBuffer};
use mcutt_session::{Transport, closed_error};
use mcutt_store::Store;

use self::builder::Config;
use self::shared::Shared;
use self::stream::Stream;
use self::writer::SocketWriter;

pub use self::builder::ClientBuilder;
pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_session::rand;
pub use mcutt_session::traits::blocking::{Receiver, Sender};
pub use mcutt_session::{
    Backoff, BrokerUrl, NeedsStore, NeedsTls, Options, Percentage, SendBuffer, TlsChosen,
};
pub use mcutt_store;
pub use mcutt_store::MemoryStore;
#[cfg(feature = "rustls")]
pub use rustls;
pub use url;

mod builder;
mod shared;
mod stream;
#[cfg(feature = "rustls")]
mod tls;
mod writer;

/// Opens the sockets with the standard library.
struct Connector<'a> {
    /// How long to wait for each address.
    timeout: Duration,
    transport: &'a Transport,
}

impl Connect for Connector<'_> {
    type Address = BrokerUrl;

    /// The writer and the reader.
    type Conn = (Stream, Stream);

    type Error = Error;

    /// Tries the addresses in order.
    // TODO: use non blocking connect
    fn connect(&self, broker: &BrokerUrl) -> Result<(Stream, Stream), Error> {
        let open = |addr| -> std::io::Result<_> {
            let deadline = Instant::now().checked_add(self.timeout);
            let socket = TcpStream::connect_timeout(&addr, self.timeout)?;
            socket.set_nodelay(true)?;

            Stream::open(socket, deadline, self.transport)
        };

        let addrs = broker
            .addr()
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
        let connect = config.settings.packet()?;
        shared.with(|output| output.client.check_connect(&connect))?;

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
        Sender::publish(self, publish)
    }

    /// Splits the connection to send and receive from different threads.
    ///
    /// The [`WriterHalf`] can be cloned. The Network Connection is closed when all the halves are
    /// dropped, or by [`Sender::disconnect`].
    ///
    /// It should be called after [`Client::connect`], since no packet can be sent before it.
    ///
    /// [`Receiver::recv`] also works while another thread is writing a packet, so the Server can stop
    /// reading until the Client does.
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
        self.writer.shared.publish(&publish, Unavailable::Fail)
    }

    fn publish_timeout(&self, publish: PublishBuilder, _timeout: Duration) -> Result<(), Error> {
        Sender::publish(self, publish)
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
        self.writer.ack(ack)
    }

    fn disconnect(&self) -> Result<(), Error> {
        self.writer.disconnect()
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
        self.shared.with(|output| output.client.reserve_pkid())
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.with(|output| output.client.release_pkid(pkid))
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all, fields(payload_bytes = publish.payload_len())))]
    fn publish(&self, publish: PublishBuilder) -> Result<(), Error> {
        self.shared.publish(&publish, Unavailable::Wait)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all, fields(payload_bytes = publish.payload_len())))]
    fn publish_timeout(&self, publish: PublishBuilder, timeout: Duration) -> Result<(), Error> {
        match Instant::now().checked_add(timeout) {
            Some(deadline) => self.shared.publish_until(&publish, deadline),
            // Too far to be represented
            None => self.shared.publish(&publish, Unavailable::Wait),
        }
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        let pkid = self.shared.send(|client| client.poll_subscribe(filters))?;

        debug!("SUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        // The identifier is assigned when it's added to the buffer
        let mut packet = UnsubscribeBuilder::new(NonZero::<u16>::MIN, filters);

        let pkid = self
            .shared
            .send(|client| client.poll_unsubscribe(&mut packet))?;

        debug!("UNSUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.shared
            .send(|client| client.poll_ack(ack).map_ok(|position| ((), position)))?;

        debug!("PUBLISH acknowledged: {}", ack);

        Ok(())
    }

    /// Sends the DISCONNECT and closes the Network Connection [MQTT-3.14.4-1].
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    fn disconnect(&self) -> Result<(), Error> {
        self.shared.disconnect()
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<T = MemoryStore> {
    poll: mio::Poll,
    events: mio::Events,
    buf: FrameBuffer<Box<[u8]>>,
    /// Empty until the first connection.
    inner: Option<Stream>,
    config: Arc<Config>,
    tls: TlsChosen,
    shared: Arc<Shared<T>>,
}

impl<T> Drop for ReaderHalf<T> {
    fn drop(&mut self) {
        // No acknowledgement can be received, and the client can't reconnect
        self.shared.drop_reader();
    }
}

impl<T> ReaderHalf<T> {
    const READER: mio::Token = mio::Token(0);

    fn create(
        buf: FrameBuffer<Box<[u8]>>,
        config: Config,
        tls: TlsChosen,
        shared: Arc<Shared<T>>,
    ) -> Result<Self, Error> {
        let poll =
            mio::Poll::new().map_err(|error| Error::from_io(&error, "while creating poll"))?;

        Ok(ReaderHalf {
            buf,
            inner: None,
            config: Arc::new(config),
            tls,
            poll,
            events: mio::Events::with_capacity(128),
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
        let shared = Arc::clone(&self.shared);
        drop(self);

        Arc::into_inner(shared).map(Shared::into_store)
    }
}

impl<T> ReaderHalf<T>
where
    T: Store,
{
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

            self.shared.with(|output| output.client.progress());
        }

        Ok(())
    }

    /// Checks if a packet can still arrive, returning how long to wait for it.
    ///
    /// It must be called when there is nothing to read.
    fn time_left(&self, deadline: Option<Instant>) -> Result<Duration, Error> {
        const POLL: Duration = Duration::from_millis(100);

        let (answer, next_tick) = self
            .shared
            .with(|output| (output.client.deadline(), output.client.next_tick()));
        let now = Instant::now();
        let mut wait = POLL;

        for (deadline, msg) in [
            (deadline, "while waiting for a packet"),
            (answer, "the server didn't answer the PINGREQ"),
        ] {
            let Some(deadline) = deadline else {
                continue;
            };

            let left = deadline.saturating_duration_since(now);

            if left.is_zero() {
                return Err(Error::new(
                    ErrorKind::StdIo(std::io::ErrorKind::TimedOut),
                    msg,
                ));
            }

            wait = wait.min(left);
        }

        if let Some(tick) = next_tick {
            wait = wait.min(tick.saturating_duration_since(now));
        }

        Ok(wait)
    }

    /// Waits for the next packet, sending the PINGREQ and the packets that didn't fit in the socket.
    ///
    /// It never waits only for the socket to be writable, since the Server could be waiting for the Client to
    /// read.
    ///
    /// The events are only used to wake up. A new one is guaranteed only after the source returned
    /// [`WouldBlock`](std::io::ErrorKind::WouldBlock), so the socket is always read before polling.
    ///
    /// It's an error if there is no packet before the deadline, or if the Server doesn't answer the
    /// PINGREQ.
    fn read_frame(&mut self, epoch: u64, deadline: Option<Instant>) -> Result<(), Error> {
        loop {
            // Checked before the socket, so the ping is sent even if there is always data to read
            let ((can_read, answer), written) = self.shared.push(|output| {
                let client = &mut output.client;

                client.status().ensure_open(epoch)?;
                client.tick(Instant::now())?;

                Ok((client.can_read(), client.deadline()))
            })?;
            written?;

            // With TLS the socket could have to write also without a packet
            if let Some(inner) = self.inner.as_ref().filter(|inner| inner.has_pending()) {
                inner
                    .try_write(&[])
                    .map_err(|error| Error::from_io(&error, "while writing"))?;
            }

            // The response to a packet needs some space. The answer could already be in the socket, if the
            // application didn't call `recv` for a while.
            if can_read || answer.is_some_and(|answer| answer <= Instant::now()) {
                match self.read() {
                    Ok(()) => return Ok(()),
                    Err(err) if would_block(&err) => {}
                    Err(err) => return Err(err),
                }
            }

            let wait = self.time_left(deadline)?;

            match self.poll.poll(&mut self.events, Some(wait)) {
                Ok(()) => {}
                // By a signal, the socket is checked again
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::from_io(&error, "while polling")),
            }
        }
    }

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
    /// If the Server has the session, the PUBLISH and PUBREL packets not acknowledged are sent again, see
    /// [`ClientBuilder::store`]. The ones that can't be written immediately are written by the next calls
    /// to [`Receiver::recv`], or before the next packet sent.
    ///
    /// Then the ones waiting to publish continue, see [`Sender`].
    ///
    /// If the [`ConnAck::session_present`] is `false`, with a clean session [MQTT-3.1.2-6] or since the Server
    /// lost it:
    ///
    /// - The packets not acknowledged are discarded. The application must publish again the messages without a
    ///   PUBACK or PUBREC, see [lost session](mcutt_store#lost-session).
    /// - The subscriptions are lost too, so the application must subscribe again.
    ///
    /// The SUBSCRIBE and UNSUBSCRIBE packets are never sent again.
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
        self.shared
            .with(|output| output.client.check_connect(&connect))?;

        settings.warn_unused_credentials(broker);

        let (writer, reader) = Connector {
            timeout: *timeout,
            transport: &transport,
        }
        .connect(broker)?;
        let writer = SocketWriter::new(writer, *timeout)
            .map_err(|error| Error::from_io(&error, "while registering the writer"))?;

        self.replace_socket(reader)?;
        let position = self.shared.start_connect(writer, &connect)?;

        // Without a deadline if it's too far to be represented
        let deadline = Instant::now().checked_add(*timeout);
        let res = self.handshake(position, &connect, deadline);

        self.close_on_err(position.epoch(), res)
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
                // Also to write what didn't fit, without waiting only for it
                mio::Interest::READABLE | mio::Interest::WRITABLE,
            )
            .map_err(|error| Error::from_io(&error, "while registering socket"))?;

        self.buf.reset();

        Ok(())
    }

    /// Closes the Network Connection if the result is an error.
    fn close_on_err<O>(&self, epoch: u64, res: Result<O, Error>) -> Result<O, Error> {
        res.inspect_err(|err| {
            warn!("closing the connection on error: {}", err);

            self.shared.lose(epoch);
        })
    }

    /// Sends the CONNECT and waits for the CONNACK, then starts to send the packets stored.
    ///
    /// The connection is lost if it fails.
    fn handshake(
        &mut self,
        position: Position,
        connect: &ConnectBuilder<'_>,
        deadline: Option<Instant>,
    ) -> Result<ConnAck, Error> {
        trace!("sending CONNECT packet");

        self.shared.written(position)?;

        trace!("waiting for CONNACK packet");

        self.read_frame(position.epoch(), deadline)?;
        let connack = *ConnAck::consume(self.buf.packet()?)?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            self.shared.lose(position.epoch());

            return Ok(connack);
        }

        // Without waiting for all of them. The error of the write is returned by the next call.
        let ((), _) = self.shared.push(|output| {
            output
                .client
                .finish_connect(position.epoch(), connect, &connack, Instant::now())
        })?;

        Ok(connack)
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    fn read_next(&mut self, epoch: u64) -> Result<(), Error> {
        loop {
            self.buf.consume();

            self.read_frame(epoch, None)?;

            let bytes = match self.buf.frame() {
                Frame::Packet(bytes) => bytes,
                Frame::Skipped(publish) => {
                    let ((), written) = self.shared.push(|output| output.client.skip(&publish))?;
                    written?;

                    continue;
                }
            };

            let packet = Packet::consume(bytes)?;

            // The session is already updated, so the packet must be delivered even if the connection
            // is lost. The next call returns the error.
            let (deliver, written) = self.shared.push(|output| output.client.handle(&packet))?;

            if deliver {
                return Ok(());
            }

            written?;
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
        let epoch = self.shared.with(|output| {
            output.client.start_recv()?;

            Ok::<_, Error>(output.client.status().epoch())
        })?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next(epoch);
        self.close_on_err(epoch, res)?;

        let pkt = Packet::consume(self.buf.packet()?)?;

        info!("packet received: {}", pkt);

        Ok(pkt)
    }
}

fn would_block(err: &Error) -> bool {
    err.kind() == ErrorKind::StdIo(std::io::ErrorKind::WouldBlock)
}
