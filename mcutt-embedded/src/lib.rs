//! Async client for embedded systems, that never allocates.
//!
//! It works on any executor and any network stack, with [`embassy_time`] for the timers. The
//! [`Connector`] opens the Network Connection. The ones for [embassy-net](https://docs.rs/embassy-net)
//! and [embedded-tls](https://docs.rs/embedded-tls) are enabled by the features.
//!
//! The [`Client`] is created by a [builder](Client::builder), and has all the buffers. The
//! [`Connection`] borrows it until the connection is lost.
//!
//! # The tasks of the application
//!
//! No task is needed only for the client: the socket is read by [`Receiver::recv`] and written by the
//! methods of the [`Sender`]. The PINGREQ for the keep alive are sent, and a dead connection is
//! detected, only while [`Receiver::recv`] is polled. So the application must always call it, also if
//! it only sends messages.
//!
//! With a single loop, a message can be sent only when nothing is being received:
//!
//! ```no_run
//! use embassy_futures::select::{Either, select};
//! use embassy_sync::blocking_mutex::raw::NoopRawMutex;
//! use embassy_sync::channel::Channel;
//! use embassy_time::{Duration, Timer};
//! use mcutt_embedded::mcutt_packets::v3::packet::Packet;
//! use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
//! use mcutt_embedded::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
//! use mcutt_embedded::mcutt_packets::v3::subscribe::topic::RequestedQos;
//! # use mcutt_embedded::mcutt_core;
//! use mcutt_embedded::{Client, Connector, HeaplessStore, Receiver, Sender};
//! # use mcutt_embedded::{embassy_futures, embassy_sync, embassy_time};
//!
//! async fn mqtt(
//!     mut connector: impl Connector,
//!     // Filled by the other tasks
//!     temperatures: &Channel<NoopRawMutex, [u8; 4], 4>,
//! ) -> Result<(), mcutt_core::bytes::Error> {
//!     let mut client = Client::builder("client-id")
//!         .store(HeaplessStore::<8, 64, 512, 8>::new())
//!         .build::<NoopRawMutex, 1024, 1024>()?;
//!
//!     loop {
//!         if let Ok(mut connection) = client.connect(&mut connector).await {
//!             let filters = [SubscribeFilter {
//!                 topic: "commands",
//!                 qos: RequestedQos::AtLeastOnce,
//!             }];
//!             if !connection.connack().session_present() {
//!                 // The error is returned again by `recv`
//!                 let _ = connection.subscribe(&filters).await;
//!             }
//!
//!             loop {
//!                 match select(connection.recv(), temperatures.receive()).await {
//!                     Either::First(Ok(Packet::Publish(publish))) => {
//!                         // Process the message, then acknowledge it
//!                         if let Some(ack) = publish.ack() {
//!                             let _ = connection.ack(ack).await;
//!                         }
//!                     }
//!                     Either::First(Ok(_)) => {}
//!                     // The connection is lost
//!                     Either::First(Err(_)) => break,
//!                     Either::Second(value) => {
//!                         let publish = PublishBuilder::new("temperature", &value);
//!                         let _ = connection.publish(publish).await;
//!                     }
//!                 }
//!             }
//!         }
//!
//!         // Or use `Backoff::with_rng`, with the hardware random number generator or a `SmallRng`
//!         // seeded from it
//!         Timer::after(Duration::from_secs(5)).await;
//!     }
//! }
//! ```
//!
//! To receive also while a message is being sent, use the two halves of a [`Duplex`]. They are for two
//! futures of the same task:
//!
//! ```no_run
//! use embassy_futures::select::select;
//! # use embassy_sync::blocking_mutex::raw::NoopRawMutex;
//! # use embassy_sync::channel::Channel;
//! # use embassy_time::{Duration, Timer};
//! use mcutt_embedded::Error;
//! # use mcutt_embedded::mcutt_packets::v3::packet::Packet;
//! # use mcutt_embedded::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
//! # use mcutt_embedded::{Client, Connector, HeaplessStore, Receiver, Sender, mcutt_core};
//! # use mcutt_embedded::{embassy_futures, embassy_sync, embassy_time};
//!
//! async fn receive(reader: &mut impl Receiver, writer: &impl Sender) -> Result<(), Error> {
//!     loop {
//!         if let Packet::Publish(publish) = reader.recv().await? {
//!             // Process the message, then acknowledge it
//!             if let Some(ack) = publish.ack() {
//!                 writer.ack(ack).await?;
//!             }
//!         }
//!     }
//! }
//!
//! async fn send(
//!     writer: &impl Sender,
//!     temperatures: &Channel<NoopRawMutex, [u8; 4], 4>,
//! ) -> Result<(), Error> {
//!     loop {
//!         let value = temperatures.receive().await;
//!         // Waits if there are too many messages not acknowledged
//!         let pkid = writer.wait_pkid().await?;
//!         let qos = PublishQos::AtLeastOnce { pkid, dup: false };
//!         writer.publish(PublishBuilder::new("temperature", &value).qos(qos)).await?;
//!     }
//! }
//!
//! # async fn mqtt(
//! #     mut connector: impl Connector,
//! #     temperatures: &Channel<NoopRawMutex, [u8; 4], 4>,
//! # ) -> Result<(), mcutt_core::bytes::Error> {
//! #     let mut client = Client::builder("client-id")
//! #         .store(HeaplessStore::<8, 64, 512, 8>::new())
//! #         .build::<NoopRawMutex, 1024, 1024>()?;
//! loop {
//!     if let Ok(mut connection) = client.connect(&mut connector).await {
//!         let mut duplex = connection.duplex();
//!         let (mut reader, writer) = duplex.split();
//!
//!         // Until the connection is lost
//!         select(receive(&mut reader, &writer), send(&writer, temperatures)).await;
//!     }
//!
//!     Timer::after(Duration::from_secs(5)).await;
//! }
//! # }
//! ```
//!
//! The connection borrows the [`Connector`] and the [`Client`], so the halves can't be moved to
//! different tasks of the `embassy-executor` and still connect again: the tasks need a `'static` borrow,
//! that can be taken only once. Use a channel to send messages from the other tasks.
//!
//! # Memory
//!
//! All the sizes are part of the types, see [`ClientBuilder::build`] and [`HeaplessStore`]. When there
//! is no more space the operation is an error:
//!
//! - [`Sender::reserve_pkid`] when all the slots of the store are in use. Also a SUBSCRIBE and an
//!   UNSUBSCRIBE use one, until they are acknowledged. Use [`Sender::wait_pkid`] to wait for a free one.
//! - [`Sender::publish`] for a message that is too big for the store or to be sent. The error is
//!   [`ErrorKind::PacketTooBig`], and the identifier is still reserved.
//! - [`Sender::ack`] when there are too many PUBLISH received with QoS 2 and not released by the
//!   Server. The connection is lost, and the Server releases them on the next one.
//!
//! The [`Client`] is big, it can be stored in a `static` with a crate like `static_cell` to not use
//! the stack of the task.
//!
//! # Feature flags
//!
//! - `embassy-net`: Enables the `TcpConnector`, for the TCP sockets of embassy-net.
//! - `embedded-tls`: Enables the `TlsConnector`, for TLS over the `TcpConnector`.
//! - `log`: Logs with [log](https://docs.rs/log).
//! - `defmt`: Logs with [defmt](https://docs.rs/defmt), and implements its `Format` for the types. It
//!   also enables the one of embassy-net and embedded-tls, if they are used.
//!
//! Only one crate is used to log, `log` if both are enabled.

