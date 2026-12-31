//! Logic shared by the clients, without locks, I/O or a clock.
//!
//! The [`ClientState`] decides what to send, when to wait and when the connection is lost. Each client puts it
//! in the [`Lock`](mcutt_core::shared::Lock) of its platform, and only moves the bytes between the
//! [`BipBuffer`](mcutt_core::bip_buffer::BipBuffer) and the socket.
//!
//! # Waiting
//!
//! An operation that can't be done yet returns [`Poll::Pending`]. It has no effect and it must be called again
//! when the state changes, so it can be used both by a future and by a thread.
//!
//! # Sending
//!
//! The packets are added to the buffer with the state locked, in the same order they are stored. Then
//! who has the [`Consumer`] writes all of them to the socket, without locking the state:
//!
//! 1. Call [`ClientState::fill`], and write the bytes of [`Consumer::read`] to the socket.
//! 2. Call [`ClientState::written`], and repeat until the socket is full or there is nothing to write. Or call
//!    [`ClientState::advance`], that also adds the next packets.
//! 3. Call [`ClientState::finish_write`] when the [`Consumer`] can be used by another one.
//!
//! The packet of an operation is sent when [`ClientState::poll_written`] is ready for its [`Position`].

#[cfg(feature = "alloc")]
use alloc::collections::VecDeque;
use core::num::NonZero;
use core::ops::Add;
use core::task::{Poll, ready};
use core::time::Duration;

use mcutt_core::bip_buffer::{Consumer, Grant, Handle, Producer};
use mcutt_core::bytes::{Encode, Error, ErrorKind, Sink};
use mcutt_core::logging::{debug, info, warn};
use mcutt_core::shared::Watched;
use mcutt_packets::v3::connect::Connect;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::disconnect::Disconnect;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::ping::PingReq;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, PublishAck, Response};
use mcutt_packets::v3::subscribe::Subscribe;
use mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_store::Store;

use crate::frame::SkippedPublish;
use crate::{
    Liveness, Options, PkidQueue, Resend, Resent, Resumed, Session, State, Status, closed_error,
    packet_len,
};

/// How many times the socket is written before another one can do it.
///
/// Who writes also sends the packets of the others, and they could be always adding new ones.
pub const MAX_WRITES: usize = 16;

/// Responses that can be stored without an allocator.
#[cfg(not(feature = "alloc"))]
const MAX_RESPONSES: usize = 16;

/// Responses in the order they must be sent.
#[derive(Debug, Default)]
struct Responses {
    #[cfg(feature = "alloc")]
    queue: VecDeque<Response>,
    #[cfg(not(feature = "alloc"))]
    queue: [Option<Response>; MAX_RESPONSES],
    /// Index of the first response.
    #[cfg(not(feature = "alloc"))]
    start: usize,
    #[cfg(not(feature = "alloc"))]
    len: usize,
}

#[cfg(feature = "alloc")]
impl Responses {
    fn len(&self) -> usize {
        self.queue.len()
    }

    fn front(&self) -> Option<Response> {
        self.queue.front().copied()
    }

    fn pop_front(&mut self) {
        self.queue.pop_front();
    }

    fn push_back(&mut self, response: Response) -> Result<(), Error> {
        self.queue.push_back(response);

        Ok(())
    }
}

#[cfg(not(feature = "alloc"))]
impl Responses {
    fn len(&self) -> usize {
        self.len
    }

    fn front(&self) -> Option<Response> {
        self.queue[self.start]
    }

    fn pop_front(&mut self) {
        if self.queue[self.start].take().is_some() {
            self.start = (self.start + 1) % MAX_RESPONSES;
            self.len -= 1;
        }
    }

    fn push_back(&mut self, response: Response) -> Result<(), Error> {
        if self.len == MAX_RESPONSES {
            return Err(Error::new(ErrorKind::NotEnoughSpace, "too many responses"));
        }

        self.queue[(self.start + self.len) % MAX_RESPONSES] = Some(response);
        self.len += 1;

        Ok(())
    }
}

/// What to do when a PUBLISH can't be sent immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Unavailable {
    /// Wait for a connection, or for the next acknowledgement if there are too many in flight.
    ///
    /// They are both received by the reader, that must be used at the same time.
    Wait,
    /// Return an error, since the one that is sending is also the reader.
    Fail,
}

/// Position in the bytes sent on a connection, after a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use = "the packet is only in the buffer"]
pub struct Position {
    epoch: u64,
    end: u64,
}

impl Position {
    /// Returns the [epoch](Status::epoch) of the connection.
    #[must_use]
    pub const fn epoch(self) -> u64 {
        self.epoch
    }
}

/// Result of a write that didn't fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Written {
    /// Bytes of the buffer that must not be written again.
    pub accepted: usize,
    /// Some bytes were written to the socket, they could be of a previous write.
    pub progress: bool,
    /// The socket is full.
    ///
    /// The bytes accepted could still have to be written, for example the ones already encrypted. The next
    /// write must not accept other bytes until then.
    pub blocked: bool,
}

impl Written {
    /// Converts the result of a write to a non blocking socket.
    ///
    /// Nothing is written if it was interrupted, so it can be tried again.
    ///
    /// # Errors
    ///
    /// If the write failed, or no byte of a buffer that is not empty was accepted.
    #[cfg(feature = "std")]
    pub fn from_io(res: std::io::Result<usize>, buf: &[u8]) -> std::io::Result<Self> {
        use std::io::ErrorKind;

        let (accepted, blocked) = match res {
            Ok(0) if !buf.is_empty() => return Err(ErrorKind::WriteZero.into()),
            Ok(accepted) => (accepted, false),
            Err(error) if error.kind() == ErrorKind::WouldBlock => (0, true),
            Err(error) if error.kind() == ErrorKind::Interrupted => (0, false),
            Err(error) => return Err(error),
        };

        Ok(Self {
            accepted,
            progress: accepted > 0,
            blocked,
        })
    }
}

/// Chooses the result of an operation, called again after the write to the socket failed.
///
/// If it fails because the connection is closed, the error of the write is the reason. It's still pending if it
/// waits for the next connection.
pub fn after_failed_write<R, E>(operation: Poll<Result<R, Error>>, err: E) -> Poll<Result<R, E>>
where
    E: From<Error>,
{
    operation.map_err(|closed| match closed.kind() {
        ErrorKind::Closed => err,
        _ => closed.into(),
    })
}

/// State of a single connection, it's reset for every new one.
#[derive(Debug)]
struct Traffic<I> {
    /// Detects a dead connection. It's [`None`] before the CONNACK, or if the keep alive is disabled.
    liveness: Option<Liveness<I>>,
    /// When a PINGREQ could be needed, see [`Liveness::interval`].
    next_tick: Option<I>,
    /// Responses to the packets received that didn't fit in the buffer.
    responses: Responses,
    /// A PINGREQ didn't fit in the buffer.
    ping: bool,
    /// There could be packets of the previous connections to send again.
    resending: bool,
    /// Size of the next packet to send again, if it was already read from the store and it didn't fit.
    resend_len: usize,
    /// A packet was sent since the last keep alive tick.
    sent: bool,
    /// The socket was full on the last write.
    blocked: bool,
    /// The DISCONNECT is in the buffer, nothing can be added after it.
    finished: bool,
    /// Bytes added to the buffer.
    end: u64,
    /// Bytes accepted by the socket.
    accepted: u64,
    /// Like `accepted`, but only the ones that were certainly written.
    flushed: u64,
}

impl<I> Traffic<I> {
    fn new() -> Self {
        Self {
            liveness: None,
            next_tick: None,
            responses: Responses::default(),
            ping: false,
            resending: false,
            resend_len: 0,
            sent: false,
            blocked: false,
            finished: false,
            end: 0,
            accepted: 0,
            flushed: 0,
        }
    }

    fn commit(&mut self, grant: Grant<'_>) {
        self.end += grant.commit() as u64;
    }
}

/// Encodes a packet in the buffer, or returns [`None`] if there is no space.
fn encode<'a, P, V, H>(tx: &'a mut Producer<H>, value: &V) -> Result<Option<Grant<'a>>, Error>
where
    P: Encode<V>,
    V: ?Sized,
    H: Handle,
{
    let Some(mut grant) = tx.allocate(packet_len::<P, V>(value)?) else {
        return Ok(None);
    };

    P::write(&mut grant, value)?;

    Ok(Some(grant))
}

