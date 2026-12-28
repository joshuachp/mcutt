//! Sync client implementation using the standard library [`TcpStream`].

#![warn(missing_docs, missing_debug_implementations)]

use std::borrow::Borrow;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tracing::{debug, info, instrument, trace, warn};

use mcutt_core::bytes::{Decode, Encode, Error, ErrorKind};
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
use mcutt_session::{Resend, Session, State, closed_error, ping_interval};
use mcutt_store::{MemoryStore, Store};

use self::semaphore::{Permit, ReaderGuard, Semaphore};
use self::sys::Timer;
use self::writer::{BlockingWriter, WriteWait};

pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_session::Options;
pub use mcutt_store;

mod semaphore;
mod sys;
mod writer;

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
/// again automatically on the next connection created with the same store, see
/// [`Connection::create_with_store`].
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
    /// [`Sender::reserve_pkid`]. It's still reserved if the packet is invalid. With an I/O error the
    /// packet could have been sent, so it's kept in the [`Store`].
    ///
    /// If there are already [`Options::max_inflight`] PUBLISH with QoS 1 or 2 not acknowledged, the
    /// [`WriterHalf`] waits for the next PUBACK or PUBCOMP, in the order of the calls. If
    /// many can be sent at the same time, the order is guaranteed only for the ones of the same thread. They are
    /// received by [`Receiver::recv`], so it must be called from another thread. It's an error if the
    /// [`ReaderHalf`] is dropped, or if the connection is closed.
    ///
    /// The [`Connection`] can't receive while it's sending, so it doesn't wait and returns an error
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
    /// [`Sender::publish`], the [`Connection`] never waits.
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
    /// The Network Connection is closed after the packet is sent.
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
    /// On any other error the Network Connection is closed.
    fn recv(&mut self) -> Result<Packet<'_>, Error>;
}

/// A stream whose Network Connection can be closed.
pub trait ShutdownStream {
    /// Shuts down both the read and write halves of the connection.
    fn shutdown_both(&self) -> std::io::Result<()>;
}

impl ShutdownStream for mio::net::TcpStream {
    fn shutdown_both(&self) -> std::io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }
}

/// The MQTT connection, for both reading  and writing.
///
/// The [`Store`] keeps the packets sent until they are acknowledged.
#[derive(Debug)]
pub struct Connection<S, T = MemoryStore> {
    writer: WriterHalf<S, T>,
    reader: ReaderHalf<S, T>,
}