#![no_std]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]

use core::borrow::Borrow;
use core::future::pending;
use core::num::NonZero;

use embassy_futures::select::{Either5, select5};
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{Read, Write};
use heapless::Deque;
use mcutt_core::bytes::{Decode, Encode, ErrorKind, Sink};
use mcutt_core::logging::{debug, warn};
use mcutt_packets::v3::connect::Connect;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, PublishAck};
use mcutt_packets::v3::subscribe::Subscribe;
use mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::Options;
use mcutt_session::frame::{Frame, FrameBuffer};
use mcutt_store::{EntryRef, Store};

use self::builder::Config;
use self::macros::impl_debug;
use self::shared::{LoseGuard, Output, OutputMutex, Shared, TxBuffer};

pub use self::builder::ClientBuilder;
pub use self::connector::{Connector, Split};
pub use self::error::{ConnectError, Error};
#[cfg(feature = "embassy-net")]
pub use self::net::{TcpConnection, TcpConnector, TcpError, TcpReader, TcpWriter};
#[cfg(feature = "embedded-tls")]
pub use self::tls::{
    TlsBuffers, TlsConnection, TlsConnector, TlsError, TlsReader, TlsSocket, TlsWriter,
};
pub use embassy_futures;
#[cfg(feature = "embassy-net")]
pub use embassy_net;
pub use embassy_sync;
pub use embassy_time;
pub use embedded_io_async;
#[cfg(feature = "embedded-tls")]
pub use embedded_tls;
pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_session::rand;
pub use mcutt_session::{Backoff, NeedsStore, Percentage, PkidQueue};
pub use mcutt_store;
pub use mcutt_store::HeaplessStore;

