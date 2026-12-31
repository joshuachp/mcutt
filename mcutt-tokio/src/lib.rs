//! Async client implementation using the [`tokio`] [`TcpStream`](tokio::net::TcpStream).
//!
//! The [`Client`] is created by a [builder](Client::builder), and connects to an `mqtt://` or
//! `mqtts://` [URL](BrokerUrl). The second one uses TLS, it needs the `rustls` feature.
//!
//! No task is spawned by the client: the packets are read, and the PINGREQ for the keep alive are
//! sent, only while [`Receiver::recv`] is polled. This is also needed to detect that the Server
//! doesn't answer anymore. So the application must always call it, also if it only sends messages.
//!
//! The runtime must have both the I/O and time drivers enabled.
//!
//! # Example
//!
//! Subscribes to a topic, then prints and acknowledges the messages:
//!
//! ```no_run
//! use mcutt_tokio::mcutt_packets::v3::packet::Packet;
//! use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
//! use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
//! use mcutt_tokio::{BrokerUrl, Client, MemoryStore, Receiver, Sender};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;
//!
//!     let mut client = Client::builder("client-id")
//!         .store(MemoryStore::new())
//!         .without_tls()
//!         .build()?;
//!
//!     let connack = client.connect(&broker).await?.error_for_code()?;
//!
//!     // Otherwise the broker still has the subscriptions
//!     if !connack.session_present() {
//!         client
//!             .subscribe(&[SubscribeFilter {
//!                 topic: "sensors/temperature",
//!                 qos: RequestedQos::AtLeastOnce,
//!             }])
//!             .await?;
//!     }
//!
//!     loop {
//!         let ack = match client.recv().await? {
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
//!             client.ack(ack).await?;
//!         }
//!     }
//! }
//! ```
//!
//! # Sending and receiving
//!
//! The client can be used from a single task, or [split](Client::split) to send and receive from different
//! ones. The [`WriterHalf`] can be cloned, to send from many tasks.
//!
//! A message with QoS 1 or 2 needs a packet identifier, see [`Sender`] for how it's used:
//!
//! ```no_run
//! # use mcutt_tokio::mcutt_core::bytes::Error;
//! use mcutt_tokio::mcutt_packets::v3::packet::Packet;
//! use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
//! use mcutt_tokio::{Client, Receiver, Sender};
//!
//! # async fn example(client: Client) -> Result<(), Error> {
//! let (mut reader, writer) = client.split();
//!
//! let receiver = tokio::spawn(async move {
//!     loop {
//!         // Also receives the acknowledgements of the messages sent
//!         match reader.recv().await {
//!             Ok(Packet::PubAck(puback)) => println!("{puback}"),
//!             Ok(_) => {}
//!             Err(err) => return err,
//!         }
//!     }
//! });
//!
//! let pkid = writer.reserve_pkid()?;
//! let qos = PublishQos::AtLeastOnce { pkid, dup: false };
//! writer.publish(PublishBuilder::new("sensors/temperature", b"21.5").qos(qos)).await?;
//! # let _ = receiver;
//! # Ok(())
//! # }
//! ```
//!
//! [`Receiver::recv`] is cancel safe, so a single task can also use it in a `tokio::select!`.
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
//! use mcutt_tokio::mcutt_core::bytes::Error;
//! use mcutt_tokio::mcutt_packets::v3::connect::ack::ConnAck;
//! use mcutt_tokio::{Backoff, BrokerUrl, Client};
//!
//! /// Subscribes if there is no session, then receives until the connection is lost.
//! async fn receive(client: &mut Client, connack: ConnAck) -> Result<(), Error> {
//!     // Like in the first example
//! #   let _ = (client, connack);
//! #   Ok(())
//! }
//!
//! async fn run(mut client: Client, broker: BrokerUrl) {
//!     let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));
//!
//!     loop {
//!         let res = client.connect(&broker).await.and_then(|connack| connack.error_for_code());
//!
//!         match res {
//!             Ok(connack) => {
//!                 backoff.reset();
//!
//!                 if let Err(err) = receive(&mut client, connack).await {
//!                     eprintln!("connection lost: {err}");
//!                 }
//!             }
//!             Err(err) => eprintln!("couldn't connect: {err}"),
//!         }
//!
//!         tokio::time::sleep(backoff.next_delay()).await;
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
//! store in the meantime, so it's lost if the application exits. The task that connects can't wait for one of them at the same time, unless it uses a `tokio::select!` or a
//! timeout.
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
//! The packets are added to a buffer, and the first task that is sending writes them to the socket also for
//! the other ones. So the packets of many tasks are sent together.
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
use std::num::NonZero;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, Sleep};

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_core::logging::{debug, info, trace, warn};
use mcutt_core::net::send::Connect;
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
use mcutt_store::asynchronous::send::AsyncStore;

