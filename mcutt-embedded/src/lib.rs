//! Async client for embedded systems, that never allocates.
//!
//! It works on any executor and any network stack, with [`embassy_time`] for the timers. The socket
//! implements [`Split`], to open the Network Connection. The ones for
//! [embassy-net](https://docs.rs/embassy-net) and [embedded-tls](https://docs.rs/embedded-tls) are enabled by
//! the features.
//!
//! The [`Client`] is created by a [builder](Client::builder), and has all the buffers. The [`Duplex`] borrows
//! it with the socket, and it's used for all the connections.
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
//! use mcutt_embedded::{Client, HeaplessStore, Receiver, Sender, Split};
//! # use mcutt_embedded::{embassy_futures, embassy_sync, embassy_time};
//!
//! async fn mqtt(
//!     mut connector: impl Split,
//!     // Filled by the other tasks
//!     temperatures: &Channel<NoopRawMutex, [u8; 4], 4>,
//! ) -> Result<(), mcutt_core::bytes::Error> {
//!     let mut client = Client::builder("client-id")
//!         .store(HeaplessStore::<8, 64, 512, 8>::new())
//!         .build::<NoopRawMutex, 1024, 1024>()?;
//!     let mut client = client.duplex(&mut connector)?;
//!
//!     loop {
//!         if let Ok(connack) = client.connect().await {
//!             let filters = [SubscribeFilter {
//!                 topic: "commands",
//!                 qos: RequestedQos::AtLeastOnce,
//!             }];
//!             if !connack.session_present() {
//!                 // The error is returned again by `recv`
//!                 let _ = client.subscribe(&filters).await;
//!             }
//!
//!             loop {
//!                 match select(client.recv(), temperatures.receive()).await {
//!                     Either::First(Ok(Packet::Publish(publish))) => {
//!                         // Process the message, then acknowledge it
//!                         if let Some(ack) = publish.ack() {
//!                             let _ = client.ack(ack).await;
//!                         }
//!                     }
//!                     Either::First(Ok(_)) => {}
//!                     // The connection is lost
//!                     Either::First(Err(_)) => break,
//!                     Either::Second(value) => {
//!                         let publish = PublishBuilder::new("temperature", &value);
//!                         let _ = client.publish(publish).await;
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
//! To receive also while a message is being sent, use the two halves of the [`Duplex`]. The [`WriterHalf`] is
//! valid for all the connections: a PUBLISH with QoS 1 or 2 waits until the [`ReaderHalf`] connects again.
//!
//! ```no_run
//! use embassy_futures::join::join;
//! # use embassy_sync::blocking_mutex::raw::NoopRawMutex;
//! # use embassy_sync::channel::Channel;
//! # use embassy_time::{Duration, Timer};
//! use mcutt_embedded::Error;
//! # use mcutt_embedded::mcutt_packets::v3::packet::Packet;
//! # use mcutt_embedded::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
//! # use mcutt_embedded::{Client, HeaplessStore, Receiver, Sender, Split, mcutt_core};
//! # use mcutt_embedded::{embassy_futures, embassy_sync, embassy_time};
//!
//! async fn receive<E>(
//!     reader: &mut impl Receiver<Error = E>,
//!     writer: &impl Sender<Error = E>,
//! ) -> Result<(), E> {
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
//!     writer: &impl Sender<Error = Error>,
//!     temperatures: &Channel<NoopRawMutex, [u8; 4], 4>,
//! ) -> Result<(), Error> {
//!     loop {
//!         let value = temperatures.receive().await;
//!         // Waits if there are too many messages not acknowledged. It's an error without a connection
//!         let Ok(pkid) = writer.wait_pkid().await else {
//!             continue;
//!         };
//!         let qos = PublishQos::AtLeastOnce { pkid, dup: false };
//!         // Also waits for the connection
//!         writer.publish(PublishBuilder::new("temperature", &value).qos(qos)).await?;
//!     }
//! }
//!
//! # async fn mqtt(
//! #     mut connector: impl Split,
//! #     temperatures: &Channel<NoopRawMutex, [u8; 4], 4>,
//! # ) -> Result<(), mcutt_core::bytes::Error> {
//! #     let mut client = Client::builder("client-id")
//! #         .store(HeaplessStore::<8, 64, 512, 8>::new())
//! #         .build::<NoopRawMutex, 1024, 1024>()?;
//! let mut duplex = client.duplex(&mut connector)?;
//! let (mut reader, writer) = duplex.split();
//!
//! let connection = async {
//!     loop {
//!         if reader.connect().await.is_ok() {
//!             // Until the connection is lost
//!             let _ = receive(&mut reader, &writer).await;
//!         }
//!
//!         Timer::after(Duration::from_secs(5)).await;
//!     }
//! };
//!
//! join(connection, send(&writer, temperatures)).await;
//! # Ok(())
//! # }
//! ```
//!
//! With a `static` [`Client`], [`Duplex`] and socket the halves are `'static`, so they can also be moved to
//! different tasks of the `embassy-executor`.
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
//! # Persistence
//!
//! With the [`HeaplessStore`] the packets not acknowledged are lost on a restart. The `FlashStore` keeps them on
//! a NOR flash, with the `flash` feature. If the Server still has the session, the new client sends all of them
//! again when it connects, before any other packet.
//!
//! With a [clean session](ClientBuilder::clean_session), or if the Server lost it, they are discarded. The
//! application must publish again the messages without a PUBACK or PUBREC, see
//! [lost session](mcutt_store#lost-session). It's the same after a reconnection.
//!
//! A PUBLISH is stored only when it's sent, so only the ones in flight are. While it waits for a connection, or since
//! there are too many in flight, it's lost on a restart and [`Sender::publish`] doesn't return.
//!
//! The other tasks run while the flash is written, if its driver is async. See the documentation of the `FlashStore`.
//!
//! # Feature flags
//!
//! - `embassy-net`: Enables the `TcpConnector`, for the TCP sockets of embassy-net.
//! - `embedded-tls`: Enables the `TlsConnector`, for TLS over the `TcpConnector`.
//! - `flash`: Enables the `FlashStore`, on the flashes that implement [embedded-storage](https://docs.rs/embedded-storage)
//!   or [embedded-storage-async](https://docs.rs/embedded-storage-async).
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
use core::marker::PhantomData;
use core::num::NonZero;
use core::task::Poll;