mod builder;
mod connector;
mod error;
mod macros;
#[cfg(feature = "embassy-net")]
mod net;
mod shared;
#[cfg(feature = "embedded-tls")]
mod tls;

/// [`Store`] with a fixed size.
pub trait BoundedStore: Store {
    /// Packet identifiers that can be in use at the same time.
    const SLOTS: u16;

    /// Longest client id that can be stored, in bytes.
    ///
    /// It's not stored with a clean session.
    const MAX_CLIENT_ID: usize;

    /// Queue with space for all the packet identifiers.
    type Queue: PkidQueue;
}

/// To use a store that is in a `static`.
impl<S> BoundedStore for &mut S
where
    S: BoundedStore,
{
    const SLOTS: u16 = S::SLOTS;

    const MAX_CLIENT_ID: usize = S::MAX_CLIENT_ID;

    type Queue = S::Queue;
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize>
    BoundedStore for HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    #[expect(
        clippy::cast_possible_truncation,
        reason = "checked when the store is created"
    )]
    const SLOTS: u16 = SLOTS as u16;

    const MAX_CLIENT_ID: usize = Self::MAX_CLIENT_ID;

    type Queue = Deque<NonZero<u16>, SLOTS>;
}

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
/// again automatically on the next connection.
///
/// # Lost connection
///
/// The connection is lost when [`Receiver::recv`] fails, or if a packet can't be written. A PUBLISH
/// with QoS 1 or 2 is then stored and sent on the next connection, see also [`Client::queue`]. The
/// other packets can't be sent, it's an error with [`ErrorKind::Closed`].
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
/// without the DUP flag sends it only if it was not, otherwise it's an error. It's never sent
/// partially: the bytes left are written by the next packet sent or by [`Receiver::recv`]. Dropping
/// [`Sender::disconnect`] can also close the connection.
#[expect(
    async_fn_in_trait,
    reason = "the futures don't have to be Send on an embedded executor"
)]
pub trait Sender {
    /// Reserves a packet identifier for a PUBLISH with QoS 1 or 2.
    ///
    /// It's in use until the PUBLISH is acknowledged, or [`Sender::release_pkid`] is called. It's an
    /// error if the store is full.
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error>;

    /// Reserves a packet identifier like [`Sender::reserve_pkid`], waiting for a free one if the store is
    /// full.
    ///
    /// The identifiers in use are released by [`Receiver::recv`], so it must be polled at the same time.
    /// The [`Connection`] can't receive while it's waiting, so it returns the error immediately. It's the
    /// same if the connection is lost.
    ///
    /// No identifier is reserved if the future is dropped before it completes.
    async fn wait_pkid(&self) -> Result<NonZero<u16>, Error>;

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
    /// If there are already [`ClientBuilder::max_inflight`] PUBLISH with QoS 1 or 2 not acknowledged,
    /// the [`WriterHalf`] waits for the next PUBACK or PUBCOMP. They are received by
    /// [`Receiver::recv`], so it must be polled at the same time, or it waits forever. If many are
    /// waiting, the order is guaranteed only for the calls that are one after the other.
    ///
    /// The [`Connection`] can't receive while it's sending, so it doesn't wait and returns an error
    /// with [`ErrorKind::MaxInflight`]. Nothing is sent and the identifier is still reserved: call
    /// [`Receiver::recv`] until the next acknowledgement and try again. It's the same if the
    /// connection is lost.
    ///
    /// A packet too big to be sent or stored is an error with [`ErrorKind::PacketTooBig`].
    ///
    /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
    /// flag. It's not needed on a new connection, since the Client already does it.
    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error>;

    /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error>;

    /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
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
    /// PUBLISH waiting for one. The connection is lost if the store has no space for another QoS 2
    /// identifier.
    ///
    /// If the future is dropped, [`Receiver::recv`] returns an error only if the acknowledgement
    /// still has to be sent.
    async fn ack(&self, ack: PublishAck) -> Result<(), Error>;

