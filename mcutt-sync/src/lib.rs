//! Sync client implementation using the standard library [`TcpStream`].

#![warn(missing_docs, missing_debug_implementations)]

use std::borrow::Borrow;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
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
use mcutt_packets::v3::subscribe::builder::SubscribeBuilder;
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::frame::FrameBuffer;
use mcutt_session::{Inflight, Session, State, closed_error, ping_interval};

use self::sys::Timer;

pub use mcutt_core;
pub use mcutt_packets;

mod sys;

/// Sends packet to the broker.
///
/// The packet identifiers of PUBLISH with QoS 1 and 2, SUBSCRIBE and UNSUBSCRIBE are assigned
/// when the packet is sent, and stay in use until the Server acknowledges the packet.
///
/// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
/// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
pub trait Sender {
    /// Sends a PUBLISH packet.
    ///
    /// Returns the packet identifier assigned to a PUBLISH with QoS 1 or 2. It replaces any
    /// identifier set on the builder.
    fn publish(&self, publish: PublishBuilder) -> Result<Option<NonZero<u16>>, Error>;

    /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
    ///
    /// It replaces any identifier set on the builder.
    fn subscribe(&self, subscribe: SubscribeBuilder) -> Result<NonZero<u16>, Error>;

    /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
    ///
    /// It replaces any identifier set on the builder.
    fn unsubscribe<T, S>(&self, unsubscribe: UnsubscribeBuilder<T>) -> Result<NonZero<u16>, Error>
    where
        for<'t> &'t T: IntoIterator<Item = &'t S>,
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
    /// and not returned [MQTT-4.3.3-2].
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
#[derive(Debug)]
pub struct Connection<S> {
    writer: Arc<WriterHalf<S>>,
    reader: ReaderHalf<S>,
}

impl Connection<mio::net::TcpStream> {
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

    /// Creates a new connection from a socket.
    pub fn create(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self, Error> {
        let (writer, reader) = Self::connect_socket(addr, timeout)
            .map_err(|error| Error::from_io(&error, "while opening socket"))
            .and_then(|opt| opt.ok_or(Error::new(ErrorKind::Invalid, "socket addrs")))?;

        let writer = Arc::new(WriterHalf::new(writer));

        let mut reader = ReaderHalf::create(reader, Arc::clone(&writer))?;

        reader.register()?;

        Ok(Self { writer, reader })
    }
}

impl<S> Connection<S> {
    /// Sends a [`Connect`] packet and waits for the Server's [`ConnAck`].
    ///
    /// The connection is closed if the CONNACK is invalid or the Server refused the connection.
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

        let written = self.writer.close_on_write_err(
            Connect::write_sync(&mut &self.writer.inner, &connect)
                .and_then(|written| self.writer.flush().map(|()| written)),
        )?;

        self.writer.sent_flag.store(true, Ordering::Release);

        trace!(written);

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

        self.writer.set_state(State::Connected);

        Ok(connack)
    }

    /// Sends a PUBLISH packet.
    ///
    /// See [`Sender::publish`].
    pub fn publish(&self, publish: PublishBuilder) -> Result<Option<NonZero<u16>>, Error>
    where
        for<'a> &'a S: Write,
        S: ShutdownStream,
    {
        self.writer.publish(publish)
    }
}

impl<S> Sender for Connection<S>
where
    for<'a> &'a S: Write,
    S: ShutdownStream,
{
    fn publish(&self, publish: PublishBuilder) -> Result<Option<NonZero<u16>>, Error> {
        self.writer.publish(publish)
    }

    fn subscribe(&self, subscribe: SubscribeBuilder) -> Result<NonZero<u16>, Error> {
        self.writer.subscribe(subscribe)
    }

    fn unsubscribe<T, U>(&self, unsubscribe: UnsubscribeBuilder<T>) -> Result<NonZero<u16>, Error>
    where
        for<'t> &'t T: IntoIterator<Item = &'t U>,
        U: Borrow<str>,
    {
        self.writer.unsubscribe(unsubscribe)
    }

    fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.writer.ack(ack)
    }

    fn disconnect(&self) -> Result<(), Error> {
        self.writer.disconnect()
    }
}

impl<S> Receiver for Connection<S>
where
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
pub struct WriterHalf<W> {
    /// A packet was sent since the last keep alive tick.
    sent_flag: AtomicBool,
    state: AtomicState,
    session: Mutex<Session>,
    inner: W,
}

/// Locks a mutex of the connection.
fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, Error> {
    mutex
        .lock()
        .map_err(|_| Error::new(ErrorKind::Invalid, "connection state poisoned"))
}

impl<W> WriterHalf<W> {
    fn new(inner: W) -> Self {
        Self {
            sent_flag: AtomicBool::new(false),
            state: AtomicState::new(State::Init),
            session: Mutex::new(Session::new()),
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
    fn close_on_err<T>(&self, res: Result<T, Error>) -> Result<T, Error>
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
    fn close_on_write_err<T>(&self, res: Result<T, Error>) -> Result<T, Error>
    where
        W: ShutdownStream,
    {
        res.inspect_err(|err| {
            if matches!(err.kind(), ErrorKind::StdIo(_)) {
                warn!(%err, "closing the connection on write error");

                self.close();
            }
        })
    }
}

impl<W> WriterHalf<W>
where
    for<'a> &'a W: Write,
{
    #[instrument(skip_all)]
    fn flush(&self) -> Result<(), Error> {
        Write::flush(&mut &self.inner)
            .map_err(|error| Error::from_io(&error, "while flushing the writer"))
    }

    /// Sends a PING packet if no other packet was sent since the last tick.
    #[instrument(skip_all)]
    fn handle_ping(&self) -> Result<(), Error> {
        if self.state() != State::Connected {
            return Ok(());
        }

        if self.sent_flag.swap(false, Ordering::AcqRel) {
            trace!("control packet already sent");

            return Ok(());
        }

        trace!("sending ping");

        PingReq::write_sync(&mut &self.inner, &())?;

        self.flush()?;

        // The PINGREQ is a sent packet too
        self.sent_flag.store(true, Ordering::Release);

        debug!("PING packet sent");

        Ok(())
    }
}

impl<W> WriterHalf<W>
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
        self.close_on_write_err(P::write_sync(&mut &self.inner, value).and_then(|_| self.flush()))?;

        self.sent_flag.store(true, Ordering::Release);

        Ok(())
    }

