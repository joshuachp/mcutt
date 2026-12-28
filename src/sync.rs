//! Sync client implementation using the standard library [`TcpStream`].

use std::borrow::Borrow;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZero;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use tracing::{debug, info, instrument, trace, warn};

use crate::bytes::{Decode, Encode, Error, ErrorKind};
use crate::slab::{Entry, Slab};
use crate::v3::packets::Qos;
use crate::v3::packets::common::fixed::remaining_length::RemainingLengthSlice;
use crate::v3::packets::common::fixed::{ControlPacketType, FixedHeaderSlice};
use crate::v3::packets::common::packet_id::PacketId;
use crate::v3::packets::connect::ack::ConnAck;
use crate::v3::packets::connect::builder::ConnectBuilder;
use crate::v3::packets::connect::{Connect, KeepAlive};
use crate::v3::packets::disconnect::Disconnect;
use crate::v3::packets::packet::Packet;
use crate::v3::packets::ping::PingReq;
use crate::v3::packets::publish::builder::PublishBuilder;
use crate::v3::packets::publish::comp::PubComp;
use crate::v3::packets::publish::rel::PubRel;
use crate::v3::packets::publish::{Publish, PublishAck};
use crate::v3::packets::subscribe::Subscribe;
use crate::v3::packets::subscribe::builder::SubscribeBuilder;
use crate::v3::packets::unsubscribe::Unsubscribe;
use crate::v3::packets::unsubscribe::builder::UnsubscribeBuilder;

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

/// State of the MQTT connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum State {
    /// The CONNECT was not sent yet.
    Init = 0,
    /// The Server accepted the CONNECT.
    Connected = 1,
    /// The Network Connection is closed.
    Closed = 2,
}

impl State {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => State::Init,
            1 => State::Connected,
            _ => State::Closed,
        }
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
            .map_err(|error| Error::new(ErrorKind::StdIo(error.kind()), "while opening socket"))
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
            .close_on_err(self.reader.set_keep_alive(connect.keepalive))?;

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

/// Acknowledgement a sent packet is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inflight {
    /// PUBLISH with QoS 1.
    PubAck,
    /// PUBLISH with QoS 2.
    PubRec,
    /// PUBREL sent for a PUBLISH with QoS 2.
    PubComp,
    /// SUBSCRIBE.
    SubAck,
    /// UNSUBSCRIBE.
    UnsubAck,
}

/// Packet identifiers in use for the sent packets, the identifier is the index + 1.
type InflightSlab = Slab<Vec<Entry<Inflight>>>;

/// Returns the packet identifier for an index of the [`InflightSlab`].
fn pkid_from_index(idx: u16) -> NonZero<u16> {
    NonZero::<u16>::MIN.saturating_add(idx)
}

/// Returns the index of the [`InflightSlab`] for a packet identifier.
fn index_from_pkid(pkid: NonZero<u16>) -> u16 {
    pkid.get() - 1
}

/// Writer half of an MQTT connection
#[derive(Debug)]
pub struct WriterHalf<W> {
    /// A packet was sent since the last keep alive tick.
    sent_flag: AtomicBool,
    state: AtomicU8,
    /// Sent packets waiting for an acknowledgement.
    inflight: Mutex<InflightSlab>,
    /// Acknowledgement for the last PUBLISH received, to be sent by the application.
    pending_ack: Mutex<Option<PublishAck>>,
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
            state: AtomicU8::new(State::Init as u8),
            // Packet identifiers from 1 to 65535
            inflight: Mutex::new(Slab::new(u16::MAX)),
            pending_ack: Mutex::new(None),
            inner,
        }
    }

    fn state(&self) -> State {
        State::from_u8(self.state.load(Ordering::Acquire))
    }

    fn set_state(&self, state: State) {
        self.state.store(state as u8, Ordering::Release);
    }

    /// Checks that the CONNECT was accepted and the connection is still open.
    fn ensure_connected(&self) -> Result<(), Error> {
        match self.state() {
            State::Connected => Ok(()),
            // The first packet MUST be a CONNECT [MQTT-3.1.0-1]
            State::Init => Err(Error::new(ErrorKind::Invalid, "CONNECT not sent")),
            State::Closed => Err(Error::new(ErrorKind::Invalid, "connection closed")),
        }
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
        Write::flush(&mut &self.inner).map_err(|error| {
            Error::new(ErrorKind::StdIo(error.kind()), "while flushing the writer")
        })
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

        lock(&self.inflight)?
            .try_insert(|idx| {
                let pkid = pkid_from_index(idx);

                write(pkid).map(|()| (inflight, pkid))
            })?
            .ok_or(Error::new(
                ErrorKind::OutOfRange,
                "no free packet identifier",
            ))
    }

    /// Releases the packet identifier of an acknowledged packet.
    ///
    /// The packet identifier can be reused after this [MQTT-2.3.1-3].
    fn release(&self, pkid: NonZero<u16>, expected: Inflight) -> Result<(), Error> {
        let mut inflight = lock(&self.inflight)?;
        let idx = index_from_pkid(pkid);

        if inflight.get(idx) == Some(&expected) {
            inflight.remove(idx);
        } else {
            warn!(
                pkid,
                ?expected,
                "acknowledgement for a packet not in flight"
            );
        }

        Ok(())
    }

    /// Sends the PUBREL for a received PUBREC [MQTT-4.3.3-1].
    ///
    /// The packet identifier stays in use until the PUBCOMP.
    fn handle_pubrec(&self, pkid: NonZero<u16>) -> Result<(), Error>
    where
        W: ShutdownStream,
    {
        let mut inflight = lock(&self.inflight)?;

        match inflight.get_mut(index_from_pkid(pkid)) {
            Some(entry) if *entry == Inflight::PubRec => {
                self.write_packet::<PubRel, _>(&pkid)?;

                *entry = Inflight::PubComp;

                debug!(pkid, "PUBREL packet sent");
            }
            entry => warn!(pkid, ?entry, "PUBREC for a packet not waiting for it"),
        }

        Ok(())
    }
}