    /// Sends a DISCONNECT packet.
    ///
    /// No other packet can be sent or received after it, or if the future is dropped while sending it.
    /// The client can't connect again. The [`Connection`] must then be dropped to close the Network
    /// Connection [MQTT-3.14.4-1].
    ///
    /// If the connection is lost nothing is sent.
    async fn disconnect(&self) -> Result<(), Error>;
}

/// Receives packet from the broker.
#[expect(
    async_fn_in_trait,
    reason = "the futures don't have to be Send on an embedded executor"
)]
pub trait Receiver {
    /// Receives and parses a packet.
    ///
    /// A PUBLISH with QoS 1 or 2 must be acknowledged with [`Sender::ack`] before the next call,
    /// otherwise an error is returned. A duplicate PUBLISH with QoS 2 is acknowledged by the Client
    /// and not returned [MQTT-4.3.3-2]. Neither is an acknowledgement that doesn't match a packet
    /// sent.
    ///
    /// On any other error the connection is lost. Drop the [`Connection`] and use [`Client::connect`]
    /// to open a new one.
    ///
    /// If nothing is received for a whole [keep alive](ClientBuilder::keep_alive) after a PINGREQ, the
    /// connection is dead and the error is [`Error::TimedOut`].
    ///
    /// It must be polled for the Client to send the PINGREQ packets for the keep alive.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe. If the future is dropped before it completes, no packet is lost
    /// and the next call continues to read from the same point.
    async fn recv(&mut self) -> Result<Packet<'_>, Error>;
}

/// The MQTT client, with the session and the buffers.
///
/// Create it with [`Client::builder`], then open the Network Connection with [`Client::connect`]. See
/// [`ClientBuilder::build`] for the type parameters.
pub struct Client<'c, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize> {
    config: Config<'c>,
    buf: FrameBuffer<[u8; RX]>,
    tx: TxBuffer<TX>,
    shared: Shared<M, T>,
}

impl Client<'_, embassy_sync::blocking_mutex::raw::NoopRawMutex, HeaplessStore<1, 0, 0, 0>, 0, 0> {
    /// Returns the builder of a client.
    ///
    /// The [store](ClientBuilder::store) must be chosen before building it, the other settings have
    /// a default.
    ///
    /// An empty client id needs a [clean session](ClientBuilder::clean_session).
    pub fn builder(client_id: &str) -> ClientBuilder<'_> {
        ClientBuilder::new(client_id)
    }
}