impl Connection<mio::net::TcpStream> {
    /// Creates a new connection from a socket, with an empty [`MemoryStore`].
    ///
    /// It uses the default [`Options`]: at most 64 PUBLISH with QoS 1 or 2 in flight, and 256 KiB for
    /// each packet sent or received. Use [`Connection::create_with_options`] to change them.
    ///
    /// The timeout is also used when sending a packet, for how long to wait if the Server is not
    /// reading.
    pub fn create(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self, Error> {
        Self::create_with_store(addr, timeout, MemoryStore::new())
    }
}

impl<T> Connection<mio::net::TcpStream, T>
where
    T: Store,
{
    // TODO: use non blocking connect
    fn connect_socket(
        addr: impl ToSocketAddrs,
        timeout: Duration,
    ) -> std::io::Result<Option<(mio::net::TcpStream, mio::net::TcpStream)>> {
        addr.to_socket_addrs().and_then(|addrs| {
            addrs
                .map(|addr| {
                    let writer = TcpStream::connect_timeout(&addr, timeout)?;

                    writer.set_nodelay(true)?;
                    writer.set_nonblocking(true)?;
                    writer.set_read_timeout(Some(timeout))?;
                    writer.set_write_timeout(Some(timeout))?;

                    let reader = writer.try_clone().map(mio::net::TcpStream::from_std)?;

                    Ok((mio::net::TcpStream::from_std(writer), reader))
                })
                .find(Result::is_ok)
                .transpose()
        })
    }

    /// Creates a new connection from a socket, with the packets sent on the previous ones.
    ///
    /// The PUBLISH and PUBREL packets not acknowledged are sent again after [`Connection::connect`],
    /// with the same identifiers and before any other packet [MQTT-4.4.0-1]. Their acknowledgements
    /// are returned by [`Receiver::recv`]. Use [`Store::unacked`] and [`Store::get`] before this
    /// call to know which ones they are, for example after the application restarts.
    ///
    /// The packets are discarded when connecting with a clean session, or if the previous
    /// connection had one [MQTT-3.1.2-6]. The client id must be the same of the previous connection.
    ///
    /// It uses the default [`Options`], see [`Connection::create`].
    pub fn create_with_store(
        addr: impl ToSocketAddrs,
        timeout: Duration,
        store: T,
    ) -> Result<Self, Error> {
        Self::create_with_options(addr, timeout, store, Options::new())
    }

    /// Creates a new connection from a socket, with the packets sent on the previous ones and the
    /// limits for the packets.
    ///
    /// See [`Connection::create_with_store`]. It's an error if [`Options::max_receive_size`] is too
    /// small for the header of a packet.
    pub fn create_with_options(
        addr: impl ToSocketAddrs,
        timeout: Duration,
        store: T,
        options: Options,
    ) -> Result<Self, Error> {
        let buf = FrameBuffer::with_capacity(options.get_max_receive_size())
            .ok_or(Error::new(ErrorKind::Invalid, "max receive size"))?;

        let (mut writer, reader) = Self::connect_socket(addr, timeout)
            .map_err(|error| Error::from_io(&error, "while opening socket"))
            .and_then(|opt| opt.ok_or(Error::new(ErrorKind::Invalid, "socket addrs")))?;

        let wait = WriteWait::new(&mut writer, timeout)
            .map_err(|error| Error::from_io(&error, "while registering the writer"))?;

        let writer = Arc::new(Shared::new(writer, wait, store, options));

        let mut reader = ReaderHalf::create(reader, buf, Arc::clone(&writer))?;

        reader.register()?;

        Ok(Self {
            writer: WriterHalf { shared: writer },
            reader,
        })
    }
}

impl<S, T> Connection<S, T>
where
    T: Store,
{
    /// Sends a [`Connect`] packet and waits for the Server's [`ConnAck`].
    ///
    /// The connection is closed if the CONNACK is invalid or the Server refused the connection.
    ///
    /// It returns after the packets of the [`Store`] are sent again.
    #[instrument(skip(self, connect))]
    pub fn connect(&mut self, connect: ConnectBuilder) -> Result<ConnAck, Error>
    where
        for<'a> &'a S: Write,
        S: Read + ShutdownStream,
    {
        if self.writer.shared.state() != State::Init {
            return Err(Error::new(ErrorKind::Invalid, "CONNECT already sent"));
        }

        trace!("sending CONNECT packet");

        lock(&self.writer.shared.session)?.check_session(&connect)?;
        self.writer
            .shared
            .options
            .check_send_size::<Connect, _>(&connect)?;

        self.writer.shared.write_packet::<Connect, _>(&connect)?;

        trace!("waiting for CONNACK packet");

        let connack = self
            .reader
            .poll_event()
            .and_then(|()| self.reader.buf.packet())
            .and_then(ConnAck::consume)
            .copied();
        let connack = self.writer.shared.close_on_err(connack)?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            self.writer.shared.close();

            return Ok(connack);
        }

        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        self.writer
            .shared
            .close_on_err(self.reader.set_keep_alive(connect.get_keepalive()))?;

        self.writer
            .shared
            .close_on_err(self.writer.shared.resume_session(&connect, &connack))?;

        self.writer.shared.set_state(State::Connected);

        Ok(connack)
    }