impl<W> Sender for WriterHalf<W>
where
    for<'a> &'a W: Write,
    W: ShutdownStream,
{
    /// Sends a PUBLISH packet
    #[instrument(skip_all, fields(payload_bytes = publish.payload.len()))]
    fn publish(&self, publish: PublishBuilder) -> Result<Option<NonZero<u16>>, Error> {
        let inflight = match publish.qos_level() {
            Qos::AtMostOnce => {
                self.send::<Publish, _>(&publish)?;

                debug!("PUBLISH packet sent");

                return Ok(None);
            }
            Qos::AtLeastOnce => Inflight::PubAck,
            Qos::ExactlyOnce => Inflight::PubRec,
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
        let mut pending = lock(&self.pending_ack)?;

        if *pending != Some(ack) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "acknowledgement doesn't match the PUBLISH received",
            ));
        }

        self.send::<PublishAck, _>(&ack)?;

        *pending = None;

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

/// Set of packet identifiers.
#[derive(Debug)]
struct PkidSet {
    bits: Box<[u64; 1024]>,
}

impl PkidSet {
    fn new() -> Self {
        Self {
            bits: Box::new([0; 1024]),
        }
    }

    fn position(pkid: NonZero<u16>) -> (usize, u64) {
        let pkid = usize::from(pkid.get());

        (pkid / 64, 1 << (pkid % 64))
    }

    fn contains(&self, pkid: NonZero<u16>) -> bool {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] & bit != 0
    }

    fn insert(&mut self, pkid: NonZero<u16>) {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] |= bit;
    }

    /// Removes the packet identifier.
    fn remove(&mut self, pkid: NonZero<u16>) {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] &= !bit;
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<R> {
    poll: mio::Poll,
    events: mio::Events,
    timer: TimerFd,
    inner: Reader<R>,
    /// PUBLISH with QoS 2 received and not released by a PUBREL.
    incoming_qos2: PkidSet,
    writer: Arc<WriterHalf<R>>,
}

impl<R> ReaderHalf<R> {
    const READER: mio::Token = mio::Token(0);
    const TIMER: mio::Token = mio::Token(1);

    fn create(reader: R, writer: Arc<WriterHalf<R>>) -> Result<ReaderHalf<R>, Error> {
        let inner = Reader::with_capacity(reader, 8 * 1024).expect("size is greater than 8K");
        let timer = Self::create_timer()?;
        let poll = mio::Poll::new()
            .map_err(|error| Error::new(ErrorKind::StdIo(error.kind()), "while creating polll"))?;

        Ok(ReaderHalf {
            inner,
            incoming_qos2: PkidSet::new(),
            timer,
            poll,
            events: mio::Events::with_capacity(128),
            writer,
        })
    }

    /// Creates a disarmed timer, it's armed with the keep alive after the CONNECT.
    #[instrument(skip_all)]
    fn create_timer() -> Result<TimerFd, Error> {
        TimerFd::new(
            ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
        )
        .map_err(|errno| Error::new(errno_kind(errno), "while creating timer_fd"))
    }

    /// Arms the keep alive timer.
    ///
    /// The timer ticks every half of the keep alive. A PINGREQ is sent on a tick if no other
    /// packet was sent since the previous one, so the interval between packets never exceeds the
    /// keep alive.
    #[instrument(skip(self))]
    fn set_keep_alive(&mut self, keep_alive: KeepAlive) -> Result<(), Error> {
        let res = if keep_alive.is_enabled() {
            let interval = TimeSpec::from(keep_alive.read() / 2);

            self.timer
                .set(Expiration::Interval(interval), TimerSetTimeFlags::empty())
        } else {
            self.timer.unset()
        };

        res.map_err(|errno| Error::new(errno_kind(errno), "while setting interval time"))?;

        Ok(())
    }