impl<'c, M, T, const RX: usize, const TX: usize> Client<'c, M, T, RX, TX>
where
    M: RawMutex,
    T: BoundedStore,
{
    /// Creates a client that is not connected.
    fn create(
        config: Config<'c>,
        max_inflight: u16,
        store: T,
    ) -> Result<Self, mcutt_core::bytes::Error> {
        let options = Options::new().max_send_size(TX);
        let buf = FrameBuffer::new([0; RX]).ok_or(mcutt_core::bytes::Error::new(
            ErrorKind::Invalid,
            "max receive size",
        ))?;

        let connect = config.connect;
        options.check_send_size::<Connect, _>(&connect)?;
        Connect::write_sync(&mut Sink, &connect)?;

        // Otherwise it would fail only after the Server accepted the connection
        if !config.connect.is_clean_session() && config.connect.client_id().len() > T::MAX_CLIENT_ID
        {
            return Err(mcutt_core::bytes::Error::new(
                ErrorKind::NotEnoughSpace,
                "client id, for the store",
            ));
        }

        check_stored(&store, &options)?;

        let shared = Shared::new(store, max_inflight, options)?;
        shared.lock(|state| state.session.check_session(&connect))?;

        Ok(Self {
            config,
            buf,
            tx: TxBuffer::new(),
            shared,
        })
    }

    /// Reserves a packet identifier, see [`Sender::reserve_pkid`].
    ///
    /// # Errors
    ///
    /// If the store is full.
    pub fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.reserve_pkid()
    }

    /// Releases a packet identifier, see [`Sender::release_pkid`].
    ///
    /// # Errors
    ///
    /// If it's not reserved, or if the PUBLISH was already sent.
    pub fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.release_pkid(pkid)
    }

    /// Stores a PUBLISH with QoS 1 or 2 while there is no connection.
    ///
    /// It's sent on the next connection, after the ones already sent and not acknowledged. The packet
    /// identifier must be [reserved](Client::reserve_pkid).
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if it has QoS 0 or after a [`Sender::disconnect`], and with
    /// [`ErrorKind::MaxInflight`] if there are already too many not acknowledged. Also if the packet is
    /// not valid or too big. The identifier is still reserved.
    pub fn queue(&self, publish: &PublishBuilder<'_>) -> Result<(), Error> {
        self.shared.queue(publish).map_err(Error::from)
    }

    /// Returns the store with the packets not acknowledged.
    ///
    /// Pass it to [`ClientBuilder::store`] to continue the session with a new client.
    #[must_use]
    pub fn into_store(self) -> T {
        self.shared.into_store()
    }

    /// Connects to the broker, for the first time or after the connection was lost.
    ///
    /// It opens the Network Connection with the connector, sends the CONNECT and waits for the
    /// Server's [`ConnAck`]. It tries only once and it can be called again if it fails, use
    /// [`Backoff`] for the delay between the attempts.
    ///
    /// Without a clean session, the PUBLISH and PUBREL packets not acknowledged are sent again. They
    /// are written by the next calls to [`Receiver::recv`], or before the next packet sent. With a
    /// clean session they are discarded [MQTT-3.1.2-6]. The PUBLISH packets stored while there was no
    /// connection are always sent, after the other ones.
    ///
    /// The SUBSCRIBE and UNSUBSCRIBE packets are never sent again. If the
    /// [`ConnAck::session_present`] is `false` the Server lost the subscriptions, so the application
    /// must subscribe again.
    ///
    /// See [`ClientBuilder::timeout`] for how long it can wait.
    ///
    /// # Errors
    ///
    /// If the connector failed, or the Server refused the connection or didn't answer. With
    /// [`ErrorKind::Closed`] if the client was closed by [`Sender::disconnect`], it can't connect
    /// again.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before it completes the connection is closed, and this method can be
    /// called again.
    pub async fn connect<'a, C>(
        &'a mut self,
        connector: &'a mut C,
    ) -> Result<Connection<'a, C::Conn<'a>, M, T, RX, TX>, ConnectError<C::Error>>
    where
        C: Connector,
    {
        let Self {
            config,
            buf,
            tx,
            shared,
        } = self;
        let shared = &*shared;

        // The previous connection could have not been dropped, but it can't be used anymore
        shared.lose();
        shared.lock(|state| state.state().ensure_can_connect())?;

        // The rest was validated when the client was created
        let connect = config.connect;
        shared.lock(|state| state.session.check_session(&connect))?;

        let mut conn = shared::with_timeout(config.timeout, connector.connect())
            .await
            .map_err(|_| Error::TimedOut)?
            .map_err(ConnectError::Connector)?;

        shared.start_connect()?;
        // Closes the connection for every return, except when it's accepted
        let guard = LoseGuard(shared);

        buf.reset();
        tx.reset();
        tx.push::<Connect, _>(&connect)?;

        let connack = shared::with_timeout(config.timeout, handshake(&mut conn, buf, tx))
            .await
            .map_err(|_| Error::TimedOut)??;

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            return Err(ConnectError::Refused(connack.return_code()));
        }

        shared.finish_connect(&connect, &connack)?;

        debug!("connected to the server");

        Ok(Connection {
            _guard: guard,
            io: Mutex::new(Io { conn, tx }),
            buf,
            connack,
            max_blocked: Duration::try_from(connect.get_keepalive().read())
                .ok()
                .filter(|_| connect.get_keepalive().is_enabled()),
            shared,
        })
    }
}

/// Checks that the packets stored by a previous client can be sent.
///
/// Otherwise every connection would fail.
fn check_stored<T>(store: &T, options: &Options) -> Result<(), mcutt_core::bytes::Error>
where
    T: Store,
{
    store.unacked(|pkid| {
        store.get(pkid, |entry| match entry {
            Some(EntryRef::Queued(publish) | EntryRef::Publish(publish)) => {
                options.check_send_size::<Publish, _>(&publish.builder(pkid, true))
            }
            _ => Ok(()),
        })?
    })
}

/// Sends the CONNECT in the buffer and waits for the CONNACK.
async fn handshake<S, const RX: usize, const TX: usize>(
    conn: &mut S,
    buf: &mut FrameBuffer<[u8; RX]>,
    tx: &mut TxBuffer<TX>,
) -> Result<ConnAck, Error>
where
    S: Split,
{
    let (mut reader, mut writer) = conn.split();

    tx.write_all(&mut writer).await?;

    while let Some(space) = buf.unfilled()? {
        let read = read(&mut reader, space).await?;
        buf.advance(read);
    }

    let connack = *ConnAck::consume(buf.packet()?)?;

    Ok(connack)
}