use embassy_futures::select::{Either, Either5, select, select5};
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{Read, Write};
use heapless::Deque;
use mcutt_core::bip_buffer::ArrayBuffer;
use mcutt_core::bytes::{Decode, Encode, ErrorKind, Sink};
use mcutt_core::logging::{debug, warn};
use mcutt_core::shared::AsyncWait;
use mcutt_packets::v3::connect::Connect as ConnectPacket;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, PublishAck};
use mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::client::{ClientState, Unavailable, publish_len};
use mcutt_session::frame::{Frame, FrameBuffer};
use mcutt_session::{Options, Session, State, closed_error};
use mcutt_store::asynchronous::local::AsyncStore;
use mcutt_store::{EntryRef, EntryState, Store};

use self::builder::Config;
use self::macros::impl_debug;
use self::shared::{Output, OutputMutex, Shared, Time, Turn, with_timeout};

pub use self::builder::ClientBuilder;
pub use self::error::{ConnectError, Error};
#[cfg(feature = "flash")]
pub use self::flash::{BlockingFlash, FlashError, FlashRecords, FlashStore, flash_buffer_size};
#[cfg(feature = "embassy-net")]
pub use self::net::{TcpConnector, TcpError, TcpReader, TcpWriter};
#[cfg(feature = "embedded-tls")]
pub use self::tls::{TlsBuffers, TlsConnector, TlsError, TlsReader, TlsWriter};
pub use embassy_futures;
#[cfg(feature = "embassy-net")]
pub use embassy_net;
pub use embassy_sync;
pub use embassy_time;
pub use embedded_io_async;
#[cfg(feature = "flash")]
pub use embedded_storage;
#[cfg(feature = "flash")]
pub use embedded_storage_async;
#[cfg(feature = "embedded-tls")]
pub use embedded_tls;
pub use mcutt_core;
pub use mcutt_core::net::local::{Connect, Split};
pub use mcutt_packets;
pub use mcutt_session::rand;
pub use mcutt_session::traits::local::{Receiver, Sender};
pub use mcutt_session::{Backoff, NeedsStore, Percentage, PkidQueue};
pub use mcutt_store;
pub use mcutt_store::HeaplessStore;

