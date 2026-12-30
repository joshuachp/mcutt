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
use std::future::Future;
use std::num::NonZero;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, Interval, MissedTickBehavior};

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_core::logging::{debug, info, trace, warn};
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::PublishAck;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::subscribe::Subscribe;
use mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::frame::{Frame, FrameBuffer};
use mcutt_session::{AllocSession as Session, Liveness, Transport, closed_error};
use mcutt_store::Store;

use self::builder::Config;
use self::shared::{LoseGuard, Output, Shared};
use self::stream::Stream;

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
mod shared;
mod stream;

/// Bytes of the responses waiting to be written over which no other packet is read.
///
/// It limits the responses stored for a Server that sends packets, but doesn't read them. It can be
/// exceeded by the responses to the packets that are already in the read buffer.
const MAX_RESPONSES: usize = 64 * 1024;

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
///
/// # Cancel safety
///
/// If one of the futures is dropped before it completes, the packet could be sent or not. For a
/// PUBLISH with QoS 1 or 2, calling [`Sender::publish`] again with the same packet identifier
/// without the DUP flag sends it only if it was not, otherwise it's an error. It's
/// never sent partially: the bytes left are written by the next packet sent or by
/// [`Receiver::recv`]. A `recv` that was already waiting writes them when it's woken up, for example
/// by the keep alive. Dropping [`Sender::disconnect`] can also close the connection.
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
    /// [`WriterHalf`] waits for the next PUBACK or PUBCOMP, in the order of the calls. If
    /// many can be sent at the same time, the order is guaranteed only for the ones of the same task. They are
    /// received by [`Receiver::recv`], so it must be called from another task, or polled concurrently. It's an error if the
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
    fn publish(
        &self,
        publish: PublishBuilder<'_>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
    fn subscribe(
        &self,
        filters: &[SubscribeFilter<'_>],
    ) -> impl Future<Output = Result<NonZero<u16>, Error>> + Send;

    /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
    fn unsubscribe<F, S>(
        &self,
        filters: F,
    ) -> impl Future<Output = Result<NonZero<u16>, Error>> + Send
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        F: Send,
        S: Borrow<str>;

    /// Acknowledges the last PUBLISH with QoS 1 or 2 returned by [`Receiver::recv`].
    ///
    /// The Client MUST acknowledge every PUBLISH it receives, even if it doesn't process it
    /// [MQTT-4.5.0-2]. A PUBLISH must be acknowledged before receiving the next packet, so the
    /// acknowledgements are sent in the order the PUBLISH packets were received [MQTT-4.6.0-2]
    /// [MQTT-4.6.0-3].
    ///
    /// Use [`Publish::ack`](mcutt_packets::v3::publish::Publish::ack) to create the acknowledgement. It's an error if it doesn't match the
    /// PUBLISH waiting for one.
    ///
    /// If the future is dropped, [`Receiver::recv`] returns an error only if the acknowledgement
    /// still has to be sent.
    fn ack(&self, ack: PublishAck) -> impl Future<Output = Result<(), Error>> + Send;

    /// Sends a DISCONNECT packet.
    ///
    /// The Network Connection is closed after the packet is sent, or if the future is dropped
    /// while sending it. The client can't reconnect after it.
    ///
    /// If the connection is lost nothing is sent, but a [`ReaderHalf::connect`] in progress or
    /// called later fails with [`ErrorKind::Closed`].
    fn disconnect(&self) -> impl Future<Output = Result<(), Error>> + Send;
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
    ///
    /// It must be polled for the Client to send the PINGREQ packets for the keep alive.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe. If the future is dropped before it completes, no packet is lost
    /// and the next call continues to read from the same point.
    fn recv(&mut self) -> impl Future<Output = Result<Packet<'_>, Error>> + Send;
}

/// Opens the socket, trying the addresses in order.
async fn connect_socket(
    addr: (&str, u16),
    timeout: Duration,
    transport: &Transport,
) -> Result<Stream, Error> {
    let addrs = tokio::net::lookup_host(addr)
        .await
        .map_err(|error| Error::from_io(&error, "while resolving the address"))?;

    let mut last_error = Error::new(ErrorKind::Invalid, "socket addrs");

    for addr in addrs {
        let res = match tokio::time::timeout(timeout, Stream::connect(addr, transport)).await {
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

/// The MQTT client, for both reading and writing.
///
/// Create it with [`Client::builder`], then open the Network Connection with [`Client::connect`]. It's
/// closed when the client is dropped.
///
/// The [`Store`] keeps the packets sent until they are acknowledged.
#[derive(Debug)]
pub struct Client<T = MemoryStore> {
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
    T: Store,
{
    /// Creates a client that is not connected.
    fn create(config: Config, tls: TlsChosen, options: Options, store: T) -> Result<Self, Error> {
        let buf = FrameBuffer::with_capacity(options.get_max_receive_size())
            .ok_or(Error::new(ErrorKind::Invalid, "max receive size"))?;

        let session = Session::new(store);
        let inflight = session.in_flight()?;

        let (alive, rx) = watch::channel(());
        let shared = Arc::new(Shared::new(session, options, rx));
        shared.check_connect(&config.settings.packet()?)?;

        Ok(Self {
            reader: ReaderHalf {
                stream: None,
                buf,
                keep_alive: None,
                over_limit: inflight - shared.inflight.forget_permits(inflight),
                config: Arc::new(config),
                tls,
                _alive: alive,
                shared: Arc::clone(&shared),
            },
            writer: WriterHalf { shared },
        })
    }
}

impl<T> Client<T>
where
    T: Store + Send,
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
    #[must_use]
    pub fn into_store(self) -> T {
        let Self { reader, writer } = self;
        drop(reader);

        writer
            .into_store()
            .expect("the state is shared only between the two halves")
    }
}

impl<T> Sender for Client<T>
where
    T: Store + Send,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.writer.reserve_pkid()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.writer.release_pkid(pkid)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        // The reader is borrowed too, so no acknowledgement can be received while waiting
        self.writer.shared.publish(&publish).await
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
    T: Store + Send,
{
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader.recv().await
    }
}

/// Writer half of an MQTT connection.
///
/// It can be cloned to send packets from many tasks.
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
    T: Store + Send,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.output()?.session.reserve()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.output()?.session.release(pkid)
    }

    /// Sends a PUBLISH packet
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all, fields(payload_bytes = publish.payload_len())))]
    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        self.shared.publish_wait(&publish).await
    }

    /// Subscribes to one or more topic
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        let pkid = self
            .shared
            .send(|Output { queue, session, .. }| {
                session.subscribe(|pkid| {
                    let packet = SubscribeBuilder::new(pkid, filters);
                    self.shared
                        .options
                        .check_send_size::<Subscribe, _>(&packet)?;

                    queue.push::<Subscribe, _>(&packet)
                })
            })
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
        let pkid = self
            .shared
            .send(|Output { queue, session, .. }| {
                session.unsubscribe(|pkid| {
                    let packet = UnsubscribeBuilder::new(pkid, filters);
                    self.shared
                        .options
                        .check_send_size::<Unsubscribe, _>(&packet)?;

                    queue.push::<Unsubscribe, _>(&packet)
                })
            })
            .await?;

        debug!("UNSUBSCRIBE packet sent with pkid {}", pkid);

        Ok(pkid)
    }

    /// Acknowledges the last PUBLISH received.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.shared
            .send(|output| {
                let queue = &mut output.queue;

                output
                    .session
                    .ack(ack, || queue.push::<PublishAck, _>(&ack))
            })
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
pub struct ReaderHalf<T = MemoryStore> {
    /// The current socket, replaced only by the reader. It's empty until the first connection.
    stream: Option<Arc<Stream>>,
    buf: FrameBuffer<Box<[u8]>>,
    /// Ticks when a PINGREQ could be needed, see [`Liveness::interval`].
    ///
    /// It's [`None`] before the CONNACK, or if the keep alive is disabled.
    keep_alive: Option<Interval>,
    /// PUBLISH in flight over [`Options::max_inflight`], they were in the store when it was created.
    over_limit: usize,
    config: Arc<Config>,
    tls: TlsChosen,
    /// Dropped with the reader, to stop the PUBLISH waiting for an acknowledgement.
    _alive: watch::Sender<()>,
    shared: Arc<Shared<T>>,
}