fn no_space() -> Error {
    Error::new(ErrorKind::NotEnoughSpace, "in the send buffer")
}

/// State of a client, see the [module](self).
///
/// The type parameters are the store, the [`PkidQueue`] of the packets to send again, the instant of the
/// clock, and the reference to the buffer.
#[derive(Debug)]
pub struct ClientState<T, Q, I, H>
where
    H: Handle,
{
    session: Session<T, Q>,
    status: Status,
    options: Options,
    traffic: Traffic<I>,
    tx: Producer<H>,
    /// Size of the buffer, it's bigger for a connection if a packet stored doesn't fit.
    capacity: usize,
    /// PUBLISH in flight, they could be over the limit if they were already in the store.
    in_flight: usize,
    /// Someone is waiting for a packet identifier.
    waiting_pkid: bool,
    /// The reader was dropped, so nothing can be received and the client can't connect again.
    reader_dropped: bool,
    /// The lock was held during a panic, so the session could be inconsistent.
    poisoned: bool,
    /// See [`Watched`].
    changed: bool,
}

impl<T, Q, I, H> Watched for ClientState<T, Q, I, H>
where
    H: Handle,
{
    fn take_changed(&mut self) -> bool {
        core::mem::take(&mut self.changed)
    }
}

impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    T: Store,
    Q: PkidQueue,
    I: Copy + PartialOrd + Add<Duration, Output = I>,
    H: Handle,
{
    /// Creates the state of a client that is not connected.
    ///
    /// # Errors
    ///
    /// If the store failed.
    pub fn new(store: T, options: Options, tx: Producer<H>) -> Result<Self, Error> {
        let session = Session::new(store);
        let in_flight = session.in_flight()?;

        Ok(Self {
            session,
            status: Status::new(),
            options,
            traffic: Traffic::new(),
            capacity: tx.capacity(),
            tx,
            in_flight,
            waiting_pkid: false,
            reader_dropped: false,
            poisoned: false,
            changed: false,
        })
    }

    /// Returns the store with the packets not acknowledged.
    #[must_use]
    pub fn into_store(self) -> T {
        self.session.into_store()
    }
}

/// Status of the connection.
impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    H: Handle,
{
    /// Returns the status of the connection.
    #[must_use]
    pub const fn status(&self) -> Status {
        self.status
    }

    /// Returns the state of the connection.
    #[must_use]
    pub const fn state(&self) -> State {
        self.status.state()
    }

    fn is_connected(&self) -> bool {
        self.state() == State::Connected
    }

    fn set_status(&mut self, status: Status) {
        self.status = status;
        self.changed = true;
    }

    /// The connection can't be used anymore, the client can connect again.
    ///
    /// Returns `true` if the socket must be closed. It does nothing if the connection is already closed, or
    /// it was replaced by a new one.
    pub fn lose(&mut self, epoch: u64) -> bool {
        let Some(status) = self.status.lose(epoch) else {
            return false;
        };

        info!("connection lost");
        self.set_status(status);

        true
    }

    /// The application closed the connection, the client can't connect again.
    ///
    /// Returns `true` if the socket must be closed.
    pub fn close(&mut self) -> bool {
        let Some(status) = self.status.close() else {
            return false;
        };

        info!("connection closed");
        self.set_status(status);

        true
    }

    /// The reader was dropped, everyone that is waiting for a packet to be received fails.
    pub fn drop_reader(&mut self) {
        self.reader_dropped = true;
        self.changed = true;
    }

    /// There is a reader again, after [`ClientState::drop_reader`].
    pub fn attach_reader(&mut self) {
        self.reader_dropped = false;
    }

    /// The lock was held during a panic, all the next operations fail.
    pub fn poison(&mut self) {
        if !self.poisoned {
            self.poisoned = true;
            self.changed = true;
        }
    }

    /// Returns whether there is something to write.
    #[must_use]
    pub fn has_output(&self) -> bool {
        let traffic = &self.traffic;

        self.state().is_open()
            && (traffic.flushed < traffic.end
                || traffic.responses.len() > 0
                || traffic.ping
                || traffic.resending)
    }

    /// Another one can write to the socket, everyone waiting for space or for a packet is woken up.
    pub fn finish_write(&mut self) {
        self.changed = true;
    }

    fn ensure_valid(&self) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::new(ErrorKind::Invalid, "connection state poisoned"));
        }

        Ok(())
    }

    /// Checks that a packet can be sent.
    fn ensure_connected(&self) -> Result<(), Error> {
        self.ensure_valid()?;
        self.state().ensure_connected()?;

        // The connection is being closed
        if self.traffic.finished {
            return Err(closed_error());
        }

        Ok(())
    }

    fn end(&self) -> Position {
        Position {
            epoch: self.status.epoch(),
            end: self.traffic.end,
        }
    }
}

impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    Q: PkidQueue,
    H: Handle,
{
    /// Returns whether another packet can be read, since there is space for its response.
    ///
    /// Otherwise a Server that doesn't read could make them grow without limits.
    #[must_use]
    pub fn can_read(&self) -> bool {
        #[cfg(feature = "alloc")]
        let max = Q::MAX_RESPONSES;
        #[cfg(not(feature = "alloc"))]
        let max = Q::MAX_RESPONSES.min(MAX_RESPONSES);

        self.traffic.responses.len() < max
    }
}

/// Packet identifiers.
impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    T: Store,
    Q: PkidQueue,
    I: Copy + PartialOrd + Add<Duration, Output = I>,
    H: Handle,
{
    /// Reserves a packet identifier for a PUBLISH.
    ///
    /// # Errors
    ///
    /// See [`Session::reserve`].
    pub fn reserve_pkid(&mut self) -> Result<NonZero<u16>, Error> {
        self.ensure_valid()?;

        self.session.reserve()
    }

    /// Reserves a packet identifier, waiting if all of them are in use.
    ///
    /// # Errors
    ///
    /// If none can be released since there is no connection, or the store failed.
    pub fn poll_reserve_pkid(&mut self) -> Poll<Result<NonZero<u16>, Error>> {
        match self.reserve_pkid() {
            Err(err)
                if err.kind() == ErrorKind::OutOfRange
                    && self.is_connected()
                    && !self.reader_dropped =>
            {
                self.waiting_pkid = true;

                Poll::Pending
            }
            res => Poll::Ready(res),
        }
    }

    /// Releases a packet identifier that was reserved, but not used.
    ///
    /// # Errors
    ///
    /// See [`Session::release`].
    pub fn release_pkid(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.ensure_valid()?;
        self.session.release(pkid)?;
        self.pkid_released();

        Ok(())
    }

    fn pkid_released(&mut self) {
        self.changed |= core::mem::take(&mut self.waiting_pkid);
    }
}