/// Reads some bytes, it's an error if the connection was closed.
async fn read<R>(reader: &mut R, space: &mut [u8]) -> Result<usize, Error>
where
    R: Read,
{
    match reader.read(space).await {
        Ok(0) => Err(Error::Eof),
        Ok(read) => Ok(read),
        Err(error) => Err(Error::io(&error)),
    }
}

/// Connection and buffer used to write.
struct Io<'a, S, const TX: usize> {
    conn: S,
    tx: &'a mut TxBuffer<TX>,
}

/// Connection accepted by the Server, for both reading and writing.
///
/// It's created by [`Client::connect`]. The Network Connection is closed when it's dropped, without
/// sending the DISCONNECT.
///
/// It can't receive while it's sending. The connection is lost with [`Error::TimedOut`] if the socket is
/// full for a whole [keep alive](ClientBuilder::keep_alive), since the Server could be dead.
///
/// Use [`Connection::duplex`] to send and receive at the same time.
pub struct Connection<'a, S, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize> {
    /// Dropped before the socket is closed.
    _guard: LoseGuard<'a, M, T>,
    /// Locked while a packet is being sent.
    io: Mutex<M, Io<'a, S, TX>>,
    buf: &'a mut FrameBuffer<[u8; RX]>,
    connack: ConnAck,
    /// It's the keep alive, see [`Output`].
    max_blocked: Option<Duration>,
    shared: &'a Shared<M, T>,
}

impl<S, M, T, const RX: usize, const TX: usize> Connection<'_, S, M, T, RX, TX>
where
    S: Split,
    M: RawMutex,
    T: BoundedStore,
{
    /// Returns the answer of the Server to the CONNECT.
    #[must_use]
    pub fn connack(&self) -> &ConnAck {
        &self.connack
    }

    /// Borrows the connection to send and receive at the same time, see [`Duplex::split`].
    pub fn duplex(&mut self) -> Duplex<'_, S::Reader<'_>, S::Writer<'_>, M, T, RX, TX> {
        let Io { conn, tx } = self.io.get_mut();
        let (reader, writer) = conn.split();

        Duplex {
            reader,
            output: Mutex::new(Output::new(writer, tx, None)),
            buf: self.buf,
            shared: self.shared,
        }
    }
}

/// Calls a method of the writer of a [`Connection`].
macro_rules! with_writer {
    ($self:ident, |$writer:ident| $call:expr) => {{
        let io = &mut *$self.io.lock().await;
        let (_reader, writer) = io.conn.split();
        let output = Mutex::new(Output::new(writer, &mut *io.tx, $self.max_blocked));
        let $writer = WriterHalf {
            output: &output,
            shared: $self.shared,
        };

        $call
    }};
}

impl<S, M, T, const RX: usize, const TX: usize> Sender for Connection<'_, S, M, T, RX, TX>
where
    S: Split,
    M: RawMutex,
    T: BoundedStore,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.reserve_pkid()
    }

    async fn wait_pkid(&self) -> Result<NonZero<u16>, Error> {
        // No identifier can be released while waiting
        self.reserve_pkid()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.release_pkid(pkid)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        // The reader is borrowed too, so no acknowledgement can be received while waiting
        with_writer!(self, |writer| writer.send_publish(&publish, false).await)
    }

    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        with_writer!(self, |writer| writer.subscribe(filters).await)
    }

    async fn unsubscribe<F, I>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f I>,
        I: Borrow<str>,
    {
        with_writer!(self, |writer| writer.unsubscribe(filters).await)
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        with_writer!(self, |writer| writer.ack(ack).await)
    }

    async fn disconnect(&self) -> Result<(), Error> {
        with_writer!(self, |writer| writer.disconnect().await)
    }
}

impl<S, M, T, const RX: usize, const TX: usize> Receiver for Connection<'_, S, M, T, RX, TX>
where
    S: Split,
    M: RawMutex,
    T: BoundedStore,
{
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        let Io { conn, tx } = self.io.get_mut();
        let (mut reader, writer) = conn.split();
        let output = Mutex::new(Output::new(writer, tx, None));

        let writer = WriterHalf {
            output: &output,
            shared: self.shared,
        };
        ReaderHalf {
            reader: &mut reader,
            buf: &mut *self.buf,
            writer,
        }
        .receive()
        .await?;

        Ok(Packet::consume(self.buf.packet()?)?)
    }
}