/// Reason the reader was woken up.
enum Event {
    Tick,
    Deadline,
    Writable(std::io::Result<()>),
    Readable(std::io::Result<()>),
}

impl<T> ReaderHalf<T>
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

    /// Checks if the Server answered after the deadline, otherwise the connection is dead.
    fn handle_deadline(&mut self) -> Result<(), Error> {
        // The answer could be in the socket, if the application didn't call `recv` for a while
        self.try_read()?;

        // Only the reader starts to wait again, so it's the same deadline if it's still there
        if self.shared.output()?.deadline().is_some() {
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
    async fn read_frame(&mut self) -> Result<(), Error> {
        // Only the reader starts a new connection
        let epoch = self.shared.status().epoch();

        // The next packet could already be in the buffer, and the loop would never check the timer
        if ticked(&mut self.keep_alive).await {
            self.shared.push(Output::tick)?;
        }

        while self.buf.unfilled()?.is_some() {
            let (written, responses, deadline) = {
                let output = self.shared.output()?;

                (
                    output.is_written(),
                    output.queue.responses(),
                    output.deadline(),
                )
            };

            let stream = self.stream.as_ref().ok_or_else(closed_error)?;

            // The timer is checked before the socket, so the ping is sent even if there is always
            // data to read. The deadline is after it, since any data is an answer.
            let event = tokio::select! {
                biased;

                () = self.shared.closed(epoch) => return Err(closed_error()),
                () = tick(&mut self.keep_alive) => Event::Tick,
                res = stream.writable(), if !written => Event::Writable(res),
                res = stream.readable(), if responses < MAX_RESPONSES => {
                    Event::Readable(res)
                }
                () = wait_until(deadline) => Event::Deadline,
            };

            match event {
                Event::Tick => self.shared.push(Output::tick)?,
                Event::Deadline => self.handle_deadline()?,
                Event::Writable(res) => {
                    res.map_err(|error| Error::from_io(&error, "while waiting to write"))?;

                    self.shared.try_write()?;
                }
                Event::Readable(res) => {
                    res.map_err(|error| Error::from_io(&error, "while waiting to read"))?;

                    self.try_read()?;
                }
            }
        }

        Ok(())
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
            self.shared.output()?.progress();
        }

        Ok(())
    }

    /// Sends the CONNECT and waits for the CONNACK, then starts to send the packets stored.
    ///
    /// The connection is lost if it fails, or if the future is dropped.
    async fn handshake(
        &mut self,
        connect: &ConnectBuilder<'_>,
        epoch: u64,
    ) -> Result<ConnAck, Error> {
        let shared = Arc::clone(&self.shared);
        // Closes the connection for every return, except when it's accepted
        let guard = LoseGuard::new(&shared, epoch);

        trace!("sending CONNECT packet");

        shared.drain(epoch).await?;

        trace!("waiting for CONNACK packet");

        self.read_frame().await?;

        let connack = *ConnAck::consume(self.buf.packet()?)?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            return Ok(connack);
        }

        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        let liveness = Liveness::new(connect.get_keepalive());
        self.keep_alive = liveness.as_ref().map(|liveness| {
            let period = liveness.interval();
            let mut interval = tokio::time::interval_at(Instant::now() + period, period);
            // Only one PINGREQ is needed if the application didn't call `recv` for a while
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

            interval
        });

        // Starts to send the packets stored, without waiting for all of them
        let discarded = shared.finish_connect(epoch, connect, &connack, liveness)?;
        self.free_slots(discarded);

        guard.disarm();

        Ok(connack)
    }

    /// Frees the slots of the PUBLISH that are not in flight anymore.
    fn free_slots(&mut self, slots: usize) {
        let over_limit = self.over_limit.min(slots);
        self.over_limit -= over_limit;

        self.shared.inflight.add_permits(slots - over_limit);
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    async fn read_next(&mut self) -> Result<(), Error> {
        loop {
            // The one delivered by the last call, it does nothing if the call was dropped while reading
            self.buf.consume();

            self.read_frame().await?;

            // Nothing is awaited while the packet is complete, so it's handled only once
            let bytes = match self.buf.frame() {
                Frame::Packet(bytes) => bytes,
                Frame::Skipped(publish) => {
                    self.shared.push(|output| {
                        let response = output.session.skip(&publish)?;

                        output.respond(response)
                    })?;

                    continue;
                }
            };

            let packet = Packet::consume(bytes)?;

            let handled = {
                let mut output = self.shared.output()?;
                let handled = output.session.handle(&packet)?;

                output.respond(handled.response).map(|()| handled)?
            };

            // The session is already updated, so the packet must be delivered even if the connection
            // is lost. The next call returns the error.
            let written = self.shared.try_write();

            if handled.freed {
                self.free_slots(1);
            }

            if handled.deliver {
                return Ok(());
            }

            written?;
        }
    }
}