mod builder;
mod error;
#[cfg(feature = "flash")]
mod flash;
mod macros;
#[cfg(feature = "embassy-net")]
mod net;
mod shared;
#[cfg(feature = "embedded-tls")]
mod tls;

/// [Store](AsyncStore) with a fixed size.
pub trait BoundedStore: AsyncStore {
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

/// The MQTT client, with the store and the buffers.
///
/// Create it with [`Client::builder`], then use it with a socket with [`Client::duplex`]. See
/// [`ClientBuilder::build`] for the type parameters.
pub struct Client<'c, M, T: BoundedStore, const RX: usize, const TX: usize> {
    config: Config<'c>,
    options: Options,
    store: T,
    rx: FrameBuffer<[u8; RX]>,
    tx: ArrayBuffer<TX>,
    /// The application closed the connection, it's final.
    closed: bool,
    _mutex: PhantomData<fn() -> M>,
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
        max_inflight: NonZero<u16>,
        mut store: T,
    ) -> Result<Self, mcutt_core::bytes::Error> {
        let options = Options::new().max_send_size(TX).max_inflight(max_inflight);
        let rx = FrameBuffer::new([0; RX]).ok_or(mcutt_core::bytes::Error::new(
            ErrorKind::Invalid,
            "max receive size",
        ))?;

        let connect = config.connect;
        options.check_send_size::<ConnectPacket, _>(&connect)?;
        ConnectPacket::write(&mut Sink, &connect)?;

        // A clean session discards the packets stored, it's needed if one of them can't be read or sent
        if !connect.is_clean_session() {
            // Otherwise it would fail only after the Server accepted the connection
            if connect.client_id().len() > T::MAX_CLIENT_ID {
                return Err(mcutt_core::bytes::Error::new(
                    ErrorKind::NotEnoughSpace,
                    "client id, for the store",
                ));
            }

            let (index, _) = store.parts();
            check_stored(index, &options)?;
            Session::<_, T::Queue>::new(index).check_session(&connect)?;
        }

        Ok(Self {
            config,
            options,
            store,
            rx,
            tx: ArrayBuffer::new(),
            closed: false,
            _mutex: PhantomData,
        })
    }

    /// Borrows the client and the socket, to connect and to send and receive the packets.
    ///
    /// They are used for all the connections, see [`Duplex`].
    ///
    /// # Errors
    ///
    /// If the store failed.
    pub fn duplex<'a, S>(
        &'a mut self,
        socket: &'a mut S,
    ) -> Result<Duplex<'a, S::Reader<'a>, S::Writer<'a>, M, T, RX, TX>, mcutt_core::bytes::Error>
    where
        S: Split,
    {
        let Self {
            config,
            options,
            store,
            rx,
            tx,
            closed,
            _mutex: _,
        } = self;

        let (shared, consumer) = Shared::new(store, *options, &config.connect, tx)?;
        if *closed {
            shared.client(ClientState::close);
        }

        let (reader, writer) = socket.split();

        Ok(Duplex {
            config: *config,
            reader,
            output: Mutex::new(Output::new(writer, consumer)),
            buf: rx,
            shared,
            closed,
        })
    }

    /// Returns the store with the packets not acknowledged.
    ///
    /// Pass it to [`ClientBuilder::store`] to continue the session with a new client.
    #[must_use]
    pub fn into_store(self) -> T {
        self.store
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
        // The message is not in RAM
        if let Some(slots) = store.slots() {
            let slot = slots.slot(pkid);

            return match slot.state {
                Some(EntryState::PubAck | EntryState::PubRec) => {
                    options.check_send_len(publish_len(slot.message_len))
                }
                _ => Ok(()),
            };
        }

        store.get(pkid, |entry| match entry {
            Some(EntryRef::Publish(publish)) => {
                options.check_send_size::<Publish, _>(&publish.builder(pkid, true))
            }
            _ => Ok(()),
        })?
    })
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