    /// Sends a PUBLISH packet.
    ///
    /// See [`Sender::publish`].
    pub fn publish(&self, publish: PublishBuilder) -> Result<(), Error>
    where
        for<'a> &'a S: Write,
        S: ShutdownStream,
    {
        self.writer.shared.publish(publish)
    }

    /// Splits the connection to send and receive from different threads.
    ///
    /// The [`WriterHalf`] can be cloned. The Network Connection is closed when all the halves are
    /// dropped, or by [`Sender::disconnect`].
    ///
    /// It should be called after [`Connection::connect`], since no packet can be sent before it.
    ///
    /// [`Receiver::recv`] has to wait while another thread is writing a packet. If the Server stops
    /// reading until the Client does, the write times out and the connection is closed.
    #[must_use]
    pub fn split(self) -> (ReaderHalf<S, T>, WriterHalf<S, T>) {
        (self.reader, self.writer)
    }

    /// Closes the connection, returning the store with the packets not acknowledged.
    ///
    /// Pass it to [`Connection::create_with_store`] to continue the session on a new connection.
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

impl<S, T> Sender for Connection<S, T>
where
    for<'a> &'a S: Write,
    S: ShutdownStream,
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

impl<S, T> Receiver for Connection<S, T>
where
    T: Store,
    S: Read + ShutdownStream,
    for<'a> &'a S: Write,
{
    fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader.recv()
    }
}

/// [`State`] shared between the halves.
#[derive(Debug)]
struct AtomicState(AtomicU8);

impl AtomicState {
    const fn new(state: State) -> Self {
        Self(AtomicU8::new(Self::encode(state)))
    }

    const fn encode(state: State) -> u8 {
        match state {
            State::Init => 0,
            State::Connected => 1,
            State::Closed => 2,
        }
    }

    fn load(&self) -> State {
        match self.0.load(Ordering::Acquire) {
            0 => State::Init,
            1 => State::Connected,
            _ => State::Closed,
        }
    }

    fn store(&self, state: State) {
        self.0.store(Self::encode(state), Ordering::Release);
    }
}

/// Writer half of an MQTT connection.
///
/// It can be cloned to send packets from many threads.
#[derive(Debug)]
pub struct WriterHalf<W, T = MemoryStore> {
    shared: Arc<Shared<W, T>>,
}