    #[instrument(skip_all)]
    fn register(&mut self) -> Result<(), Error>
    where
        R: mio::event::Source,
    {
        self.poll
            .registry()
            .register(&mut self.inner.inner, Self::READER, mio::Interest::READABLE)
            .map_err(|error| {
                Error::new(ErrorKind::StdIo(error.kind()), "while registering socket")
            })?;

        self.poll
            .registry()
            .register(
                &mut mio::unix::SourceFd(&self.timer.as_fd().as_raw_fd()),
                Self::TIMER,
                mio::Interest::READABLE,
            )
            .map_err(|error| {
                Error::new(ErrorKind::StdIo(error.kind()), "while registering timer")
            })?;

        Ok(())
    }

    fn poll_event(&mut self) -> Result<&[u8], Error>
    where
        R: Read,
        for<'a> &'a R: Write,
    {
        'blk: loop {
            self.poll
                .poll(&mut self.events, Some(Duration::from_millis(100)))
                .map_err(|error| Error::new(ErrorKind::StdIo(error.kind()), "while polling"))?;

            for event in self.events.iter() {
                match event.token() {
                    Self::READER => match self.inner.read() {
                        Ok(_buf) => break 'blk,
                        Err(err) if would_block(&err) => {}
                        Err(err) => return Err(err),
                    },
                    Self::TIMER => {
                        trace!("reading timer");
                        match self.timer.wait() {
                            Ok(()) => {}
                            // Spurious wake up
                            Err(Errno::EAGAIN) => continue,
                            Err(errno) => {
                                return Err(Error::new(errno_kind(errno), "reading timer"));
                            }
                        }

                        debug!("timer checking for ping");

                        self.writer.handle_ping()?;
                    }
                    _ => unreachable!(),
                }
            }
        }

        Ok(self.inner.buff())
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
            self.inner.consume();

            self.poll_event()?;

            let Some(pkid) = self.duplicate_qos2()? else {
                return Ok(());
            };

            // Until the PUBREL, the same PUBLISH MUST be acknowledged but not delivered again
            // [MQTT-4.3.3-2]
            self.writer
                .write_packet::<PublishAck, _>(&PublishAck::PubRec(pkid))?;

            debug!(pkid, "duplicate PUBLISH acknowledged and not delivered");
        }
    }

    /// Returns the packet identifier if the read packet is a PUBLISH with QoS 2 not released yet.
    fn duplicate_qos2(&self) -> Result<Option<NonZero<u16>>, Error> {
        let buf = self.inner.buff();
        let (fixed, _) = FixedHeaderSlice::parse(buf)?;

        if fixed.packet_type() != ControlPacketType::Publish
            || fixed.flags().publish_qos() != Qos::ExactlyOnce
        {
            return Ok(None);
        }

        let pkid = Publish::consume(buf)?
            .pkid()
            .map(PacketId::read)
            .ok_or(Error::new(ErrorKind::Invalid, "PUBLISH QoS 2 without pkid"))?;

        Ok(self.incoming_qos2.contains(pkid).then_some(pkid))
    }

    fn handle(
        writer: &WriterHalf<R>,
        incoming_qos2: &mut PkidSet,
        pkt: &Packet<'_>,
    ) -> Result<(), Error> {
        match pkt {
            Packet::Publish(publish) => {
                let Some(ack) = publish.ack() else {
                    return Ok(());
                };

                // Released by the PUBREL
                if ack.qos() == Qos::ExactlyOnce {
                    incoming_qos2.insert(ack.pkid());
                }

                *lock(&writer.pending_ack)? = Some(ack);
            }
            Packet::PubAck(puback) => writer.release(puback.pkid().read(), Inflight::PubAck)?,
            Packet::PubRec(pubrec) => writer.handle_pubrec(pubrec.pkid().read())?,
            Packet::PubComp(pubcomp) => writer.release(pubcomp.pkid().read(), Inflight::PubComp)?,
            Packet::SubAck(suback) => writer.release(suback.pkid().read(), Inflight::SubAck)?,
            Packet::UnsubAck(unsuback) => {
                writer.release(unsuback.pkid().read(), Inflight::UnsubAck)?;
            }
            Packet::PubRel(pubrel) => {
                let pkid = pubrel.pkid().read();

                // The PUBLISH is released, a new one with the same identifier is a new message
                incoming_qos2.remove(pkid);

                // Respond to the PUBREL with a PUBCOMP [MQTT-4.3.3-2]
                writer.write_packet::<PubComp, _>(&pkid)?;

                debug!(pkid, "PUBCOMP packet sent");
            }
            // Only the first packet from the Server is a CONNACK [MQTT-3.2.0-1]
            Packet::ConnAck(_) => {
                return Err(Error::new(ErrorKind::Invalid, "CONNACK already received"));
            }
            Packet::PingResp(_) => {}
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
            return Err(Error::new(ErrorKind::Invalid, "connection closed"));
        }

        if lock(&self.writer.pending_ack)?.is_some() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "the PUBLISH received must be acknowledged first",
            ));
        }

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next();
        self.writer.close_on_err(res)?;

        let res = Packet::consume(self.inner.buff()).and_then(|pkt| {
            Self::handle(&self.writer, &mut self.incoming_qos2, &pkt).map(|()| pkt)
        });
        let pkt = self.writer.close_on_err(res)?;

        info!(%pkt, "packet received");

        Ok(pkt)
    }
}

