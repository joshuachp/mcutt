//! Sync client implementation using the standard library [`TcpStream`].

#![warn(missing_docs, missing_debug_implementations)]

use std::borrow::Borrow;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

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
use mcutt_session::frame::FrameBuffer;
use mcutt_session::{Resend, Session, State, closed_error, ping_interval};
use mcutt_store::{MemoryStore, Store};

use self::sys::Timer;
use self::writer::{BlockingWriter, WriteWait};

pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_store;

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
    /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
    /// flag. It's not needed on a new connection, since the Client already does it.
    fn publish(&self, publish: PublishBuilder) -> Result<(), Error>;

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
    writer: Arc<WriterHalf<S, T>>,
    reader: ReaderHalf<S, T>,
}

impl Connection<mio::net::TcpStream> {
    /// Creates a new connection from a socket, with an empty [`MemoryStore`].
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
    pub fn create_with_store(
        addr: impl ToSocketAddrs,
        timeout: Duration,
        store: T,
    ) -> Result<Self, Error> {
        let (mut writer, reader) = Self::connect_socket(addr, timeout)
            .map_err(|error| Error::from_io(&error, "while opening socket"))
            .and_then(|opt| opt.ok_or(Error::new(ErrorKind::Invalid, "socket addrs")))?;

        let wait = WriteWait::new(&mut writer, timeout)
            .map_err(|error| Error::from_io(&error, "while registering the writer"))?;

        let writer = Arc::new(WriterHalf::new(writer, wait, store));

        let mut reader = ReaderHalf::create(reader, Arc::clone(&writer))?;

        reader.register()?;

        Ok(Self { writer, reader })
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
        if self.writer.state() != State::Init {
            return Err(Error::new(ErrorKind::Invalid, "CONNECT already sent"));
        }

        trace!("sending CONNECT packet");

        lock(&self.writer.session)?.check_session(&connect)?;

        self.writer.write_packet::<Connect, _>(&connect)?;

        trace!("waiting for CONNACK packet");

        let connack = self
            .writer
            .close_on_err(self.reader.poll_event().and_then(ConnAck::consume).copied())?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            self.writer.close();

            return Ok(connack);
        }

        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        self.writer
            .close_on_err(self.reader.set_keep_alive(connect.get_keepalive()))?;

        self.writer
            .close_on_err(self.writer.resume_session(&connect, &connack))?;

        self.writer.set_state(State::Connected);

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
        self.writer.publish(publish)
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

        Arc::into_inner(writer)
            .expect("the writer is shared only with the reader")
            .session
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_store()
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
        self.writer.publish(publish)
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

/// Writer half of an MQTT connection
#[derive(Debug)]
pub struct WriterHalf<W, T = MemoryStore> {
    /// A packet was sent since the last keep alive tick.
    sent_flag: AtomicBool,
    state: AtomicState,
    /// Must not be locked after `wait`.
    session: Mutex<Session<T>>,
    /// Locked while writing a packet, so it's not interleaved with the ones of other threads.
    wait: Mutex<WriteWait>,
    inner: W,
}

/// Locks a mutex of the connection.
fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, Error> {
    mutex
        .lock()
        .map_err(|_| Error::new(ErrorKind::Invalid, "connection state poisoned"))
}

impl<W, T> WriterHalf<W, T> {
    fn new(inner: W, wait: WriteWait, store: T) -> Self
    where
        T: Store,
    {
        Self {
            sent_flag: AtomicBool::new(false),
            state: AtomicState::new(State::Init),
            session: Mutex::new(Session::new(store)),
            wait: Mutex::new(wait),
            inner,
        }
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

impl<W, T> WriterHalf<W, T>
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

impl<W, T> WriterHalf<W, T>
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

        session.connected(connect, connack)?;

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

impl<W, T> Sender for WriterHalf<W, T>
where
    for<'a> &'a W: Write,
    W: ShutdownStream,
    T: Store,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        lock(&self.session)?.reserve()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        lock(&self.session)?.release(pkid)
    }

    /// Sends a PUBLISH packet
    #[instrument(skip_all, fields(payload_bytes = publish.payload_len()))]
    fn publish(&self, publish: PublishBuilder) -> Result<(), Error> {
        self.ensure_connected()?;

        if publish.pkid().is_some() {
            lock(&self.session)?.publish(&publish, || self.write_packet::<Publish, _>(&publish))?;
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
            self.write_packet::<Subscribe, _>(&SubscribeBuilder::new(pkid, filters))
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
            self.write_packet::<Unsubscribe, _>(&UnsubscribeBuilder::new(pkid, filters))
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
    writer: Arc<WriterHalf<R, T>>,
}

impl<R, T> ReaderHalf<R, T> {
    const READER: mio::Token = mio::Token(0);
    const TIMER: mio::Token = mio::Token(1);

    fn create(reader: R, writer: Arc<WriterHalf<R, T>>) -> Result<Self, Error> {
        let poll =
            mio::Poll::new().map_err(|error| Error::from_io(&error, "while creating poll"))?;
        // Disarmed, it's armed with the keep alive after the CONNECT
        let timer = Timer::new(poll.registry(), Self::TIMER)
            .map_err(|error| Error::from_io(&error, "while creating timer"))?;

        Ok(ReaderHalf {
            buf: FrameBuffer::default(),
            inner: reader,
            timer,
            poll,
            events: mio::Events::with_capacity(128),
            writer,
        })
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
    fn poll_event(&mut self) -> Result<&[u8], Error>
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

                self.writer.handle_ping()?;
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

        Ok(self.buf.frame())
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

            let packet = Packet::consume(self.buf.frame())?;

            let mut session = lock(&self.writer.session)?;
            let handled = session.handle(&packet)?;

            if let Some(response) = handled.response {
                self.writer.respond(response)?;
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
        if self.writer.state() == State::Closed {
            return Err(closed_error());
        }

        lock(&self.writer.session)?.start_recv()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next();
        self.writer.close_on_err(res)?;

        let pkt = Packet::consume(self.buf.frame())?;

        info!(%pkt, "packet received");

        Ok(pkt)
    }
}

fn would_block(err: &Error) -> bool {
    err.kind() == ErrorKind::StdIo(std::io::ErrorKind::WouldBlock)
}