/// Client with its socket, for both reading and writing.
///
/// It's created by [`Client::duplex`], then [`Duplex::connect`] opens the Network Connection. It's closed when
/// this is dropped, without sending the DISCONNECT.
///
/// It can't receive while it's sending, so it never waits for an acknowledgement or for a connection. The
/// connection is lost with [`Error::TimedOut`] if the socket is full for a whole
/// [keep alive](ClientBuilder::keep_alive), since the Server could be dead.
///
/// Use [`Duplex::split`] to send and receive at the same time.
pub struct Duplex<'a, R: Connect, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize>
{
    config: Config<'a>,
    reader: R,
    output: OutputMutex<'a, M, W, TX>,
    buf: &'a mut FrameBuffer<[u8; RX]>,
    shared: Shared<'a, M, T, TX>,
    /// See [`Client`].
    closed: &'a mut bool,
}

impl<R: Connect, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize> Drop
    for Duplex<'_, R, W, M, T, RX, TX>
{
    fn drop(&mut self) {
        *self.closed = self.shared.client(|client| client.state()) == State::Closed;
        self.reader.close();
    }
}

impl<'a, R, W, M, T, const RX: usize, const TX: usize> Duplex<'a, R, W, M, T, RX, TX>
where
    R: Connect,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    /// Connects to the broker, see [`ReaderHalf::connect`].
    ///
    /// # Errors
    ///
    /// Like [`ReaderHalf::connect`].
    pub async fn connect(&mut self) -> Result<ConnAck, ConnectError<R::ConnectError>> {
        self.reader().connect().await
    }

    /// Returns the two halves, to send and receive at the same time.
    ///
    /// They are valid for all the connections. The [`WriterHalf`] can be copied, to send from many futures.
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
        let half = self.reader();
        let writer = half.writer;

        (half, writer)
    }

    fn reader(&mut self) -> ReaderHalf<'_, 'a, R, W, M, T, RX, TX> {
        self.shared.client(ClientState::attach_reader);

        ReaderHalf {
            config: &self.config,
            reader: &mut self.reader,
            buf: self.buf,
            writer: WriterHalf {
                output: &self.output,
                shared: &self.shared,
                unavailable: Unavailable::Wait,
            },
        }
    }

    /// Returns the writer to use while nothing can be received.
    fn writer(&self) -> WriterHalf<'_, 'a, W, M, T, TX> {
        WriterHalf {
            output: &self.output,
            shared: &self.shared,
            unavailable: Unavailable::Fail,
        }
    }
}

impl<R, W, M, T, const RX: usize, const TX: usize> Sender for Duplex<'_, R, W, M, T, RX, TX>
where
    R: Connect,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    type Error = Error;

    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.writer().reserve_pkid()
    }

    async fn wait_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.writer().wait_pkid().await
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.writer().release_pkid(pkid)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        self.writer().publish(publish).await
    }

    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.writer().subscribe(filters).await
    }

    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        self.writer().unsubscribe(filters).await
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.writer().ack(ack).await
    }

    async fn disconnect(&self) -> Result<(), Error> {
        self.writer().disconnect().await
    }
}

impl<R, W, M, T, const RX: usize, const TX: usize> Receiver for Duplex<'_, R, W, M, T, RX, TX>
where
    R: Connect,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    type Error = Error;

    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader().receive().await?;

        Ok(Packet::consume(self.buf.packet()?)?)
    }
}