/// Operations that add a packet to the buffer.
impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    T: Store,
    Q: PkidQueue,
    I: Copy + PartialOrd + Add<Duration, Output = I>,
    H: Handle,
{
    /// Returns whether the packets of the application can be added, if they fit.
    ///
    /// The ones of the previous connections must be sent before them [MQTT-4.4.0-1], and so are the
    /// responses, that would never fit otherwise.
    fn can_add(&self) -> bool {
        !self.traffic.resending && self.traffic.responses.len() == 0
    }

    /// Sends a PUBLISH, storing it until the acknowledgement for QoS 1 and 2.
    ///
    /// It waits for space in the buffer. With QoS 1 and 2 it also waits for a connection, and for an
    /// acknowledgement if there are too many in flight, see [`Unavailable`].
    ///
    /// If the connection is lost after it's ready, the ones with QoS 1 and 2 are sent again.
    ///
    /// # Errors
    ///
    /// If the packet is not valid or its identifier can't be used, the store failed, or the wait would never
    /// end. Nothing is sent or stored, and the packet identifier is still reserved.
    pub fn poll_publish(
        &mut self,
        publish: &PublishBuilder<'_>,
        unavailable: Unavailable,
    ) -> Poll<Result<Position, Error>> {
        self.ensure_valid()?;
        // Before waiting, since it could never be sent
        self.options.check_send_size::<Publish, _>(publish)?;

        if !self.is_connected() {
            // Neither if it's not valid
            Publish::write(&mut Sink, publish)?;
        }

        let can_wait = unavailable == Unavailable::Wait && publish.pkid().is_some();
        if can_wait && !self.is_connected() && self.state() != State::Closed {
            // An error that doesn't depend on the connection
            self.session.needs_slot(publish)?;

            if self.reader_dropped {
                return Poll::Ready(Err(closed_error()));
            }

            return Poll::Pending;
        }
        self.ensure_connected()?;

        if self.session.needs_slot(publish)?
            && self.in_flight >= usize::from(self.options.get_max_inflight().get())
        {
            if !can_wait {
                return Poll::Ready(Err(Error::new(
                    ErrorKind::MaxInflight,
                    "wait for an acknowledgement",
                )));
            }
            if self.reader_dropped {
                return Poll::Ready(Err(Error::new(
                    ErrorKind::Invalid,
                    "the reader was dropped",
                )));
            }

            return Poll::Pending;
        }

        if !self.can_add() {
            return Poll::Pending;
        }
        let Some(grant) = encode::<Publish, _, _>(&mut self.tx, publish)? else {
            return Poll::Pending;
        };

        let written = grant.written();
        if self.session.commit_publish(publish, grant)? {
            self.in_flight += 1;
        }
        self.traffic.end += written as u64;

        debug!("PUBLISH packet added to the buffer");

        Poll::Ready(Ok(self.end()))
    }

    /// Sends a SUBSCRIBE, returning the packet identifier assigned to it.
    ///
    /// It waits for space in the buffer.
    ///
    /// # Errors
    ///
    /// If the packet is not valid, there is no connection, or the store failed. Nothing is sent.
    pub fn poll_subscribe(
        &mut self,
        filters: &[SubscribeFilter<'_>],
    ) -> Poll<Result<(NonZero<u16>, Position), Error>> {
        // The size doesn't depend on the identifier
        let packet = SubscribeBuilder::new(NonZero::<u16>::MIN, filters);
        let len = ready!(self.start_filters::<Subscribe, _>(&packet))?;

        let tx = &mut self.tx;
        let pkid = self.session.commit_subscribe(|pkid| {
            encode::<Subscribe, _, _>(tx, &SubscribeBuilder::new(pkid, filters))?
                .ok_or_else(no_space)
        })?;

        Poll::Ready(Ok(self.finish_filters(pkid, len)))
    }

    /// Sends an UNSUBSCRIBE, returning the packet identifier assigned to it.
    ///
    /// It waits for space in the buffer. The identifier of the packet is replaced.
    ///
    /// # Errors
    ///
    /// Like [`ClientState::poll_subscribe`].
    pub fn poll_unsubscribe<F>(
        &mut self,
        packet: &mut UnsubscribeBuilder<F>,
    ) -> Poll<Result<(NonZero<u16>, Position), Error>>
    where
        Unsubscribe<'static>: Encode<UnsubscribeBuilder<F>>,
    {
        let len = ready!(self.start_filters::<Unsubscribe<'static>, _>(packet))?;

        let tx = &mut self.tx;
        let pkid = self.session.commit_unsubscribe(|pkid| {
            packet.set_pkid(pkid);

            encode::<Unsubscribe<'static>, _, _>(tx, packet)?.ok_or_else(no_space)
        })?;

        Poll::Ready(Ok(self.finish_filters(pkid, len)))
    }

    /// Checks that the packet can be added to the buffer, returning its size.
    fn start_filters<P, V>(&self, packet: &V) -> Poll<Result<usize, Error>>
    where
        P: Encode<V>,
    {
        self.ensure_connected()?;
        self.options.check_send_size::<P, _>(packet)?;
        let len = packet_len::<P, _>(packet)?;

        if !self.can_add() || !self.tx.fits(len) {
            return Poll::Pending;
        }

        Poll::Ready(Ok(len))
    }

    fn finish_filters(&mut self, pkid: NonZero<u16>, len: usize) -> (NonZero<u16>, Position) {
        self.traffic.end += len as u64;

        (pkid, self.end())
    }

    /// Acknowledges the last PUBLISH received.
    ///
    /// It waits for space in the buffer.
    ///
    /// # Errors
    ///
    /// If it's for another packet, it was already sent, there is no connection, or the store failed. The
    /// PUBLISH still has to be acknowledged.
    pub fn poll_ack(&mut self, ack: PublishAck) -> Poll<Result<Position, Error>> {
        self.ensure_connected()?;

        // It doesn't wait for the packets to send again, since nothing can be received before it
        if self.traffic.responses.len() > 0 {
            return Poll::Pending;
        }
        let Some(grant) = encode::<PublishAck, _, _>(&mut self.tx, &ack)? else {
            return Poll::Pending;
        };

        let written = grant.written();
        self.session.commit_ack(ack, grant)?;
        self.traffic.end += written as u64;

        Poll::Ready(Ok(self.end()))
    }

    /// Sends the DISCONNECT, nothing else can be sent after it.
    ///
    /// The caller must [close](ClientState::close) the connection when it's written, or if it can't wait
    /// anymore. Returns [`None`] if there is no connection: it's already closed and there is nothing to send.
    ///
    /// # Errors
    ///
    /// If the client never connected, or it was already closed.
    pub fn poll_disconnect(&mut self) -> Poll<Result<Option<Position>, Error>> {
        match self.state() {
            state @ (State::Init | State::Closed) => {
                return Poll::Ready(state.ensure_connected().map(|()| None));
            }
            State::Connecting | State::Lost => {
                self.close();

                return Poll::Ready(Ok(None));
            }
            State::Connected => {}
        }

        self.ensure_connected()?;
        if !self.can_add() {
            return Poll::Pending;
        }
        let Some(grant) = encode::<Disconnect, _, _>(&mut self.tx, &())? else {
            return Poll::Pending;
        };

        self.traffic.commit(grant);
        self.traffic.finished = true;
        self.traffic.ping = false;

        Poll::Ready(Ok(Some(self.end())))
    }

    /// Waits until the bytes before the position are written to the socket.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if the connection was closed or replaced before it.
    pub fn poll_written(&self, position: Position) -> Poll<Result<(), Error>> {
        // First, since the connection could have been closed after it
        if self.status.epoch() == position.epoch && self.traffic.flushed >= position.end {
            return Poll::Ready(Ok(()));
        }
        self.status.ensure_open(position.epoch)?;

        Poll::Pending
    }

    /// Adds a packet to the buffer, then waits until it's written to the socket.
    ///
    /// The closure is one of the operations above. It's not called anymore after the packet is `added`, that
    /// must be [`None`] the first time.
    ///
    /// # Errors
    ///
    /// Like the closure, then like [`ClientState::poll_written`].
    pub fn poll_sent<R: Copy>(
        &mut self,
        added: &mut Option<(R, Position)>,
        push: impl FnOnce(&mut Self) -> Poll<Result<(R, Position), Error>>,
    ) -> Poll<Result<R, Error>> {
        let (res, position) = match *added {
            Some(added) => added,
            None => *added.insert(ready!(push(self))?),
        };

        self.poll_written(position).map_ok(|()| res)
    }

    /// Sends a PUBLISH like [`ClientState::poll_sent`].
    ///
    /// If the connection is lost after it's added, it's not an error with QoS 1 and 2: the packet is stored, so
    /// it will be sent again.
    ///
    /// # Errors
    ///
    /// Like [`ClientState::poll_publish`]. With QoS 0 also like [`ClientState::poll_written`].
    pub fn poll_publish_sent(
        &mut self,
        added: &mut Option<Position>,
        publish: &PublishBuilder<'_>,
        unavailable: Unavailable,
    ) -> Poll<Result<(), Error>> {
        let position = match *added {
            Some(position) => position,
            None => *added.insert(ready!(self.poll_publish(publish, unavailable))?),
        };

        let written = ready!(self.poll_written(position));

        Poll::Ready(if publish.pkid().is_some() {
            Ok(())
        } else {
            written
        })
    }
}

/// Operations of who writes to the socket.
impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    T: Store,
    Q: PkidQueue,
    I: Copy + PartialOrd + Add<Duration, Output = I>,
    H: Handle,
{
    /// Adds to the buffer the packets that are waiting for space: the responses, then the ones to send again.
    ///
    /// The error must be handled with [`ClientState::lose`].
    ///
    /// # Errors
    ///
    /// If the store failed, or a packet stored is bigger than a buffer with a fixed size.
    pub fn fill(&mut self, consumer: &mut Consumer<H>) -> Result<(), Error> {
        self.add_responses()?;

        while self.traffic.resending {
            let needed = self.traffic.resend_len;

            // Without reading the packet from the store again
            if !self.tx.fits(needed) {
                if !consumer.read().is_empty() {
                    // Added after these are written
                    break;
                }

                if needed <= self.tx.capacity() {
                    self.tx.reset(consumer);
                } else if !self.tx.resize(consumer, needed) {
                    // It could be stored when the limit was higher, so it's always sent
                    return Err(Error::new(
                        ErrorKind::PacketTooBig,
                        "to send again the packets stored",
                    ));
                }
            }

            let Self {
                session,
                traffic,
                tx,
                ..
            } = self;

            let mut needed = 0;
            let resent = session.commit_resend(|packet| match packet {
                Resend::Publish(publish) => {
                    needed = packet_len::<Publish, _>(&publish)?;

                    encode::<Publish, _, _>(tx, &publish)
                }
                Resend::PubRel(response) => {
                    needed = packet_len::<Response, _>(&response)?;

                    encode::<Response, _, _>(tx, &response)
                }
            })?;

            match resent {
                Resent::Added => {
                    traffic.end += needed as u64;
                    traffic.resend_len = 0;
                }
                Resent::Finished => {
                    traffic.resending = false;
                    self.changed = true;
                }
                Resent::NoSpace => traffic.resend_len = needed,
            }
        }

        Ok(())
    }

    /// Adds the responses and the PINGREQ that fit in the buffer.
    fn add_responses(&mut self) -> Result<(), Error> {
        if self.traffic.finished {
            return Ok(());
        }

        while let Some(response) = self.traffic.responses.front() {
            let Some(grant) = encode::<Response, _, _>(&mut self.tx, &response)? else {
                return Ok(());
            };

            debug!("sending response {:?}", response);
            self.traffic.commit(grant);
            self.traffic.responses.pop_front();
        }

        if self.traffic.ping
            && let Some(grant) = encode::<PingReq, _, _>(&mut self.tx, &())?
        {
            debug!("sending PINGREQ");
            self.traffic.commit(grant);
            self.traffic.ping = false;
        }

        Ok(())
    }

    /// The socket is full, and the write is still waiting for it.
    ///
    /// It's only for who doesn't call [`ClientState::written`] before waiting.
    pub fn block(&mut self) {
        self.traffic.blocked = true;
    }

    /// Updates the state after a write to the socket, releasing the space of the bytes accepted.
    ///
    /// It must be of the current connection.
    pub fn written(&mut self, consumer: &mut Consumer<H>, written: Written) {
        let Written {
            accepted,
            progress,
            blocked,
        } = written;
        let traffic = &mut self.traffic;

        if accepted > 0 {
            // No other byte is accepted before the last ones are written
            traffic.flushed = traffic.accepted;
        }

        consumer.release(accepted);
        if consumer.read().is_empty() {
            // From the start, so a packet as big as the buffer fits
            self.tx.reset(consumer);
        }
        traffic.accepted += accepted as u64;
        traffic.sent |= accepted > 0;

        if !blocked {
            traffic.flushed = traffic.accepted;
        }

        let was_blocked = core::mem::replace(&mut traffic.blocked, blocked);

        // The Server is probably reading if the socket was full. Otherwise the bytes are just buffered
        // by the operating system, also if the connection is dead.
        //
        // The buffers of the system can also accept more bytes for a while without the Server reading,
        // for example on Windows. It only delays the detection of a dead connection, since they are
        // limited.
        if was_blocked && progress {
            self.progress();
        }
    }

    /// Updates the state after a write to a non blocking socket, then adds the packets that fit.
    ///
    /// Returns whether another write is needed, it's `false` if the socket is full.
    ///
    /// # Errors
    ///
    /// Like [`ClientState::fill`].
    pub fn advance(&mut self, consumer: &mut Consumer<H>, written: Written) -> Result<bool, Error> {
        self.written(consumer, written);

        // Otherwise there is the same space as before
        if !written.blocked || written.accepted > 0 {
            self.fill(consumer)?;
        }

        Ok(!written.blocked && self.has_output())
    }
}

/// Operations of the reader.
impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    T: Store,
    Q: PkidQueue,
    I: Copy + PartialOrd + Add<Duration, Output = I>,
    H: Handle,
{
    /// Prepares to receive another packet, see [`Session::start_recv`].
    ///
    /// # Errors
    ///
    /// If there is no connection, the last PUBLISH was not acknowledged, or the store failed.
    pub fn start_recv(&mut self) -> Result<(), Error> {
        self.ensure_valid()?;
        self.state().ensure_connected()?;

        let released = self.session.start_recv()?;
        if released.pkid {
            self.pkid_released();
        }

        // There is space for it, no packet is read if there isn't
        self.respond(released.response)
    }

    /// Updates the state for a packet received, returning whether it must be delivered to the application.
    ///
    /// # Errors
    ///
    /// See [`Session::handle`], the connection must be closed.
    pub fn handle(&mut self, packet: &Packet<'_>) -> Result<bool, Error> {
        self.ensure_valid()?;

        let handled = self.session.handle(packet)?;
        self.respond(handled.response)?;

        if handled.freed {
            // Otherwise no one is waiting for it
            self.changed |= self.in_flight >= usize::from(self.options.get_max_inflight().get());
            self.in_flight = self.in_flight.saturating_sub(1);
        }

        Ok(handled.deliver)
    }

    /// Updates the state for a PUBLISH that was too big to be received.
    ///
    /// # Errors
    ///
    /// See [`Session::skip`], the connection must be closed.
    pub fn skip(&mut self, publish: &SkippedPublish) -> Result<(), Error> {
        self.ensure_valid()?;

        let response = self.session.skip(publish)?;

        self.respond(response)
    }

    /// Adds a response, or keeps it until there is space in the buffer.
    fn respond(&mut self, response: Option<Response>) -> Result<(), Error> {
        // Nothing can be sent after the DISCONNECT, but the packets received can still be delivered
        let Some(response) = response.filter(|_| !self.traffic.finished) else {
            return Ok(());
        };

        self.traffic.responses.push_back(response)?;

        self.add_responses()
    }

    /// Some bytes were received, so the Server is alive.
    pub fn progress(&mut self) {
        if let Some(liveness) = &mut self.traffic.liveness {
            liveness.progress();
        }
    }

    /// Returns when the connection is dead, see [`Liveness::deadline`].
    #[must_use]
    pub fn deadline(&self) -> Option<I> {
        self.traffic.liveness.as_ref().and_then(Liveness::deadline)
    }

    /// Returns when [`ClientState::tick`] must be called.
    #[must_use]
    pub fn next_tick(&self) -> Option<I> {
        self.traffic.next_tick
    }

    /// Sends a PINGREQ if it's needed, it does nothing before the next tick.
    ///
    /// # Errors
    ///
    /// If the PINGREQ can't be encoded, the connection must be closed.
    pub fn tick(&mut self, now: I) -> Result<(), Error> {
        let traffic = &mut self.traffic;

        let Some(liveness) = &mut traffic.liveness else {
            return Ok(());
        };
        if traffic.next_tick.is_none_or(|tick| now < tick) {
            return Ok(());
        }

        // Only one PINGREQ is needed if the application didn't call `recv` for a while
        traffic.next_tick = Some(now + liveness.interval());

        if !liveness.tick(core::mem::take(&mut traffic.sent)) {
            return Ok(());
        }
        liveness.pinged(now);

        // It's not needed if the socket is full. The Server must read the bytes, or the connection is
        // dead like without an answer.
        //
        // Nothing can be sent after the DISCONNECT.
        if traffic.finished || (traffic.blocked && traffic.flushed < traffic.end) {
            return Ok(());
        }

        traffic.ping = true;

        self.add_responses()
    }
}

/// Operations to connect.
impl<T, Q, I, H> ClientState<T, Q, I, H>
where
    T: Store,
    Q: PkidQueue,
    I: Copy + PartialOrd + Add<Duration, Output = I>,
    H: Handle,
{
    /// Checks that the CONNECT is valid, and it can be sent with the packets stored.
    ///
    /// # Errors
    ///
    /// If it's not valid or too big, or the store has the session of another client id.
    pub fn check_connect(&self, connect: &ConnectBuilder<'_>) -> Result<(), Error> {
        self.ensure_valid()?;
        self.session.check_session(connect)?;
        self.options.check_send_size::<Connect, _>(connect)?;

        Connect::write(&mut Sink, connect).map(drop)
    }

    /// Starts a new connection, adding the CONNECT to the empty buffer.
    ///
    /// The bytes of the previous one are discarded, and the packets stored are sent again after
    /// [`ClientState::finish_connect`].
    ///
    /// # Errors
    ///
    /// If it's still connected, it was closed by the application, or the store failed.
    pub fn start_connect(
        &mut self,
        connect: &ConnectBuilder<'_>,
        consumer: &mut Consumer<H>,
    ) -> Result<Position, Error> {
        self.ensure_valid()?;
        let status = self.status.start()?;

        self.session.reset()?;
        self.pkid_released();

        self.traffic = Traffic::new();
        self.tx.reset(consumer);
        if self.tx.capacity() != self.capacity {
            self.tx.resize(consumer, self.capacity);
        }

        let grant = encode::<Connect, _, _>(&mut self.tx, connect)?.ok_or_else(no_space)?;
        self.traffic.commit(grant);
        self.set_status(status);

        Ok(self.end())
    }

    /// The Server accepted the CONNECT, the packets stored are sent before any other one.
    ///
    /// # Errors
    ///
    /// If it's not the current connection, or see [`Session::connected`]. The connection must be closed.
    pub fn finish_connect(
        &mut self,
        epoch: u64,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
        now: I,
    ) -> Result<(), Error> {
        self.ensure_valid()?;
        let status = self.status.accept(epoch)?;

        let Resumed {
            discarded,
            in_flight,
        } = self.session.connected(connect, connack)?;
        if discarded > 0 {
            warn!(
                "the session was lost, discarded {} messages not acknowledged",
                discarded
            );
        }

        // All of them are sent again
        self.in_flight = in_flight;
        self.traffic.resending = self.in_flight > 0;

        let liveness = Liveness::new(connect.get_keepalive());
        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        self.traffic.next_tick = liveness.as_ref().map(|liveness| now + liveness.interval());
        self.traffic.liveness = liveness;
        self.set_status(status);

        Ok(())
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::cell::Cell;

    use mcutt_core::bip_buffer::{ArrayBuffer, HeapBuffer};
    use mcutt_core::bytes::Decode;
    use mcutt_packets::v3::connect::KeepAlive;
    use mcutt_packets::v3::publish::builder::PublishQos;
    use mcutt_packets::v3::subscribe::topic::RequestedQos;
    use mcutt_store::{EntryRef, EntryState, MemoryStore};
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::SendBuffer;

    type Queue = VecDeque<NonZero<u16>>;
    type Heap = Arc<HeapBuffer>;
    type TestState<T = MemoryStore> = ClientState<T, Queue, Duration, Heap>;

    const KEEP_ALIVE: u16 = 10;

    /// Client that writes to a vector instead of a socket.
    struct Client<T = MemoryStore>
    where
        T: Store,
    {
        state: TestState<T>,
        consumer: Consumer<Heap>,
        sent: Vec<u8>,
    }

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    fn connect() -> ConnectBuilder<'static> {
        ConnectBuilder::create("client")
            .unwrap()
            .keepalive(KeepAlive::from(KEEP_ALIVE))
    }

    fn connack(session_present: bool) -> ConnAck {
        *ConnAck::consume(&[0x20, 2, session_present.into(), 0]).unwrap()
    }

    impl Client {
        fn new(options: Options) -> Self {
            Self::with_store(MemoryStore::new(), options)
        }

        fn connected(options: Options) -> Self {
            let mut client = Self::new(options);
            client.connect();

            client
        }
    }

    impl<T: Store> Client<T> {
        fn with_store(store: T, options: Options) -> Self {
            let (tx, consumer) =
                HeapBuffer::with_capacity(options.send_buffer_size().unwrap()).into_split();

            Self {
                state: TestState::new(store, options, tx).unwrap(),
                consumer,
                sent: Vec::new(),
            }
        }

        /// The Server has the session after the first connection.
        fn connect(&mut self) {
            let session_present = self
                .state
                .session
                .store
                .session(|client_id| client_id.is_some())
                .unwrap();

            self.connect_with(session_present);
        }

        fn connect_with(&mut self, session_present: bool) {
            let connect = connect();
            let position = self
                .state
                .start_connect(&connect, &mut self.consumer)
                .unwrap();
            self.flush();
            self.state
                .finish_connect(
                    position.epoch(),
                    &connect,
                    &connack(session_present),
                    secs(0),
                )
                .unwrap();
            self.sent.clear();
        }

        fn lose(&mut self) {
            assert!(self.state.lose(self.state.status().epoch()));
        }

        /// Writes at most some bytes, then the socket is full.
        fn write(&mut self, mut max: usize) {
            self.state.fill(&mut self.consumer).unwrap();

            while max > 0 && !self.consumer.read().is_empty() {
                let accepted = max.min(self.consumer.read().len());
                self.sent.extend(&self.consumer.read()[..accepted]);
                max -= accepted;

                let written = Written {
                    accepted,
                    progress: true,
                    blocked: max == 0,
                };
                self.state.written(&mut self.consumer, written);
                self.state.fill(&mut self.consumer).unwrap();
            }

            self.state.finish_write();
        }

        fn flush(&mut self) {
            self.write(usize::MAX);
        }

        /// Returns the packets sent, only their type and flags with the payload or the identifier.
        fn take_sent(&mut self) -> Vec<(u8, Vec<u8>)> {
            let sent = core::mem::take(&mut self.sent);

            let mut bytes = &sent[..];
            let mut packets = Vec::new();
            while let [header, len, rest @ ..] = bytes {
                assert!(*len < 128, "only small packets");
                let (packet, rest) = rest.split_at((*len).into());
                // The topic is always one byte
                let start = match header & 0b1111_0110 {
                    0x30 => 3,
                    0x32 | 0x34 => 5,
                    _ => 0,
                };
                packets.push((*header, packet[start..].to_vec()));
                bytes = rest;
            }

            packets
        }

        fn reserve(&mut self) -> NonZero<u16> {
            self.state.reserve_pkid().unwrap()
        }

        fn publish(&mut self, publish: &PublishBuilder<'_>) -> Poll<Result<Position, Error>> {
            self.state.poll_publish(publish, Unavailable::Wait)
        }

        fn receive(&mut self, header: u8, pkid: NonZero<u16>) -> bool {
            let [msb, lsb] = pkid.get().to_be_bytes();

            self.state.start_recv().unwrap();
            self.state
                .handle(&Packet::consume(&[header, 2, msb, lsb]).unwrap())
                .unwrap()
        }

        fn entry(&self, pkid: NonZero<u16>) -> Option<EntryState> {
            self.state.session.store.state(pkid).unwrap()
        }
    }

    fn qos1(pkid: NonZero<u16>, payload: &[u8]) -> PublishBuilder<'_> {
        PublishBuilder::new("t", payload).qos(PublishQos::AtLeastOnce { pkid, dup: false })
    }

    fn qos2(pkid: NonZero<u16>, payload: &[u8]) -> PublishBuilder<'_> {
        PublishBuilder::new("t", payload).qos(PublishQos::ExactlyOnce { pkid, dup: false })
    }

    fn ready<O>(poll: Poll<Result<O, Error>>) -> O {
        match poll {
            Poll::Ready(res) => res.unwrap(),
            Poll::Pending => panic!("still waiting"),
        }
    }

    /// The packet is in the buffer, without waiting for it to be written.
    fn added(poll: Poll<Result<Position, Error>>) {
        let _ = ready(poll);
    }

    fn error<O>(poll: Poll<Result<O, Error>>) -> ErrorKind {
        match poll {
            Poll::Ready(Err(err)) => err.kind(),
            Poll::Ready(Ok(_)) => panic!("not an error"),
            Poll::Pending => panic!("still waiting"),
        }
    }

    /// The biggest packet is 20 bytes and the buffer 40.
    fn small() -> Options {
        Options::new()
            .max_send_size(20)
            .send_buffer(SendBuffer::MIN)
    }

    #[test]
    fn publish_waits_for_a_connection() {
        let mut client = Client::new(Options::new());
        let pkid = client.reserve();

        // Before the first one, and after it's lost
        for _ in 0..2 {
            assert!(client.publish(&qos1(pkid, b"a")).is_pending());
            // Nothing is stored
            assert_eq!(client.entry(pkid), Some(EntryState::Reserved));

            client.connect();
            client.lose();
        }

        // An invalid one doesn't wait
        let other = NonZero::new(9).unwrap();
        assert_eq!(
            error(client.publish(&qos1(other, b"a"))),
            ErrorKind::Invalid
        );
        let big = [0; Options::DEFAULT_MAX_SEND_SIZE];
        assert_eq!(
            error(client.publish(&qos1(pkid, &big))),
            ErrorKind::PacketTooBig
        );

        let invalid = PublishBuilder::new("t/#", b"a");
        let invalid = invalid.qos(PublishQos::AtLeastOnce { pkid, dup: false });
        assert!(matches!(client.publish(&invalid), Poll::Ready(Err(_))));

        // It never waits if no one can connect in the meantime
        let publish = qos1(pkid, b"a");
        let res = client.state.poll_publish(&publish, Unavailable::Fail);
        assert_eq!(error(res), ErrorKind::Closed);
        let qos0 = PublishBuilder::new("t", b"a");
        assert_eq!(error(client.publish(&qos0)), ErrorKind::Closed);

        client.connect();
        assert!(client.state.take_changed());
        let position = ready(client.publish(&publish));
        assert_eq!(client.entry(pkid), Some(EntryState::PubAck));
        assert!(client.state.poll_written(position).is_pending());
        client.flush();
        ready(client.state.poll_written(position));
        assert_eq!(client.take_sent(), [(0x32, b"a".to_vec())]);
    }

    #[test]
    fn waiting_fails_without_a_reader_or_when_closed() {
        let mut client = Client::connected(Options::new().max_inflight(NonZero::<u16>::MIN));
        let first = client.reserve();
        let second = client.reserve();
        added(client.publish(&qos1(first, b"a")));
        assert!(client.publish(&qos1(second, b"b")).is_pending());

        client.state.drop_reader();
        assert!(client.state.take_changed());
        assert_eq!(
            error(client.publish(&qos1(second, b"b"))),
            ErrorKind::Invalid
        );
        client.lose();
        assert_eq!(
            error(client.publish(&qos1(second, b"b"))),
            ErrorKind::Closed
        );

        let mut client = Client::new(Options::new());
        let pkid = client.reserve();
        assert!(client.publish(&qos1(pkid, b"a")).is_pending());
        assert!(client.state.close());
        assert_eq!(error(client.publish(&qos1(pkid, b"a"))), ErrorKind::Closed);
        assert!(!client.state.close());
    }

    #[test]
    fn inflight_is_limited() {
        let mut client = Client::connected(Options::new().max_inflight(NonZero::<u16>::MIN));
        let first = client.reserve();
        let second = client.reserve();
        added(client.publish(&qos1(first, b"a")));
        client.flush();
        client.state.take_changed();

        let publish = qos1(second, b"b");
        assert!(client.publish(&publish).is_pending());
        let res = client.state.poll_publish(&publish, Unavailable::Fail);
        assert_eq!(error(res), ErrorKind::MaxInflight);
        // Only a new one needs a slot
        added(client.publish(&PublishBuilder::new("t", b"0")));
        let dup = PublishBuilder::new("t", b"a").qos(PublishQos::AtLeastOnce {
            pkid: first,
            dup: true,
        });
        added(client.publish(&dup));

        assert!(client.receive(0x40, first));
        assert!(client.state.take_changed());
        added(client.publish(&publish));
        assert_eq!(client.state.in_flight, 1);
    }

    /// The limit is not needed for them, but they are counted.
    #[test]
    fn stored_packets_are_in_flight() {
        let mut client = Client::connected(Options::new());
        for _ in 0..3 {
            let pkid = client.reserve();
            added(client.publish(&qos1(pkid, b"a")));
        }

        let options = Options::new().max_inflight(NonZero::new(2).unwrap());
        let mut client = Client::with_store(client.state.into_store(), options);
        client.connect();
        client.flush();
        assert_eq!(client.take_sent().len(), 3);

        let pkid = client.reserve();
        for acked in 1..=2 {
            assert!(client.publish(&qos1(pkid, b"b")).is_pending());
            client.receive(0x40, NonZero::new(acked).unwrap());
        }
        added(client.publish(&qos1(pkid, b"b")));
    }

    #[test]
    fn waits_for_space() {
        let mut client = Client::connected(small());
        client.flush();

        // 10 bytes each
        let qos0 = PublishBuilder::new("t", b"12345");
        for _ in 0..4 {
            added(client.publish(&qos0));
        }
        let pkid = client.reserve();
        let publish = qos1(pkid, b"1234567890");
        assert!(client.publish(&publish).is_pending());
        assert_eq!(client.entry(pkid), Some(EntryState::Reserved));
        let filters = [SubscribeFilter {
            topic: "t",
            qos: RequestedQos::AtMostOnce,
        }];
        assert!(client.state.poll_subscribe(&filters).is_pending());
        // No identifier is used while waiting
        assert_eq!(client.reserve().get(), pkid.get() + 1);
        assert!(client.state.poll_disconnect().is_pending());

        client.state.take_changed();
        client.write(20);
        assert!(client.state.take_changed());
        added(client.publish(&publish));
        client.flush();
        let sent = client.take_sent();
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[4], (0x32, b"1234567890".to_vec()));
    }

    #[test]
    fn responses_wait_for_space_and_are_sent_first() {
        let mut client = Client::connected(small());
        client.flush();
        let pkid = client.reserve();
        added(client.publish(&qos2(pkid, b"a")));
        client.flush();
        client.take_sent();

        let qos0 = PublishBuilder::new("t", b"12345");
        for _ in 0..4 {
            added(client.publish(&qos0));
        }

        // PUBREC, the PUBREL doesn't fit
        assert!(client.receive(0x50, pkid));
        assert_eq!(client.state.traffic.responses.len(), 0);
        client.state.start_recv().unwrap();
        assert_eq!(client.state.traffic.responses.len(), 1);
        assert!(client.state.can_read());
        client.write(1);
        // Smaller, but the response is before it
        client.write(9);
        assert!(client.state.has_output());
        client.flush();
        added(client.publish(&qos0));
        client.flush();
        let headers: Vec<_> = client
            .take_sent()
            .iter()
            .map(|(header, _)| *header)
            .collect();
        assert_eq!(headers, [0x30, 0x30, 0x30, 0x30, 0x62, 0x30]);
        assert!(!client.state.has_output());
    }

    #[test]
    fn reader_stops_with_too_many_responses() {
        let mut client = Client::connected(small());
        client.flush();
        let id = NonZero::new(7).unwrap();

        // PUBREL
        let mut received = 0;
        while client.state.can_read() {
            client.receive(0x62, id);
            received += 1;
        }
        assert_eq!(received, <VecDeque<NonZero<u16>>>::MAX_RESPONSES + 10);

        client.flush();
        assert!(client.state.can_read());
        assert_eq!(client.sent.len(), 4 * received);
    }

    #[test]
    fn resend_is_in_order_and_before_the_new_ones() {
        let mut client = Client::connected(small());
        client.flush();

        let mut pkids = Vec::new();
        for payload in 0..20_u8 {
            let pkid = client.reserve();
            added(client.publish(&qos1(pkid, &[payload; 10])));
            pkids.push(pkid);
            client.flush();
        }
        client.take_sent();
        client.lose();
        client.connect();

        // They don't fit all together in the buffer
        let new = client.reserve();
        client.state.fill(&mut client.consumer).unwrap();
        assert!(client.state.traffic.resending);
        assert!(client.publish(&qos1(new, b"new")).is_pending());

        client.flush();
        added(client.publish(&qos1(new, b"new")));
        client.flush();
        let mut expected: Vec<_> = (0..20_u8)
            .map(|payload| (0x3A, vec![payload; 10]))
            .collect();
        expected.push((0x32, b"new".to_vec()));
        assert_eq!(client.take_sent(), expected);
    }

    /// The limit was higher when it was stored.
    #[test]
    fn resend_bigger_than_the_buffer() {
        let mut client = Client::connected(Options::new());
        let payload = [7; 100];
        for _ in 0..2 {
            let pkid = client.reserve();
            added(client.publish(&qos1(pkid, &payload)));
        }

        let mut client = Client::with_store(client.state.into_store(), small());
        client.connect();
        client.flush();
        let expected = (0x3A, payload.to_vec());
        assert_eq!(client.take_sent(), [expected.clone(), expected]);
        assert!(client.state.tx.capacity() > 100);

        client.receive(0x40, NonZero::<u16>::MIN);
        client.lose();
        client.connect();
        assert_eq!(client.state.tx.capacity(), 40);
        client.flush();
        assert_eq!(client.take_sent().len(), 1);
    }

    /// Without an allocator it's an error, instead of waiting forever.
    #[test]
    fn fixed_buffer() {
        let mut buffer = ArrayBuffer::<40>::new();
        let (tx, mut consumer) = buffer.split();
        let options = Options::new().max_send_size(40);
        let mut state =
            ClientState::<_, Queue, Duration, _>::new(MemoryStore::new(), options, tx).unwrap();

        let connect = connect();
        let mut sent = Vec::new();
        let mut flush = |state: &mut ClientState<_, _, _, _>, consumer: &mut Consumer<_>| {
            state.fill(consumer)?;
            while !consumer.read().is_empty() {
                sent.push(consumer.read().len());
                let written = Written {
                    accepted: consumer.read().len(),
                    progress: true,
                    blocked: false,
                };
                state.written(consumer, written);
                state.fill(consumer)?;
            }

            Ok::<_, Error>(())
        };

        let position = state.start_connect(&connect, &mut consumer).unwrap();
        flush(&mut state, &mut consumer).unwrap();
        state
            .finish_connect(position.epoch(), &connect, &connack(false), secs(0))
            .unwrap();
        flush(&mut state, &mut consumer).unwrap();

        // As big as the buffer, whatever was sent before
        for len in [3, 33, 5, 33] {
            let payload = vec![0; len];
            let pkid = state.reserve_pkid().unwrap();
            added(state.poll_publish(&qos1(pkid, &payload), Unavailable::Wait));
            flush(&mut state, &mut consumer).unwrap();
        }
        assert!(state.lose(1));
        let _ = state.start_connect(&connect, &mut consumer).unwrap();
        flush(&mut state, &mut consumer).unwrap();
        state
            .finish_connect(2, &connect, &connack(true), secs(0))
            .unwrap();
        flush(&mut state, &mut consumer).unwrap();
        assert_eq!(sent.iter().filter(|len| **len == 40).count(), 4);

        let mut buffer = ArrayBuffer::<30>::new();
        let (tx, mut consumer) = buffer.split();
        let mut state =
            ClientState::<_, Queue, Duration, _>::new(state.into_store(), options, tx).unwrap();
        let _ = state.start_connect(&connect, &mut consumer).unwrap();
        let len = consumer.read().len();
        consumer.release(len);
        state
            .finish_connect(1, &connect, &connack(true), secs(0))
            .unwrap();
        // The first one fits
        state.fill(&mut consumer).unwrap();
        let len = consumer.read().len();
        consumer.release(len);
        let err = state.fill(&mut consumer).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);
    }

    /// Store that can fail to change the entries, and counts how many are read.
    #[derive(Default)]
    struct FailingStore {
        store: MemoryStore,
        reads: Cell<usize>,
        fail: bool,
    }

    impl FailingStore {
        fn check(&self) -> Result<(), Error> {
            if self.fail {
                return Err(Error::new(ErrorKind::Store, "test"));
            }

            Ok(())
        }
    }

    impl Store for FailingStore {
        fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
            self.store.reserve()
        }

        fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
            self.store.state(pkid)
        }

        fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
        where
            F: FnOnce(Option<EntryRef<'_>>) -> R,
        {
            self.reads.set(self.reads.get() + 1);
            self.store.get(pkid, f)
        }

        fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
            self.check()?;
            self.store.set(pkid, entry)
        }

        fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
            self.store.remove(pkid)
        }

        fn retain<F>(&mut self, f: F) -> Result<(), Error>
        where
            F: FnMut(EntryState) -> bool,
        {
            self.store.retain(f)
        }

        fn unacked<F>(&self, f: F) -> Result<(), Error>
        where
            F: FnMut(NonZero<u16>) -> Result<(), Error>,
        {
            self.store.unacked(f)
        }

        fn session<F, R>(&self, f: F) -> Result<R, Error>
        where
            F: FnOnce(Option<&str>) -> R,
        {
            self.store.session(f)
        }

        fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
            self.store.set_session(client_id)
        }

        fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
            self.store.is_received(pkid)
        }

        fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
            self.check()?;
            self.store.insert_received(pkid)
        }

        fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
            self.store.remove_received(pkid)
        }

        fn clear_received(&mut self) -> Result<(), Error> {
            self.store.clear_received()
        }
    }

    /// Also if it's sent one byte at a time, a packet is read again only once if there was no space for it.
    #[test]
    fn packets_are_read_only_to_send_them_again() {
        const COUNT: usize = 20;

        let options = small().max_inflight(NonZero::new(64).unwrap());
        let mut client = Client::with_store(FailingStore::default(), options);
        client.connect();
        let reads = |client: &Client<FailingStore>| client.state.session.store.reads.get();

        for _ in 0..=COUNT {
            let pkid = client.reserve();
            added(client.publish(&qos1(pkid, b"1234567890")));
            client.flush();
        }
        client.receive(0x40, NonZero::<u16>::MIN);
        assert_eq!(reads(&client), 0);

        client.lose();
        client.connect();
        client.take_sent();
        while client.state.traffic.resending {
            client.write(1);
        }
        client.flush();

        assert_eq!(client.take_sent().len(), COUNT);
        assert!(reads(&client) <= 2 * COUNT, "{} reads", reads(&client));
    }

    #[test]
    fn nothing_is_sent_if_it_is_not_stored() {
        let mut client = Client::with_store(FailingStore::default(), Options::new());
        client.connect();
        client.flush();
        // PUBLISH with QoS 2
        client.state.start_recv().unwrap();
        let packet = Packet::consume(&[0x34, 5, 0, 1, b't', 0, 9]).unwrap();
        assert!(client.state.handle(&packet).unwrap());
        let Packet::Publish(received) = packet else {
            panic!("not a PUBLISH");
        };
        let ack = received.ack().unwrap();

        let pkid = client.reserve();
        client.state.session.store.fail = true;
        assert_eq!(error(client.publish(&qos1(pkid, b"a"))), ErrorKind::Store);
        assert_eq!(error(client.state.poll_ack(ack)), ErrorKind::Store);
        let filters = [SubscribeFilter {
            topic: "t",
            qos: RequestedQos::AtMostOnce,
        }];
        assert_eq!(
            error(client.state.poll_subscribe(&filters)),
            ErrorKind::Store
        );
        client.flush();
        assert_eq!(client.sent, b"");
        assert_eq!(client.entry(pkid), Some(EntryState::Reserved));
        assert_eq!(client.state.in_flight, 0);

        // They can be tried again
        client.state.session.store.fail = false;
        added(client.publish(&qos1(pkid, b"a")));
        added(client.state.poll_ack(ack));
        let (subscribe, _) = ready(client.state.poll_subscribe(&filters));
        assert_eq!(subscribe.get(), pkid.get() + 1);
        client.flush();
        assert_eq!(client.take_sent().len(), 3);
    }

    /// The PUBREL is sent only when the application handled the PUBREC, and it's stored.
    #[test]
    fn pubrel_is_sent_by_the_next_recv() {
        let mut client = Client::with_store(FailingStore::default(), Options::new());
        client.connect();
        let pkid = client.reserve();
        added(client.publish(&qos2(pkid, b"a")));
        client.flush();
        client.take_sent();

        assert!(client.receive(0x50, pkid));
        client.flush();
        assert_eq!(client.sent, b"");
        assert_eq!(client.entry(pkid), Some(EntryState::PubRec));

        client.state.session.store.fail = true;
        assert!(client.state.start_recv().is_err());
        client.flush();
        assert_eq!(client.sent, b"");
        assert_eq!(client.entry(pkid), Some(EntryState::PubRec));

        client.state.session.store.fail = false;
        for _ in 0..2 {
            client.state.start_recv().unwrap();
        }
        client.flush();
        assert_eq!(client.sent, [0x62, 2, 0, 1]);
        assert_eq!(client.entry(pkid), Some(EntryState::PubComp));
        assert_eq!(client.state.in_flight, 1);
    }

    /// The packets are discarded, and the slots are free for the ones that are waiting.
    #[test]
    fn lost_session_frees_the_slots() {
        let mut client = Client::connected(Options::new().max_inflight(NonZero::<u16>::MIN));
        let sent = client.reserve();
        let waiting = client.reserve();
        added(client.publish(&qos1(sent, b"sent")));
        client.lose();
        assert!(client.publish(&qos1(waiting, b"waiting")).is_pending());

        client.connect_with(false);
        assert_eq!(client.state.in_flight, 0);
        assert!(!client.state.has_output());
        assert_eq!(client.entry(sent), None);
        added(client.publish(&qos1(waiting, b"waiting")));
        client.flush();
        assert_eq!(client.take_sent(), [(0x32, b"waiting".to_vec())]);
    }

    /// An invalid packet is neither stored nor sent.
    #[test]
    fn nothing_is_stored_if_it_is_not_valid() {
        let mut client = Client::connected(Options::new());
        client.flush();
        let pkid = client.reserve();

        let publish =
            PublishBuilder::new("t/#", b"").qos(PublishQos::AtLeastOnce { pkid, dup: false });
        assert!(matches!(client.publish(&publish), Poll::Ready(Err(_))));
        assert_eq!(client.entry(pkid), Some(EntryState::Reserved));
        assert!(matches!(
            client.state.poll_subscribe(&[]),
            Poll::Ready(Err(_))
        ));
        assert_eq!(client.reserve().get(), pkid.get() + 1);
        client.flush();
        assert_eq!(client.sent, b"");
    }

    #[test]
    fn unsubscribe_uses_the_new_identifier() {
        let mut client = Client::connected(Options::new());
        client.flush();
        client.reserve();

        let mut packet = UnsubscribeBuilder::new(NonZero::<u16>::MIN, ["t"]);
        let (pkid, _) = ready(client.state.poll_unsubscribe(&mut packet));
        assert_eq!(pkid.get(), 2);
        client.flush();
        assert_eq!(client.sent, [0xA2, 5, 0, 2, 0, 1, b't']);
    }

    #[test]
    fn nothing_is_sent_after_the_disconnect() {
        let mut client = Client::connected(Options::new());
        client.flush();
        let position = ready(client.state.poll_disconnect()).unwrap();
        let qos0 = PublishBuilder::new("t", b"a");
        assert_eq!(error(client.publish(&qos0)), ErrorKind::Closed);
        assert_eq!(error(client.state.poll_disconnect()), ErrorKind::Closed);
        // The PUBREL is delivered without a response
        assert!(client.receive(0x62, NonZero::<u16>::MIN));

        // Neither is a PINGREQ
        client.state.tick(secs(5)).unwrap();
        client.state.tick(secs(10)).unwrap();

        client.flush();
        assert_eq!(client.sent, [0xE0, 0]);
        // Or who writes would never stop
        assert!(!client.state.has_output());
        client.state.close();
        // It was written before closing the connection
        ready(client.state.poll_written(position));

        let mut client = Client::new(Options::new());
        assert_eq!(error(client.state.poll_disconnect()), ErrorKind::Invalid);
        client.connect();
        client.lose();
        assert_eq!(ready(client.state.poll_disconnect()), None);
        assert_eq!(client.state.state(), State::Closed);
        let res = client.state.start_connect(&connect(), &mut client.consumer);
        assert_eq!(res.unwrap_err().kind(), ErrorKind::Closed);
    }

    /// The bytes accepted are written only when the socket is not full anymore.
    #[test]
    fn written_waits_for_the_bytes_accepted() {
        let mut client = Client::connected(Options::new());
        client.flush();
        let position = ready(client.publish(&PublishBuilder::new("t", b"a")));

        let mut written = Written {
            accepted: client.consumer.read().len(),
            progress: false,
            blocked: true,
        };
        client.state.written(&mut client.consumer, written);
        assert!(client.state.poll_written(position).is_pending());
        assert!(client.state.has_output());

        written.accepted = 0;
        written.blocked = false;
        client.state.written(&mut client.consumer, written);
        ready(client.state.poll_written(position));
        assert!(!client.state.has_output());

        // Of another connection
        client.lose();
        client.connect();
        assert_eq!(
            error(client.state.poll_written(position)),
            ErrorKind::Closed
        );
    }

    #[test]
    fn keep_alive() {
        let mut client = Client::connected(Options::new());
        client.flush();
        assert_eq!(client.state.next_tick(), Some(secs(5)));

        // The CONNECT was sent
        client.state.progress();
        client.state.tick(secs(4)).unwrap();
        client.state.tick(secs(5)).unwrap();
        client.flush();
        assert_eq!(client.sent, b"");
        assert_eq!(client.state.next_tick(), Some(secs(10)));

        client.state.tick(secs(10)).unwrap();
        client.flush();
        assert_eq!(client.sent, [0xC0, 0]);
        assert_eq!(client.state.deadline(), Some(secs(20)));
        client.state.progress();
        assert_eq!(client.state.deadline(), None);
    }

    #[test]
    fn ping_is_not_needed_if_the_socket_is_full() {
        let mut client = Client::connected(small());
        client.flush();
        let qos0 = PublishBuilder::new("t", b"12345");
        added(client.publish(&qos0));

        // Full since a long time
        client.write(1);
        client.state.tick(secs(5)).unwrap();
        client.state.tick(secs(10)).unwrap();
        assert!(!client.state.traffic.ping);
        assert_eq!(client.state.deadline(), Some(secs(20)));
        // The Server reads, so it's alive
        client.write(1);
        assert_eq!(client.state.deadline(), None);
        client.flush();
        assert_eq!(client.take_sent().len(), 1);

        // Without space, but the socket is not full
        for _ in 0..4 {
            added(client.publish(&qos0));
        }
        client.state.traffic.sent = false;
        client.state.tick(secs(15)).unwrap();
        assert!(client.state.traffic.ping);
        client.flush();
        assert_eq!(client.take_sent().last().unwrap().0, 0xC0);
    }

    #[test]
    fn waits_for_a_packet_identifier() {
        let mut client = Client::connected(Options::new());
        client.flush();
        let first = client.reserve();
        for _ in 1..u16::MAX {
            client.reserve();
        }
        client.state.take_changed();

        assert!(client.state.poll_reserve_pkid().is_pending());
        client.state.release_pkid(first).unwrap();
        assert!(client.state.take_changed());
        assert_eq!(ready(client.state.poll_reserve_pkid()), first);

        // None can be released
        client.lose();
        assert_eq!(
            error(client.state.poll_reserve_pkid()),
            ErrorKind::OutOfRange
        );
    }

    #[test]
    fn poisoned() {
        let mut client = Client::connected(Options::new());
        client.state.take_changed();
        client.state.poison();
        assert!(client.state.take_changed());

        assert!(client.state.reserve_pkid().is_err());
        assert!(client.state.start_recv().is_err());
        let qos0 = PublishBuilder::new("t", b"a");
        assert_eq!(error(client.publish(&qos0)), ErrorKind::Invalid);
        // It can still be closed
        assert!(client.state.close());
    }
}