/// Borrow of a [`Connection`] that can send and receive at the same time.
///
/// It has the state shared by the two halves, since also the reader sends some packets. See
/// [`Duplex::split`].
pub struct Duplex<'a, R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize> {
    reader: R,
    output: OutputMutex<'a, M, W, TX>,
    buf: &'a mut FrameBuffer<[u8; RX]>,
    shared: &'a Shared<M, T>,
}

impl<'a, R, W, M, T, const RX: usize, const TX: usize> Duplex<'a, R, W, M, T, RX, TX>
where
    R: Read,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    /// Returns the two halves.
    ///
    /// The [`WriterHalf`] can be copied, to send from many futures.
    #[expect(
        clippy::type_complexity,
        reason = "the names of the halves are already short"
    )]
    pub fn split(
        &mut self,
    ) -> (
        ReaderHalf<'_, 'a, R, W, M, T, RX, TX>,
        WriterHalf<'_, 'a, W, M, T, TX>,
    ) {
        let writer = WriterHalf {
            output: &self.output,
            shared: self.shared,
        };
        let reader = ReaderHalf {
            reader: &mut self.reader,
            buf: self.buf,
            writer,
        };

        (reader, writer)
    }
}

/// Reader half of a [`Connection`].
///
/// It must always be polled while the [`WriterHalf`] is used, see [`Receiver::recv`].
pub struct ReaderHalf<'d, 'a, R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize>
{
    reader: &'d mut R,
    buf: &'d mut FrameBuffer<[u8; RX]>,
    /// To send the responses.
    writer: WriterHalf<'d, 'a, W, M, T, TX>,
}

impl<R, W, M, T, const RX: usize, const TX: usize> Receiver
    for ReaderHalf<'_, '_, R, W, M, T, RX, TX>
where
    R: Read,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.receive().await?;

        Ok(Packet::consume(self.buf.packet()?)?)
    }
}

/// Writer half of a [`Connection`].
///
/// It can be copied to send packets from many futures. They should be in the same task: only one waits
/// for the socket without waking up the others.
pub struct WriterHalf<'d, 'a, W, M: RawMutex, T: BoundedStore, const TX: usize> {
    output: &'d OutputMutex<'a, M, W, TX>,
    shared: &'d Shared<M, T>,
}

impl<W, M: RawMutex, T: BoundedStore, const TX: usize> Clone for WriterHalf<'_, '_, W, M, T, TX> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<W, M: RawMutex, T: BoundedStore, const TX: usize> Copy for WriterHalf<'_, '_, W, M, T, TX> {}

impl<W, M, T, const TX: usize> Sender for WriterHalf<'_, '_, W, M, T, TX>
where
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.reserve_pkid()
    }

    async fn wait_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.wait_pkid().await
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.release_pkid(pkid)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        self.send_publish(&publish, true).await
    }

    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        let options = self.shared.options();

        self.send(|state, tx| {
            state.session.subscribe(|pkid| {
                let packet = SubscribeBuilder::new(pkid, filters);
                options.check_send_size::<Subscribe, _>(&packet)?;

                tx.push::<Subscribe, _>(&packet)
            })
        })
        .await
    }

    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        let options = self.shared.options();

        self.send(|state, tx| {
            state.session.unsubscribe(|pkid| {
                let packet = UnsubscribeBuilder::new(pkid, filters);
                options.check_send_size::<Unsubscribe, _>(&packet)?;

                tx.push::<Unsubscribe, _>(&packet)
            })
        })
        .await
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.send(|state, tx| state.session.ack(ack, || tx.push::<PublishAck, _>(&ack)))
            .await
            .inspect_err(|err| {
                // The PUBLISH can never be acknowledged. The Server sends the PUBREL on the next connection
                if err.mqtt_kind() == Some(ErrorKind::Store) {
                    warn!("closing the connection on error: {}", err);

                    self.shared.lose();
                }
            })
    }

    async fn disconnect(&self) -> Result<(), Error> {
        self.send_disconnect().await
    }
}