/// Reader half of a [`Duplex`].
///
/// It must always be polled while the [`WriterHalf`] is used, see [`Receiver::recv`]. The ones that are waiting
/// for it fail if it's dropped, but the connection is still open.
pub struct ReaderHalf<'d, 'a, R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize>
{
    config: &'d Config<'a>,
    reader: &'d mut R,
    buf: &'d mut FrameBuffer<[u8; RX]>,
    /// To send the responses.
    writer: WriterHalf<'d, 'a, W, M, T, TX>,
}

impl<R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize> Drop
    for ReaderHalf<'_, '_, R, W, M, T, RX, TX>
{
    fn drop(&mut self) {
        self.writer.shared.client(ClientState::drop_reader);
    }
}

/// Closes the connection when it's dropped, unless it was accepted.
struct ConnectGuard<'d, 'a, R: Connect, M: RawMutex, T: BoundedStore, const TX: usize> {
    reader: &'d mut R,
    shared: &'d Shared<'a, M, T, TX>,
    epoch: u64,
    accepted: bool,
}

impl<R: Connect, M: RawMutex, T: BoundedStore, const TX: usize> Drop
    for ConnectGuard<'_, '_, R, M, T, TX>
{
    fn drop(&mut self) {
        if !self.accepted {
            self.shared.client(|client| client.lose(self.epoch));
            self.reader.close();
        }
    }
}