/// Returns whether the timer ticked, it never waits.
async fn ticked(interval: &mut Option<Interval>) -> bool {
    std::future::poll_fn(|cx| {
        Poll::Ready(
            interval
                .as_mut()
                .is_some_and(|interval| interval.poll_tick(cx).is_ready()),
        )
    })
    .await
}

/// Waits for the next tick, forever if the keep alive is disabled.
async fn tick(interval: &mut Option<Interval>) {
    match interval {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending().await,
    }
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
    T: Store + Send,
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
    /// Without a clean session, the PUBLISH and PUBREL packets not acknowledged are sent again, see
    /// [`ClientBuilder::store`]. They are written by the next calls to [`Receiver::recv`], or before
    /// the next packet sent. With a clean session they are discarded [MQTT-3.1.2-6]. The PUBLISH
    /// packets stored while the connection was lost are always sent, after the other ones.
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
        self.shared.output()?.session.check_session(&connect)?;

        settings.warn_unused_credentials(broker);

        let stream = tokio::select! {
            biased;

            () = self.shared.disconnected() => return Err(closed_error()),
            res = connect_socket(broker.addr(), *timeout, &transport) => Arc::new(res?),
        };

        let epoch = self.shared.start_connect(Arc::clone(&stream), &connect)?;

        self.stream = Some(stream);
        self.buf.reset();
        self.keep_alive = None;

        match tokio::time::timeout(*timeout, self.handshake(&connect, epoch)).await {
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
    T: Store + Send,
{
    /// Receives from the socket.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.shared.state().ensure_connected()?;
        self.shared.output()?.session.start_recv()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        if let Err(err) = self.read_next().await {
            warn!("closing the connection on error: {}", err);

            self.shared.lose(self.shared.status().epoch());

            return Err(err);
        }

        let pkt = Packet::consume(self.buf.packet()?)?;

        info!("packet received: {}", pkt);

        Ok(pkt)
    }
}