impl<W, T> WriterHalf<W, T>
where
    T: Store,
{
    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Connection::into_store`].
    #[must_use]
    pub fn into_store(self) -> Option<T> {
        Arc::into_inner(self.shared).map(Shared::into_store)
    }
}

impl<W, T> Clone for WriterHalf<W, T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<W, T> Sender for WriterHalf<W, T>
where
    for<'a> &'a W: Write,
    W: ShutdownStream,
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
struct Shared<W, T> {
    /// A packet was sent since the last keep alive tick.
    sent_flag: AtomicBool,
    state: AtomicState,
    /// Must not be locked after `wait`.
    session: Mutex<Session<T>>,
    /// Locked while writing a packet, so it's not interleaved with the ones of other threads.
    wait: Mutex<WriteWait>,
    inner: W,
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

impl<W, T> Shared<W, T> {
    fn new(inner: W, wait: WriteWait, store: T, options: Options) -> Self
    where
        T: Store,
    {
        Self {
            sent_flag: AtomicBool::new(false),
            state: AtomicState::new(State::Init),
            session: Mutex::new(Session::new(store)),
            wait: Mutex::new(wait),
            inner,
            options,
            inflight: Arc::new(Semaphore::new(options.get_max_inflight())),
        }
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

    fn state(&self) -> State {
        self.state.load()
    }

    fn set_state(&self, state: State) {
        self.state.store(state);
    }

    /// Checks that the CONNECT was accepted and the connection is still open.
    fn ensure_connected(&self) -> Result<(), Error> {
        self.state().ensure_connected()
    }

    /// Closes the Network Connection.
    ///
    /// No other packet can be sent after this call.
    #[instrument(skip_all)]
    fn close(&self)
    where
        W: ShutdownStream,
    {
        self.set_state(State::Closed);

        if let Err(error) = self.inner.shutdown_both() {
            // The connection could already be closed by the peer
            debug!(%error, "couldn't shutdown the socket");
        }

        self.inflight.close();

        info!("connection closed");
    }

    /// Closes the Network Connection if the result is an error.
    fn close_on_err<O>(&self, res: Result<O, Error>) -> Result<O, Error>
    where
        W: ShutdownStream,
    {
        res.inspect_err(|err| {
            warn!(%err, "closing the connection on error");

            self.close();
        })
    }

    /// Closes the Network Connection if writing to it failed.
    ///
    /// A packet is validated before anything is written, so other errors leave the stream intact
    /// and the connection usable. An I/O error could leave a partially written packet.
    fn close_on_write_err<O>(&self, res: Result<O, Error>) -> Result<O, Error>
    where
        W: ShutdownStream,
    {
        res.inspect_err(|err| {
            if err.is_io() {
                warn!(%err, "closing the connection on write error");

                self.close();
            }
        })
    }
}

impl<W, T> Shared<W, T>
where
    for<'a> &'a W: Write,
{
    /// Sends a PING packet if no other packet was sent since the last tick.
    #[instrument(skip_all)]
    fn handle_ping(&self) -> Result<(), Error>
    where
        W: ShutdownStream,
    {
        if self.state() != State::Connected {
            return Ok(());
        }

        if self.sent_flag.swap(false, Ordering::AcqRel) {
            trace!("control packet already sent");

            return Ok(());
        }

        trace!("sending ping");

        // The PINGREQ is a sent packet too, it sets the flag
        self.write_packet::<PingReq, _>(&())?;

        debug!("PING packet sent");

        Ok(())
    }
}

impl<W, T> Shared<W, T>
where
    for<'a> &'a W: Write,
{
    /// Encodes and sends a packet on a connected connection.
    fn send<P, V>(&self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
        W: ShutdownStream,
    {
        self.ensure_connected()?;

        self.write_packet::<P, V>(value)
    }

    /// Encodes and writes a packet.
    fn write_packet<P, V>(&self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
        W: ShutdownStream,
    {
        let mut wait = lock(&self.wait)?;

        self.write_locked::<P, V>(&mut wait, value)
    }

    /// Encodes and writes a packet, waiting for the socket to be writable.
    fn write_locked<P, V>(&self, wait: &mut WriteWait, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
        W: ShutdownStream,
    {
        // It could be closed by another thread while waiting for the lock
        if self.state() == State::Closed {
            return Err(closed_error());
        }

        let mut writer = BlockingWriter::new(&self.inner, wait);

        let res = P::write_sync(&mut writer, value).and_then(|_| {
            writer
                .flush()
                .map_err(|error| Error::from_io(&error, "while flushing the writer"))
        });

        self.close_on_write_err(res)?;

        self.sent_flag.store(true, Ordering::Release);

        Ok(())
    }

    /// Updates the session for the CONNACK, and sends again the packets not acknowledged.
    fn resume_session(&self, connect: &ConnectBuilder<'_>, connack: &ConnAck) -> Result<(), Error>
    where
        T: Store,
        W: ShutdownStream,
    {
        let mut session = lock(&self.session)?;

        self.inflight.set_used(session.connected(connect, connack)?);

        while session.resend(|packet| match packet {
            Resend::Publish(publish) => self.write_packet::<Publish, _>(&publish),
            Resend::PubRel(response) => self.respond(response),
        })? {}

        Ok(())
    }

    /// Sends the response to a received packet.
    fn respond(&self, response: Response) -> Result<(), Error>
    where
        W: ShutdownStream,
    {
        self.write_packet::<Response, _>(&response)?;

        debug!(?response, "response sent");

        Ok(())
    }
}

impl<W, T> Shared<W, T>
where
    for<'a> &'a W: Write,
    W: ShutdownStream,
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
    #[instrument(skip_all, fields(payload_bytes = publish.payload_len()))]
    fn publish_with<'s, F>(&'s self, publish: PublishBuilder, acquire: F) -> Result<(), Error>
    where
        F: FnOnce(&'s Semaphore) -> Result<Permit<'s>, Error>,
    {
        self.ensure_connected()?;
        // Before waiting, since it could never be sent
        self.options.check_send_size::<Publish, _>(&publish)?;

        if publish.pkid().is_some() {
            // The session is not locked while waiting, or the acknowledgements can't be handled
            let needs_slot = lock(&self.session)?.needs_slot(&publish)?;
            let permit = needs_slot.then(|| acquire(&self.inflight)).transpose()?;

            let taken = lock(&self.session)?.publish(&publish, permit.is_some(), || {
                self.write_packet::<Publish, _>(&publish)
            })?;

            if let Some(permit) = permit.filter(|_| taken) {
                permit.forget();
            }
        } else {
            self.write_packet::<Publish, _>(&publish)?;
        }

        debug!(qos = %publish.publish_qos(), "PUBLISH packet sent");

        Ok(())
    }

    /// Subscribes to one or more topic
    #[instrument(skip(self))]
    fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.ensure_connected()?;

        let pkid = lock(&self.session)?.subscribe(|pkid| {
            let packet = SubscribeBuilder::new(pkid, filters);
            self.options.check_send_size::<Subscribe, _>(&packet)?;

            self.write_packet::<Subscribe, _>(&packet)
        })?;

        debug!(pkid, "SUBSCRIBE packet sent");

        Ok(pkid)
    }

    /// Unsubscribe to one or more topics
    #[instrument(skip_all)]
    fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        S: Borrow<str>,
    {
        self.ensure_connected()?;

        let pkid = lock(&self.session)?.unsubscribe(|pkid| {
            let packet = UnsubscribeBuilder::new(pkid, filters);
            self.options.check_send_size::<Unsubscribe, _>(&packet)?;

            self.write_packet::<Unsubscribe, _>(&packet)
        })?;

        debug!(pkid, "UNSUBSCRIBE packet sent");

        Ok(pkid)
    }

    /// Acknowledges the last PUBLISH received.
    #[instrument(skip(self))]
    fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        lock(&self.session)?.ack(ack, || self.send::<PublishAck, _>(&ack))?;

        debug!(%ack, "PUBLISH acknowledged");

        Ok(())
    }

    /// Sends the DISCONNECT and closes the Network Connection [MQTT-3.14.4-1].
    #[instrument(skip_all)]
    fn disconnect(&self) -> Result<(), Error> {
        self.ensure_connected()?;

        let mut wait = lock(&self.wait)?;

        let res = self.write_locked::<Disconnect, _>(&mut wait, &());

        // No other packet can be sent after a DISCONNECT [MQTT-3.14.4-2]. It's still locked, so the
        // other threads can't send one in the meantime.
        self.close();

        res
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<R, T = MemoryStore> {
    poll: mio::Poll,
    events: mio::Events,
    timer: Timer,
    buf: FrameBuffer,
    inner: R,
    shared: Arc<Shared<R, T>>,
    _guard: ReaderGuard,
}

impl<R, T> ReaderHalf<R, T> {
    const READER: mio::Token = mio::Token(0);
    const TIMER: mio::Token = mio::Token(1);

    fn create(reader: R, buf: FrameBuffer, shared: Arc<Shared<R, T>>) -> Result<Self, Error> {
        let poll =
            mio::Poll::new().map_err(|error| Error::from_io(&error, "while creating poll"))?;
        // Disarmed, it's armed with the keep alive after the CONNECT
        let timer = Timer::new(poll.registry(), Self::TIMER)
            .map_err(|error| Error::from_io(&error, "while creating timer"))?;

        Ok(ReaderHalf {
            buf,
            inner: reader,
            timer,
            poll,
            events: mio::Events::with_capacity(128),
            _guard: ReaderGuard(Arc::clone(&shared.inflight)),
            shared,
        })
    }

    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Connection::into_store`].
    #[must_use]
    pub fn into_store(self) -> Option<T>
    where
        T: Store,
    {
        Arc::into_inner(self.shared).map(Shared::into_store)
    }

    /// Arms the keep alive timer, see [`ping_interval`].
    #[instrument(skip(self))]
    fn set_keep_alive(&mut self, keep_alive: KeepAlive) -> Result<(), Error> {
        self.timer
            .set(ping_interval(keep_alive))
            .map_err(|error| Error::from_io(&error, "while setting interval time"))
    }

    #[instrument(skip_all)]
    fn register(&mut self) -> Result<(), Error>
    where
        R: mio::event::Source,
    {
        self.poll
            .registry()
            .register(&mut self.inner, Self::READER, mio::Interest::READABLE)
            .map_err(|error| Error::from_io(&error, "while registering socket"))?;

        Ok(())
    }

    /// Reads until the current packet is complete.
    ///
    /// Keeps track of the bytes read, the rest of the packet could still have to arrive.
    #[instrument(skip(self))]
    fn read(&mut self) -> Result<(), Error>
    where
        R: Read,
    {
        while let Some(space) = self.buf.unfilled()? {
            let read = match self.inner.read(space) {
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
        }

        Ok(())
    }

    /// Waits for the next packet, sending the PINGREQ when the timer ticks.
    ///
    /// The events are only used to wake up. A new one is guaranteed only after the source returned
    /// [`WouldBlock`](std::io::ErrorKind::WouldBlock), so both the timer and the socket are always
    /// read before polling.
    fn poll_event(&mut self) -> Result<(), Error>
    where
        R: Read + ShutdownStream,
        for<'a> &'a R: Write,
    {
        loop {
            // Checked before the socket, so the ping is sent even if there is always data to read
            let expired = self
                .timer
                .expired()
                .map_err(|error| Error::from_io(&error, "while reading timer"))?;

            if expired {
                debug!("timer checking for ping");

                self.shared.handle_ping()?;
            }

            match self.read() {
                Ok(()) => break,
                Err(err) if would_block(&err) => {}
                Err(err) => return Err(err),
            }

            self.poll
                .poll(&mut self.events, Some(Duration::from_millis(100)))
                .map_err(|error| Error::from_io(&error, "while polling"))?;
        }

        Ok(())
    }
}