impl<R, W, M, T, const RX: usize, const TX: usize> ReaderHalf<'_, '_, R, W, M, T, RX, TX>
where
    R: Connect,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    /// Connects to the broker, for the first time or after the connection was lost.
    ///
    /// It opens the Network Connection with the socket, sends the CONNECT and waits for the Server's
    /// [`ConnAck`]. It tries only once and it can be called again if it fails, use [`Backoff`] for the
    /// delay between the attempts.
    ///
    /// The [`WriterHalf`] can be used in the meantime, a PUBLISH with QoS 1 or 2 waits for the connection.
    ///
    /// If the Server has the session, the PUBLISH and PUBREL packets not acknowledged are sent again. They
    /// are written by the next calls to [`Receiver::recv`], or before the next packet sent.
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
    /// See [`ClientBuilder::timeout`] for how long it can wait. It also waits for a future that is still
    /// writing to the previous connection or using the store, so all of them must be polled or dropped.
    ///
    /// # Errors
    ///
    /// If the socket can't connect, or the Server refused the connection or didn't answer. It's also an error
    /// if it's still connected. With [`ErrorKind::Closed`] if the client was closed by
    /// [`Sender::disconnect`], it can't connect again.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before it completes the connection is closed, and this method can be
    /// called again.
    pub async fn connect(&mut self) -> Result<ConnAck, ConnectError<R::ConnectError>> {
        let shared = self.writer.shared;
        // The rest was validated when the client was created
        let Config { connect, timeout } = self.config;

        shared.client(|client| {
            client.state().ensure_can_connect()?;
            client.check_connect(connect)
        })?;

        // No one else writes before the CONNACK
        let mut turn = self.writer.turn().await;
        let mut guard = ConnectGuard {
            reader: &mut *self.reader,
            shared,
            epoch: shared.epoch(),
            accepted: false,
        };

        let opened = with_timeout(*timeout, guard.reader.connect());
        match select(shared.disconnected(), opened).await {
            Either::First(()) => return Err(closed_error().into()),
            Either::Second(res) => res
                .map_err(|_| Error::TimedOut)?
                .map_err(ConnectError::Connector)?,
        }

        // The one of the previous connection
        match select(shared.disconnected(), shared.not_busy()).await {
            Either::First(()) => return Err(closed_error().into()),
            Either::Second(()) => {}
        }

        guard.epoch = turn.start_connect(connect)?.epoch();
        self.buf.reset();

        let handshake = with_timeout(
            *timeout,
            handshake(guard.reader, self.buf, &mut turn, guard.epoch),
        );
        let connack = match select(shared.closed(guard.epoch), handshake).await {
            Either::First(()) => return Err(closed_error().into()),
            Either::Second(res) => res.map_err(|_| Error::TimedOut)??,
        };

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            return Err(ConnectError::Refused(connack.return_code()));
        }

        shared.reset(connect, &connack).await?;
        shared
            .client(|client| client.finish_connect(guard.epoch, connect, &connack, Time::now()))?;
        guard.accepted = true;

        debug!("connected to the server");

        Ok(connack)
    }

    /// Receives the next packet to deliver.
    async fn receive(&mut self) -> Result<(), Error> {
        let shared = self.writer.shared;

        let started = shared.client(|client| {
            client
                .start_recv()
                .map_err(|err| (err, client.state().is_open()))
        });
        if let Err((err, is_open)) = started {
            // Lost by who was writing, or closed by the application
            if !is_open {
                self.reader.close();
            }

            return Err(err.into());
        }

        // Malformed packets, protocol violations and transient errors MUST close the Network Connection
        // [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        if let Err(err) = self.read_next().await {
            warn!("closing the connection on error: {}", err);

            // Only this half starts a new connection
            shared.client(|client| client.lose(client.status().epoch()));
            self.reader.close();

            return Err(err);
        }

        Ok(())
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    async fn read_next(&mut self) -> Result<(), Error> {
        let shared = self.writer.shared;

        loop {
            // Before moving to the next packet, that could already be complete. Otherwise it would be
            // discarded by the next call if this one is dropped while waiting
            while !shared.client(|client| client.can_read()) {
                wait(self.writer, self.reader, None).await?;
            }

            // The one delivered by the last call, it does nothing if the call was dropped while reading
            self.buf.consume();

            self.read_frame().await?;

            // Nothing is awaited while the packet is complete, so it's handled only once
            let deliver = match self.buf.frame() {
                Frame::Packet(bytes) => {
                    let packet = Packet::consume(bytes)?;

                    shared.client(|client| client.handle(&packet))?
                }
                Frame::Skipped(publish) => {
                    shared.client(|client| client.skip(&publish))?;

                    false
                }
            };

            // The session is already updated, so the packet must be delivered even if the connection is
            // lost. The next call returns the error.
            let written = self.writer.try_write();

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
        self.writer
            .shared
            .client(|client| client.tick(Time::now()))?;
        self.writer.try_write()?;

        while let Some(space) = self.buf.unfilled()? {
            let read = wait(self.writer, self.reader, Some(space)).await?;
            self.buf.advance(read);
        }

        Ok(())
    }
}

impl<R, W, M, T, const RX: usize, const TX: usize> Receiver
    for ReaderHalf<'_, '_, R, W, M, T, RX, TX>
where
    R: Connect,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    type Error = Error;

    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.receive().await?;

        Ok(Packet::consume(self.buf.packet()?)?)
    }
}

/// Writes the CONNECT in the buffer and waits for the CONNACK.
async fn handshake<R, W, M, T, const RX: usize, const TX: usize>(
    reader: &mut R,
    buf: &mut FrameBuffer<[u8; RX]>,
    turn: &mut Turn<'_, '_, W, M, T, TX>,
    epoch: u64,
) -> Result<ConnAck, Error>
where
    R: Read,
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    turn.write(epoch, Duration::MAX).await?;

    while let Some(space) = buf.unfilled()? {
        let read = read(reader, space).await?;
        buf.advance(read);
    }

    Ok(*ConnAck::consume(buf.packet()?)?)
}