    /// Sends a packet with a new packet identifier, that is in use until the acknowledgement.
    ///
    /// The identifier is never one already in use [MQTT-2.3.1-2].
    fn send_inflight<F>(&self, inflight: Inflight, write: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<(), Error>,
        W: ShutdownStream,
    {
        self.ensure_connected()?;

        lock(&self.session)?.send(inflight, write)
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

impl<W> Sender for WriterHalf<W>
where
    for<'a> &'a W: Write,
    W: ShutdownStream,
{
    /// Sends a PUBLISH packet
    #[instrument(skip_all, fields(payload_bytes = publish.payload_len()))]
    fn publish(&self, publish: PublishBuilder) -> Result<Option<NonZero<u16>>, Error> {
        let Some(inflight) = Inflight::for_publish(publish.qos_level()) else {
            self.send::<Publish, _>(&publish)?;

            debug!("PUBLISH packet sent");

            return Ok(None);
        };

        let pkid = self.send_inflight(inflight, |pkid| {
            self.write_packet::<Publish, _>(&publish.pkid(pkid))
        })?;

        debug!(pkid, "PUBLISH packet sent");

        Ok(Some(pkid))
    }

    /// Subscribes to one or more topic
    #[instrument(skip(self))]
    fn subscribe(&self, subscribe: SubscribeBuilder) -> Result<NonZero<u16>, Error> {
        let pkid = self.send_inflight(Inflight::SubAck, |pkid| {
            self.write_packet::<Subscribe, _>(&subscribe.pkid(pkid))
        })?;

        debug!(pkid, "SUBSCRIBE packet sent");

        Ok(pkid)
    }

    /// Unsubscribe to one or more topics
    #[instrument(skip_all)]
    fn unsubscribe<T, S>(&self, unsubscribe: UnsubscribeBuilder<T>) -> Result<NonZero<u16>, Error>
    where
        for<'t> &'t T: IntoIterator<Item = &'t S>,
        S: Borrow<str>,
    {
        let pkid = self.send_inflight(Inflight::UnsubAck, |pkid| {
            self.write_packet::<Unsubscribe, _>(&unsubscribe.pkid(pkid))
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

        let res = Disconnect::write_sync(&mut &self.inner, &()).and_then(|_| self.flush());

        // No other packet can be sent after a DISCONNECT [MQTT-3.14.4-2]
        self.close();

        res
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<R> {
    poll: mio::Poll,
    events: mio::Events,
    timer: Timer,
    buf: FrameBuffer,
    inner: R,
    writer: Arc<WriterHalf<R>>,
}

impl<R> ReaderHalf<R> {
    const READER: mio::Token = mio::Token(0);
    const TIMER: mio::Token = mio::Token(1);

    fn create(reader: R, writer: Arc<WriterHalf<R>>) -> Result<ReaderHalf<R>, Error> {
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
        R: Read,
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

impl<R> ReaderHalf<R>
where
    R: Read + ShutdownStream,
    for<'a> &'a R: Write,
{
    /// Reads the next packet to deliver, skipping duplicate PUBLISH packets with QoS 2.
    ///
    /// The packet is left in the read buffer.
    fn read_next(&mut self) -> Result<(), Error> {
        loop {
            self.buf.consume();

            self.poll_event()?;

            let duplicate = lock(&self.writer.session)?.duplicate(self.buf.frame())?;

            let Some(response) = duplicate else {
                return Ok(());
            };

            self.writer.respond(response)?;
        }
    }

    /// Updates the state for the packet, and sends the response.
    fn handle(writer: &WriterHalf<R>, pkt: &Packet<'_>) -> Result<(), Error> {
        let mut session = lock(&writer.session)?;

        if let Some(response) = session.handle(pkt)? {
            writer.respond(response)?;
        }

        Ok(())
    }
}

impl<R> Receiver for ReaderHalf<R>
where
    R: Read + ShutdownStream,
    for<'a> &'a R: Write,
{
    /// Receives from the socket.
    #[instrument(skip(self))]
    fn recv(&mut self) -> Result<Packet<'_>, Error> {
        if self.writer.state() == State::Closed {
            return Err(closed_error());
        }

        lock(&self.writer.session)?.ensure_acked()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next();
        self.writer.close_on_err(res)?;

        let res = Packet::consume(self.buf.frame())
            .and_then(|pkt| Self::handle(&self.writer, &pkt).map(|()| pkt));
        let pkt = self.writer.close_on_err(res)?;

        info!(%pkt, "packet received");

        Ok(pkt)
    }
}

fn would_block(err: &Error) -> bool {
    err.kind() == ErrorKind::StdIo(std::io::ErrorKind::WouldBlock)
}