impl<R, T> ReaderHalf<R, T>
where
    T: Store,
    R: Read + ShutdownStream,
    for<'a> &'a R: Write,
{
    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    fn read_next(&mut self) -> Result<(), Error> {
        loop {
            self.buf.consume();

            self.poll_event()?;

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

            if let Some(response) = handled.response {
                self.shared.respond(response)?;
            }

            drop(session);

            if handled.freed {
                self.shared.inflight.release();
            }

            if handled.deliver {
                return Ok(());
            }
        }
    }
}

impl<R, T> Receiver for ReaderHalf<R, T>
where
    T: Store,
    R: Read + ShutdownStream,
    for<'a> &'a R: Write,
{
    /// Receives from the socket.
    #[instrument(skip(self))]
    fn recv(&mut self) -> Result<Packet<'_>, Error> {
        if self.shared.state() == State::Closed {
            return Err(closed_error());
        }

        lock(&self.shared.session)?.start_recv()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next();
        self.shared.close_on_err(res)?;

        let pkt = Packet::consume(self.buf.packet()?)?;

        info!(%pkt, "packet received");

        Ok(pkt)
    }
}

fn would_block(err: &Error) -> bool {
    err.kind() == ErrorKind::StdIo(std::io::ErrorKind::WouldBlock)
}