use self::builder::Config;
use self::shared::{Interest, LoseGuard, Shared, writable};
use self::stream::Stream;

pub use self::builder::ClientBuilder;
pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_session::rand;
pub use mcutt_session::traits::send::{Receiver, Sender};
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

/// Opens the sockets with tokio.
struct Connector<'a> {
    /// How long to wait for each address.
    timeout: Duration,
    transport: &'a Transport,
}

impl Connect for Connector<'_> {
    type Address = BrokerUrl;

    /// The two halves share it.
    type Conn = Stream;

    type Error = Error;

    /// Tries the addresses in order.
    async fn connect(&self, broker: &BrokerUrl) -> Result<Stream, Error> {
        let addrs = tokio::net::lookup_host(broker.addr())
            .await
            .map_err(|error| Error::from_io(&error, "while resolving the address"))?;

        let mut last_error = Error::new(ErrorKind::Invalid, "socket addrs");

        for addr in addrs {
            let res =
                match tokio::time::timeout(self.timeout, Stream::connect(addr, self.transport))
                    .await
                {
                    Ok(res) => res,
                    Err(elapsed) => Err(elapsed.into()),
                };

            match res {
                Ok(stream) => return Ok(stream),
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
/// Create it with [`Client::builder`], then open the Network Connection with [`Client::connect`]. It's
/// closed when the client is dropped.
///
/// The [store](AsyncStore) keeps the packets sent until they are acknowledged. Its I/O is done by short tasks of the
/// runtime used to [connect](Client::connect), or by its blocking threads.
#[derive(Debug)]
pub struct Client<T: AsyncStore = MemoryStore> {
    reader: ReaderHalf<T>,
    writer: WriterHalf<T>,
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
    /// use mcutt_tokio::{BrokerUrl, Client, MemoryStore};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;
    ///
    /// let mut client = Client::builder("client-id")
    ///     .store(MemoryStore::new())
    ///     .without_tls()
    ///     .build()?;
    /// client.connect(&broker).await?.error_for_code()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn builder(client_id: impl Into<String>) -> ClientBuilder {
        ClientBuilder::new(client_id.into())
    }
}

impl<T> Client<T>
where
    T: AsyncStore,
{
    /// Creates a client that is not connected.
    fn create(config: Config, tls: TlsChosen, options: Options, store: T) -> Result<Self, Error> {
        let buf = FrameBuffer::with_capacity(options.get_max_receive_size())
            .ok_or(Error::new(ErrorKind::Invalid, "max receive size"))?;

        let shared = Arc::new(Shared::new(store, options)?);
        let connect = config.settings.packet()?;
        shared.with(|output| output.client.check_connect(&connect))?;

        Ok(Self {
            reader: ReaderHalf {
                stream: None,
                buf,
                timer: None,
                config: Arc::new(config),
                tls,
                shared: Arc::clone(&shared),
            },
            writer: WriterHalf { shared },
        })
    }
}

impl<T> Client<T>
where
    T: AsyncStore,
{
    /// Connects to the broker, for the first time or after the connection was lost.
    ///
    /// See [`ReaderHalf::connect`].
    pub async fn connect(&mut self, broker: &BrokerUrl) -> Result<ConnAck, Error> {
        self.reader.connect(broker).await
    }

    /// Splits the connection to send and receive from different tasks.
    ///
    /// The [`WriterHalf`] can be cloned. The Network Connection is closed when all the halves are
    /// dropped, or by [`Sender::disconnect`].
    ///
    /// It should be called after [`Client::connect`], since no packet can be sent before it.
    #[must_use]
    pub fn split(self) -> (ReaderHalf<T>, WriterHalf<T>) {
        (self.reader, self.writer)
    }

    /// Closes the connection, returning the store with the packets not acknowledged.
    ///
    /// Pass it to [`ClientBuilder::store`] to continue the session on a new connection.
    ///
    /// The DISCONNECT is not sent, call [`Sender::disconnect`] before it if needed.
    ///
    /// It waits for the operation of the store in progress, also if the future that started it was dropped. The
    /// store is lost if this future is dropped.
    ///
    /// # Panics
    ///
    /// If the store panicked.
    pub async fn into_store(self) -> T {
        let Self { reader, writer } = self;
        drop(reader);

        writer
            .into_store()
            .await
            .expect("the state is shared only between the two halves")
    }
}

impl<T> Sender for Client<T>
where
    T: AsyncStore,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.writer.reserve_pkid()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.writer.release_pkid(pkid)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        // The reader is borrowed too, so no acknowledgement can be received while waiting
        self.writer
            .shared
            .publish(&publish, Unavailable::Fail)
            .await
    }

    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.writer.subscribe(filters).await
    }

    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        F: Send,
        S: Borrow<str>,
    {
        self.writer.unsubscribe(filters).await
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.writer.ack(ack).await
    }

    async fn disconnect(&self) -> Result<(), Error> {
        self.writer.disconnect().await
    }
}