/// Waits for the first event of the connection, returning how many bytes were read.
///
/// It continues to read while the socket is full, since the Server could be waiting for the Client to
/// read. Without the space nothing is read, and it also waits for the responses to be written.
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
    let is_reading = space.is_some();
    let (epoch, next_tick, deadline) = shared.client(|client| {
        (
            client.status().epoch(),
            client.next_tick(),
            client.deadline(),
        )
    });

    // The first one that is ready wins, and the ones after it are not polled. The timer is before the
    // socket, so the ping is sent even if there is always data to read. The deadline is after it,
    // since any data is an answer: it could have arrived while the application didn't call `recv` for a
    // while.
    let events = select5(
        shared.wait(|state| match state.client.check_open(epoch) {
            Err(err) => Poll::Ready(Err(err)),
            Ok(()) if !is_reading && state.client.can_read() => Poll::Ready(Ok(())),
            Ok(()) => Poll::Pending,
        }),
        wait_until(next_tick),
        writer.write(),
        async {
            match space {
                Some(space) => read(reader, space).await,
                None => pending().await,
            }
        },
        wait_until(deadline),
    );

    let event = match select(shared.operation(), events).await {
        // Outside of the select, or the other events would cancel it
        Either::First((job, operation)) => {
            job.run(operation).await;

            return Ok(0);
        }
        Either::Second(event) => event,
    };

    match event {
        Either5::First(res) => res.map(|()| 0).map_err(Error::from),
        Either5::Second(()) => {
            shared.client(|client| client.tick(Time::now()))?;

            Ok(0)
        }
        Either5::Third(res) => res.map(|()| 0),
        Either5::Fourth(res) => {
            let read = res?;
            shared.client(ClientState::progress);

            Ok(read)
        }
        Either5::Fifth(()) => Err(Error::TimedOut),
    }
}

/// Waits until the instant, forever if there is none.
async fn wait_until(time: Option<Time>) {
    match time {
        // It can't be represented
        Some(Time(Instant::MAX)) | None => pending().await,
        Some(Time(instant)) => Timer::at(instant).await,
    }
}

/// Writer half of a [`Duplex`].
///
/// It's valid for all the connections. It can be copied to send packets from many futures, also of different
/// tasks if the mutex allows it.
pub struct WriterHalf<'d, 'a, W, M: RawMutex, T: BoundedStore, const TX: usize> {
    output: &'d OutputMutex<'a, M, W, TX>,
    shared: &'d Shared<'a, M, T, TX>,
    /// If the reader can be polled at the same time.
    unavailable: Unavailable,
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
    type Error = Error;

    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared
            .client(ClientState::reserve_pkid)
            .map_err(Error::from)
    }

    async fn wait_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.reserve().await
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared
            .client(|client| client.release_pkid(pkid))
            .map_err(Error::from)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        self.send_publish(&publish).await
    }

    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.send(|client| client.poll_subscribe(filters)).await
    }

    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        // The identifier is replaced when it's assigned
        let mut packet = UnsubscribeBuilder::new(NonZero::<u16>::MIN, filters);

        self.send(|client| client.poll_unsubscribe(&mut packet))
            .await
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.send(|client| {
            client.poll_ack(ack).map(|res| {
                res.map(|position| ((), position)).inspect_err(|err| {
                    // The PUBLISH can never be acknowledged. The Server sends the PUBREL on the next
                    // connection
                    if err.kind() == ErrorKind::Store {
                        warn!("closing the connection on error: {}", err);

                        client.lose(client.status().epoch());
                    }
                })
            })
        })
        .await
    }

    async fn disconnect(&self) -> Result<(), Error> {
        self.send_disconnect().await
    }
}

impl_debug! {
    [M, T: BoundedStore, const RX: usize, const TX: usize]
        "Client" Client<'_, M, T, RX, TX>;
    [R: Connect, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize]
        "Duplex" Duplex<'_, R, W, M, T, RX, TX>;
    [R, W, M: RawMutex, T: BoundedStore, const RX: usize, const TX: usize]
        "ReaderHalf" ReaderHalf<'_, '_, R, W, M, T, RX, TX>;
    [W, M: RawMutex, T: BoundedStore, const TX: usize]
        "WriterHalf" WriterHalf<'_, '_, W, M, T, TX>;
}