/// Converts a system error into the [`ErrorKind`].
fn errno_kind(errno: Errno) -> ErrorKind {
    ErrorKind::StdIo(std::io::Error::from(errno).kind())
}

fn would_block(err: &Error) -> bool {
    err.kind() == ErrorKind::StdIo(std::io::ErrorKind::WouldBlock)
}

#[derive(Debug)]
struct Reader<R> {
    buf: Box<[u8]>,
    pos: usize,
    frame: Option<usize>,
    filled: usize,
    inner: R,
}

impl<R> Reader<R> {
    const MIN: usize = 1 + RemainingLengthSlice::MAX_BYTES;

    pub fn with_capacity(reader: R, capacity: usize) -> Option<Self> {
        if capacity < Self::MIN {
            return None;
        }

        Some(Self {
            // TODO: Box::new_uninit_slice
            buf: vec![0; capacity].into_boxed_slice(),
            pos: 0,
            frame: None,
            filled: 0,
            inner: reader,
        })
    }

    /// Reorders the internal buffer
    ///
    /// Should be amortized since we have at max 5 bytes left after a read.
    #[instrument(skip(self))]
    fn backshift(&mut self) {
        self.buf.copy_within(self.pos..self.filled, 0);
        self.filled -= self.pos;
        self.pos = 0;
    }

    #[instrument(skip(self))]
    pub fn read(&mut self) -> Result<&[u8], Error>
    where
        R: Read,
    {
        let frame = match self.frame {
            None => self.next_frame()?,
            Some(frame) => frame,
        };

        trace!(frame);

        self.read_frame(frame)
    }

    fn next_frame(&mut self) -> Result<usize, Error>
    where
        R: Read,
    {
        debug_assert!((self.filled - self.pos) < Self::MIN);
        // We assume the buffer is fairly small since we read at most less than Self::MIN bytes
        self.backshift();

        loop {
            let buf = self.buff();

            if let Some(frame) = FixedHeaderSlice::next_frame(buf)? {
                self.frame = Some(frame);

                return Ok(frame);
            }

            self.fill_head()?;
        }
    }

    /// Fills the buffer for the next fixed header.
    #[instrument(skip(self))]
    fn fill_head(&mut self) -> Result<(), Error>
    where
        R: Read,
    {
        let avail = self.filled - self.pos;
        let to_read = Self::MIN - avail;
        let end = self.filled + to_read;

        let buf = self
            .buf
            .get_mut(self.filled..end)
            .ok_or(Error::new(ErrorKind::NotEnoughSpace, "for header"))?;

        let read = self
            .inner
            .read(buf)
            .map_err(|error| Error::new(ErrorKind::StdIo(error.kind()), "while reading"))?;

        if read == 0 {
            return Err(Error::new(
                ErrorKind::StdIo(std::io::ErrorKind::UnexpectedEof),
                "while reading",
            ));
        }

        self.filled += read;

        Ok(())
    }

    #[instrument(skip(self))]
    fn read_frame(&mut self, bytes: usize) -> Result<&[u8], Error>
    where
        R: Read,
    {
        if bytes > self.buf.len() {
            return Err(Error::new(ErrorKind::OutOfRange, "payload is too big"));
        }

        if self.filled < bytes {
            let buf = &mut self.buf[self.filled..bytes];

            self.inner
                .read_exact(buf)
                .map_err(|error| Error::new(ErrorKind::StdIo(error.kind()), "while reading"))?;

            self.filled = bytes;
        }

        let buf = self.buff();

        Ok(buf)
    }

    #[instrument(skip(self))]
    fn consume(&mut self) {
        if let Some(frame) = self.frame.take() {
            self.pos = std::cmp::min(self.pos + frame, self.filled);
        }
    }

    #[instrument(skip(self))]
    fn buff(&self) -> &[u8] {
        &self.buf[self.pos..self.filled]
    }
}