impl<T> Receiver for Client<T>
where
    T: AsyncStore,
{
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader.recv().await
    }
}

/// Writer half of an MQTT connection.
///
/// It can be cloned to send packets from many tasks.
#[derive(Debug)]
pub struct WriterHalf<T: AsyncStore = MemoryStore> {
    shared: Arc<Shared<T>>,
}

impl<T> WriterHalf<T>
where
    T: AsyncStore,
{
    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Client::into_store`].
    pub async fn into_store(self) -> Option<T> {
        match Arc::into_inner(self.shared) {
            Some(shared) => Some(shared.into_store().await),
            None => None,
        }
    }
}

impl<T: AsyncStore> Clone for WriterHalf<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Sender for WriterHalf<T>
where
    T: AsyncStore,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.with(|output| output.client.reserve_pkid())
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.with(|output| output.client.release_pkid(pkid))
    }

    /// Sends a PUBLISH packet
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all, fields(payload_bytes = publish.payload_len())))]
    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        self.shared.publish(&publish, Unavailable::Wait).await
    }

    /// Subscribes to one or more topic
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        let pkid = self
            .shared
            .send(|client| client.poll_subscribe(filters))
            .await?;

        debug!("SUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    /// Unsubscribe to one or more topics
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        F: Send,
        S: Borrow<str>,
    {
        // The identifier is assigned when it's added to the buffer
        let mut packet = UnsubscribeBuilder::new(NonZero::<u16>::MIN, filters);

        let pkid = self
            .shared
            .send(|client| client.poll_unsubscribe(&mut packet))
            .await?;

        debug!("UNSUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    /// Acknowledges the last PUBLISH received.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.shared
            .send(|client| client.poll_ack(ack).map_ok(|position| ((), position)))
            .await?;

        debug!("PUBLISH acknowledged: {}", ack);

        Ok(())
    }

    /// Sends the DISCONNECT and closes the Network Connection [MQTT-3.14.4-1].
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn disconnect(&self) -> Result<(), Error> {
        self.shared.disconnect().await
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<T: AsyncStore = MemoryStore> {
    /// The current socket, replaced only by the reader. It's empty until the first connection.
    stream: Option<Arc<Stream>>,
    buf: FrameBuffer<Box<[u8]>>,
    /// Wakes up the reader when a PINGREQ could be needed, it's created by the first connection.
    timer: Option<Pin<Box<Sleep>>>,
    config: Arc<Config>,
    tls: TlsChosen,
    shared: Arc<Shared<T>>,
}

impl<T: AsyncStore> Drop for ReaderHalf<T> {
    fn drop(&mut self) {
        // No acknowledgement can be received, and the client can't reconnect
        self.shared.drop_reader();
    }
}

/// Reason the reader was woken up.
enum Event {
    /// The state changed, or a PINGREQ could be needed.
    Changed,
    Deadline,
    Writable(std::io::Result<()>),
    Readable(std::io::Result<()>),
}

impl<T> ReaderHalf<T>
where
    T: AsyncStore,
{
    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Client::into_store`].
    pub async fn into_store(self) -> Option<T> {
        let shared = Arc::clone(&self.shared);
        drop(self);

        match Arc::into_inner(shared) {
            Some(shared) => Some(shared.into_store().await),
            None => None,
        }
    }

    /// Checks if the Server answered after the deadline, otherwise the connection is dead.
    fn handle_deadline(&mut self) -> Result<(), Error> {
        // The answer could be in the socket, if the application didn't call `recv` for a while
        self.try_read()?;

        // Only the reader starts to wait again, so it's the same deadline if it's still there
        if self
            .shared
            .with(|output| output.client.deadline())
            .is_some()
        {
            return Err(Error::new(
                ErrorKind::StdIo(std::io::ErrorKind::TimedOut),
                "the server didn't answer the PINGREQ",
            ));
        }

        Ok(())
    }

    /// Reads until the packet in the buffer is complete.
    ///
    /// It's cancel safe, there is no await between reading some bytes and storing them, or after the
    /// packet is complete. It never
    /// waits only for the socket to be writable, since the Server could be waiting for the Client to
    /// read.
    async fn read_frame(&mut self, epoch: u64) -> Result<(), Error> {
        // The response to a packet needs some space. It's checked only once and before the packet is
        // complete, otherwise it would be lost if the future is dropped while waiting.
        let mut has_space = false;

        loop {
            let ((can_read, next_tick, deadline), full) = self.shared.push(|output| {
                let client = &mut output.client;

                client.check_open(epoch)?;
                client.tick(Instant::now())?;

                Ok((client.can_read(), client.next_tick(), client.deadline()))
            })?;
            let mut full = full?;

            has_space |= can_read;

            if has_space && self.buf.unfilled()?.is_none() {
                return Ok(());
            }

            let stream = Arc::clone(self.stream.as_ref().ok_or_else(closed_error)?);

            // With TLS the socket could have to write also without a packet
            if full.is_none() && stream.has_pending() {
                full = Some(Arc::clone(&stream));
            }

            let interest = Interest {
                epoch,
                output: full.is_none(),
                space: !can_read,
            };

            // The timer is checked before the socket, so the ping is sent even if there is always
            // data to read. The deadline is after it, since any data is an answer.
            let event = tokio::select! {
                biased;

                () = self.shared.changed(interest) => Event::Changed,
                () = tick(&mut self.timer, next_tick) => Event::Changed,
                res = writable(full.as_deref()) => Event::Writable(res),
                res = stream.readable(), if can_read => Event::Readable(res),
                () = wait_until(deadline) => Event::Deadline,
            };

            match event {
                Event::Changed => {}
                Event::Deadline => {
                    self.handle_deadline()?;
                    // The packet could be complete
                    has_space = true;
                }
                Event::Writable(res) => {
                    res.map_err(|error| Error::from_io(&error, "while waiting to write"))?;

                    self.shared.flush(&stream, epoch)?;
                }
                Event::Readable(res) => {
                    res.map_err(|error| Error::from_io(&error, "while waiting to read"))?;

                    self.try_read()?;
                }
            }
        }
    }

    /// Reads the bytes available for the current packet, without waiting.
    fn try_read(&mut self) -> Result<(), Error> {
        let stream = self.stream.as_ref().ok_or_else(closed_error)?;
        let mut received = false;

        while let Some(space) = self.buf.unfilled()? {
            match stream.try_read(space) {
                Ok(0) => {
                    return Err(Error::new(
                        ErrorKind::StdIo(std::io::ErrorKind::UnexpectedEof),
                        "while reading",
                    ));
                }
                Ok(read) => {
                    self.buf.advance(read);
                    received = true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::from_io(&error, "while reading")),
            }
        }

        if received {
            self.shared.with(|output| output.client.progress());
        }

        Ok(())
    }

    /// Sends the CONNECT and waits for the CONNACK, then starts to send the packets stored.
    ///
    /// The connection is lost if it fails, or if the future is dropped.
    async fn handshake(
        &mut self,
        connect: &ConnectBuilder<'_>,
        position: Position,
    ) -> Result<ConnAck, Error> {
        let shared = Arc::clone(&self.shared);
        // Closes the connection for every return, except when it's accepted
        let guard = LoseGuard::new(&shared, position.epoch());

        trace!("sending CONNECT packet");

        shared.written(position).await?;

        trace!("waiting for CONNACK packet");

        self.read_frame(position.epoch()).await?;

        let connack = *ConnAck::consume(self.buf.packet()?)?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            return Ok(connack);
        }

        shared.reset(connect, &connack).await?;

        // Starts to send the packets stored, without waiting for all of them. The error of the write is
        // returned by the next call.
        let ((), _) = shared.push(|output| {
            output
                .client
                .finish_connect(position.epoch(), connect, &connack, Instant::now())
        })?;

        guard.disarm();

        Ok(connack)
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    async fn read_next(&mut self, epoch: u64) -> Result<(), Error> {
        loop {
            // The one delivered by the last call, it does nothing if the call was dropped while reading
            self.buf.consume();

            self.read_frame(epoch).await?;

            // Nothing is awaited while the packet is complete, so it's handled only once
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

/// Waits for the next tick, forever if the keep alive is disabled.
async fn tick(timer: &mut Option<Pin<Box<Sleep>>>, next: Option<Instant>) {
    let Some(next) = next else {
        return std::future::pending().await;
    };

    let timer = timer.get_or_insert_with(|| Box::pin(tokio::time::sleep_until(next)));
    if timer.deadline() != next {
        timer.as_mut().reset(next);
    }

    timer.await;
}

/// Waits until the deadline, forever if there is none.
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl<T> ReaderHalf<T>
where
    T: AsyncStore,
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
    /// If the Server has the session, the PUBLISH and PUBREL packets not acknowledged are sent again, see
    /// [`ClientBuilder::store`]. They are written by the next calls to [`Receiver::recv`], or before
    /// the next packet sent.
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
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before it completes the connection is closed, and this method can be
    /// called again.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn connect(&mut self, broker: &BrokerUrl) -> Result<ConnAck, Error> {
        self.shared.state().ensure_can_connect()?;

        let transport = self.tls.transport(broker)?;
        let config = Arc::clone(&self.config);
        let Config { settings, timeout } = &*config;

        // The rest was validated when the client was created
        let connect = settings.packet()?;
        self.shared
            .with(|output| output.client.check_connect(&connect))?;

        settings.warn_unused_credentials(broker);

        let connector = Connector {
            timeout: *timeout,
            transport: &transport,
        };
        let stream = tokio::select! {
            biased;

            () = self.shared.disconnected() => return Err(closed_error()),
            res = connector.connect(broker) => Arc::new(res?),
        };

        let position = self.shared.start_connect(&stream, &connect).await?;

        self.stream = Some(stream);
        self.buf.reset();

        match tokio::time::timeout(*timeout, self.handshake(&connect, position)).await {
            Ok(res) => res,
            Err(elapsed) => Err(Error::from_io(
                &elapsed.into(),
                "while waiting for the CONNACK",
            )),
        }
    }
}

impl<T> Receiver for ReaderHalf<T>
where
    T: AsyncStore,
{
    /// Receives from the socket.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        // Only the reader starts a new connection
        let epoch = self.shared.with(|output| {
            output.client.start_recv()?;

            Ok::<_, Error>(output.client.status().epoch())
        })?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        if let Err(err) = self.read_next(epoch).await {
            let err = self.shared.fail(epoch, err);
            warn!("closing the connection on error: {}", err);

            return Err(err);
        }

        let pkt = Packet::consume(self.buf.packet()?)?;

        info!("packet received: {}", pkt);

        Ok(pkt)
    }
}