impl<R, W, M, T, const RX: usize, const TX: usize> ReaderHalf<'_, '_, R, W, M, T, RX, TX>
where
    R: Read,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    /// Receives the next packet to deliver.
    async fn receive(&mut self) -> Result<(), Error> {
        self.writer.shared.lock(|state| state.start_recv())?;

        // Malformed packets, protocol violations and transient errors MUST close the Network Connection
        // [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        if let Err(err) = self.read_next().await {
            warn!("closing the connection on error: {}", err);

            self.writer.shared.lose();

            return Err(err);
        }

        Ok(())
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    async fn read_next(&mut self) -> Result<(), Error> {
        loop {
            // Before moving to the next packet, that could already be complete. Otherwise it would be
            // discarded by the next call if this one is dropped while waiting
            while !self.writer.shared.lock(|state| state.can_read()) {
                wait(self.writer, self.reader, None).await?;
            }

            // The one delivered by the last call, it does nothing if the call was dropped while reading
            self.buf.consume();

            self.read_frame().await?;

            // Nothing is awaited while the packet is complete, so it's handled only once
            let deliver = match self.buf.frame() {
                Frame::Packet(bytes) => {
                    let packet = Packet::consume(bytes)?;

                    self.writer.shared.lock(|state| {
                        let handled = state.session.handle(&packet)?;
                        state.respond(handled.response)?;

                        if handled.freed {
                            state.free_slot();
                        }

                        Ok::<_, mcutt_core::bytes::Error>(handled.deliver)
                    })?
                }
                Frame::Skipped(publish) => {
                    self.writer.shared.lock(|state| {
                        let response = state.session.skip(&publish)?;

                        state.respond(response)
                    })?;

                    false
                }
            };

            // The session is already updated, so the packet must be delivered even if the connection is
            // lost. The next call returns the error.
            let written = self.writer.try_write_output();

            if deliver {
                return Ok(());
            }

            written?;
        }
    }

    /// Reads until the packet in the buffer is complete.
    ///
    /// It's cancel safe, there is no await between reading some bytes and storing them, or after the
    /// packet is complete.
    async fn read_frame(&mut self) -> Result<(), Error> {
        // The next packet could already be in the buffer, and the loop would never check the timer
        if self.writer.shared.lock(shared::State::tick) {
            self.writer.try_write_output()?;
        }

        while let Some(space) = self.buf.unfilled()? {
            let read = wait(self.writer, self.reader, Some(space)).await?;
            self.buf.advance(read);
        }

        Ok(())
    }
}

/// Waits for the first event of the connection, returning how many bytes were read.
///
/// It continues to read while the socket is full, since the Server could be waiting for the Client to
/// read. Nothing is read without the space.
async fn wait<M, T, R, W, const TX: usize>(
    writer: WriterHalf<'_, '_, W, M, T, TX>,
    reader: &mut R,
    space: Option<&mut [u8]>,
) -> Result<usize, Error>
where
    M: RawMutex,
    T: BoundedStore,
    R: Read,
    W: Write,
{
    let shared = writer.shared;
    let (next_tick, deadline) = shared.lock(|state| (state.next_tick(), state.deadline()));

    // The first one that is ready wins, and the ones after it are not polled. The timer is before the
    // socket, so the ping is sent even if there is always data to read. The deadline is after it,
    // since any data is an answer: it could have arrived while the application didn't call `recv` for a
    // while.
    let event = select5(
        shared.closed(),
        wait_until(next_tick),
        async {
            shared.output().await;
            writer.write_output().await
        },
        async {
            match space {
                Some(space) => read(reader, space).await,
                None => pending().await,
            }
        },
        wait_until(deadline),
    )
    .await;

    match event {
        Either5::First(()) => Err(mcutt_session::closed_error().into()),
        Either5::Second(()) => {
            shared.lock(shared::State::tick);

            Ok(0)
        }
        Either5::Third(res) => res.map(|()| 0),
        Either5::Fourth(res) => {
            let read = res?;
            shared.lock(shared::State::progress);

            Ok(read)
        }
        Either5::Fifth(()) => Err(Error::TimedOut),
    }
}

/// Waits until the instant, forever if there is none.
async fn wait_until(instant: Option<Instant>) {
    match instant {
        Some(instant) => Timer::at(instant).await,
        None => pending().await,
    }
}

impl_debug! {
    [M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize]
        "Client" Client<'_, M, T, RX, TX>;
    [S, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize]
        "Connection" Connection<'_, S, M, T, RX, TX>;
    [R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize]
        "Duplex" Duplex<'_, R, W, M, T, RX, TX>;
    [R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize]
        "ReaderHalf" ReaderHalf<'_, '_, R, W, M, T, RX, TX>;
    [W, M: RawMutex, T: BoundedStore, const TX: usize]
        "WriterHalf" WriterHalf<'_, '_, W, M, T, TX>;
}
