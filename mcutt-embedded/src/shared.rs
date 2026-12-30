//! State shared by the halves of a connection.
//!
//! It's locked only for short operations, never while waiting. The packets are encoded in the
//! [`TxBuffer`], and then written to the socket. If a future is dropped while it's writing, the bytes
//! left stay in the buffer and are written before the next packet.

use core::cell::RefCell;
use core::future::poll_fn;
use core::num::NonZero;
use core::ops::Add;
use core::pin::pin;
use core::task::Poll;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::waitqueue::MultiWakerRegistration;
use embassy_time::{Duration, Instant, TimeoutError, with_deadline};
use embedded_io_async::Write;
use heapless::Deque;
use mcutt_core::bytes::{Encode, ErrorKind, Sink, SliceWriter};
use mcutt_core::logging::{debug, warn};
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::ping::PingReq;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, Response};
use mcutt_session::{
    Liveness, Options, Resend, Session, State as ConnState, Status, closed_error, write_chunk,
};

use crate::{BoundedStore, Error, WriterHalf};

type MqttError = mcutt_core::bytes::Error;

/// Responses that can wait to be written, no other packet is read when they are more.
const MAX_RESPONSES: usize = 16;
/// Futures that are woken up without polling the other ones.
const MAX_WAKERS: usize = 8;

/// Clock of the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Time(pub(crate) Instant);

impl Time {
    pub(crate) fn now() -> Self {
        Self(Instant::now())
    }
}

impl Add<core::time::Duration> for Time {
    type Output = Self;

    fn add(self, duration: core::time::Duration) -> Self {
        let time = Duration::try_from(duration)
            .ok()
            .and_then(|duration| self.0.checked_add(duration));

        Self(time.unwrap_or(Instant::MAX))
    }
}

/// Drops the future after the timeout. It can be [`Duration::MAX`], to wait forever.
pub(crate) async fn with_timeout<F>(timeout: Duration, future: F) -> Result<F::Output, TimeoutError>
where
    F: Future,
{
    let deadline = Instant::now().checked_add(timeout).unwrap_or(Instant::MAX);

    with_deadline(deadline, future).await
}

/// Encoded packets to write to the socket.
#[derive(Debug)]
pub(crate) struct TxBuffer<const TX: usize> {
    buf: [u8; TX],
    len: usize,
    /// Bytes of the buffer already written.
    written: usize,
    /// Bytes were written after the last flush.
    unflushed: bool,
}

impl<const TX: usize> TxBuffer<TX> {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0; TX],
            len: 0,
            written: 0,
            unflushed: false,
        }
    }

    /// Discards all the bytes, for a new connection.
    pub(crate) fn reset(&mut self) {
        self.len = 0;
        self.written = 0;
        self.unflushed = false;
    }

    fn is_empty(&self) -> bool {
        self.written == self.len
    }

    /// Returns the bytes to pass to the next write, they could be only a part of the ones left.
    fn unwritten(&self) -> &[u8] {
        write_chunk(&self.buf[self.written..self.len])
    }

    /// Encodes a packet after the other ones, the buffer is not changed if it's not valid.
    pub(crate) fn push<P, V>(&mut self, value: &V) -> Result<(), MqttError>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        if self.is_empty() {
            self.len = 0;
            self.written = 0;
        }

        let mut writer = SliceWriter::new(&mut self.buf[self.len..]);
        P::write_sync(&mut writer, value)?;
        self.len += writer.written();

        Ok(())
    }

    /// Writes all the bytes, without checking the state of the connection.
    pub(crate) async fn write_all<W>(&mut self, writer: &mut W) -> Result<(), Error>
    where
        W: Write,
    {
        while !self.is_empty() {
            let written = writer
                .write(self.unwritten())
                .await
                .map_err(|error| Error::io(&error))?;

            self.advance(written)?;
        }

        writer.flush().await.map_err(|error| Error::io(&error))?;
        self.unflushed = false;

        Ok(())
    }

    fn advance(&mut self, written: usize) -> Result<(), Error> {
        if written == 0 {
            return Err(Error::Io(embedded_io_async::ErrorKind::WriteZero));
        }

        self.written = self.len.min(self.written + written);
        self.unflushed = true;

        Ok(())
    }
}

/// State of a single connection, it's reset for every new one.
#[derive(Debug, Default)]
struct Traffic {
    /// Detects a dead connection. It's [`None`] before the CONNACK, or if the keep alive is disabled.
    liveness: Option<Liveness<Time>>,
    /// When a PINGREQ could be needed, see [`Liveness::interval`].
    next_tick: Option<Time>,
    /// Responses to the packets received, still to be written.
    responses: Deque<Response, MAX_RESPONSES>,
    /// A PINGREQ must be written.
    ping: bool,
    /// Some of the packets stored could still have to be sent again.
    resend: bool,
    /// There are bytes in the [`TxBuffer`], or in the one of the socket.
    writing: bool,
    /// A packet was sent since the last keep alive tick.
    sent: bool,
    /// The socket was full on the last write.
    blocked: bool,
}

/// State of the client.
#[derive(Debug)]
pub(crate) struct State<T: BoundedStore> {
    pub(crate) session: Session<T, T::Queue>,
    status: Status,
    traffic: Traffic,
    /// Slots taken by the PUBLISH in flight, or that are going to be.
    in_flight: usize,
    max_inflight: usize,
    /// A future is waiting for a packet identifier.
    waiting_pkid: bool,
    /// Futures waiting for the state to change.
    wakers: MultiWakerRegistration<MAX_WAKERS>,
}

impl<T: BoundedStore> State<T> {
    pub(crate) fn state(&self) -> ConnState {
        self.status.state()
    }

    fn is_connected(&self) -> bool {
        self.state() == ConnState::Connected
    }

    /// Returns whether there is something to write.
    fn has_output(&self) -> bool {
        self.traffic.writing
            || self.traffic.resend
            || self.traffic.ping
            || !self.traffic.responses.is_empty()
    }

    /// Returns whether another packet can be read, since its response can be stored.
    pub(crate) fn can_read(&self) -> bool {
        !self.traffic.responses.is_full()
    }

    /// Stores the response to a received packet, if any.
    ///
    /// Nothing is woken up, `recv` writes it after handling the packet.
    pub(crate) fn respond(&mut self, response: Option<Response>) -> Result<(), MqttError> {
        let Some(response) = response else {
            return Ok(());
        };

        debug!("sending response {:?}", response);

        self.traffic
            .responses
            .push_back(response)
            .map_err(|_| MqttError::new(ErrorKind::NotEnoughSpace, "too many responses"))
    }

    /// The Server is alive, see [`Liveness::progress`].
    pub(crate) fn progress(&mut self) {
        if let Some(liveness) = &mut self.traffic.liveness {
            liveness.progress();
        }
    }

    /// Returns when the connection is dead, see [`Liveness::deadline`].
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.traffic
            .liveness
            .as_ref()
            .and_then(Liveness::deadline)
            .map(|deadline| deadline.0)
    }

    /// Returns when [`State::tick`] must be called.
    pub(crate) fn next_tick(&self) -> Option<Instant> {
        self.traffic.next_tick.map(|tick| tick.0)
    }

    /// Sends a PINGREQ if it's needed, it does nothing before the next tick.
    ///
    /// Returns whether there is one to write.
    pub(crate) fn tick(&mut self) -> bool {
        let now = Time::now();

        let Some(liveness) = &mut self.traffic.liveness else {
            return false;
        };
        if self.traffic.next_tick.is_none_or(|tick| now < tick) {
            return false;
        }

        // Only one PINGREQ is needed if the application didn't call `recv` for a while
        self.traffic.next_tick = Some(now + liveness.interval());

        if liveness.tick(core::mem::take(&mut self.traffic.sent)) {
            debug!("sending PINGREQ");

            liveness.pinged(now);
            self.traffic.ping = true;
        }

        self.traffic.ping
    }

    /// Prepares to receive another packet, see [`Session::start_recv`].
    pub(crate) fn start_recv(&mut self) -> Result<(), MqttError> {
        self.state().ensure_connected()?;

        if self.session.start_recv()? {
            self.pkid_released();
        }

        Ok(())
    }

    /// Wakes up the futures that are waiting for a packet identifier.
    fn pkid_released(&mut self) {
        if core::mem::take(&mut self.waiting_pkid) {
            self.wakers.wake();
        }
    }

    /// Frees the slot of a PUBLISH that is not in flight anymore.
    pub(crate) fn free_slot(&mut self) {
        // Otherwise no future is waiting for it
        let was_full = self.in_flight >= self.max_inflight;

        self.in_flight = self.in_flight.saturating_sub(1);

        if was_full {
            self.wakers.wake();
        }
    }

    /// Encodes the next packets in an empty buffer: the responses, then the ones to send again.
    ///
    /// The latter are encoded one at a time.
    fn fill<const TX: usize>(&mut self, tx: &mut TxBuffer<TX>) -> Result<(), MqttError> {
        while let Some(response) = self.traffic.responses.front() {
            match tx.push::<Response, _>(response) {
                Ok(()) => {}
                // Written after the ones in the buffer
                Err(err) if err.kind() == ErrorKind::NotEnoughSpace && !tx.is_empty() => {
                    return Ok(());
                }
                Err(err) => return Err(err),
            }

            self.traffic.responses.pop_front();
        }

        if self.traffic.ping && tx.is_empty() {
            tx.push::<PingReq, _>(&())?;
            self.traffic.ping = false;
        }

        while self.traffic.resend && tx.is_empty() {
            self.traffic.resend = self.session.resend(|packet| match packet {
                Resend::Publish(publish) => tx.push::<Publish, _>(&publish),
                Resend::PubRel(response) => tx.push::<Response, _>(&response),
            })?;
        }

        Ok(())
    }

    fn set_status(&mut self, status: Option<Status>) {
        if let Some(status) = status {
            self.status = status;
            self.wakers.wake();
        }
    }

    /// Stores a PUBLISH with QoS 1 or 2, to send it on the next connection.
    ///
    /// Returns whether the slot was taken.
    fn queue(&mut self, publish: &PublishBuilder<'_>, has_slot: bool) -> Result<bool, MqttError> {
        // An invalid one would make every connection fail
        Publish::write_sync(&mut Sink, publish)?;

        debug!("no connection, storing the PUBLISH");

        self.session.queue(publish, has_slot)
    }
}

/// State shared by the halves of a connection.
pub(crate) struct Shared<M: RawMutex, T: BoundedStore> {
    state: Mutex<M, RefCell<State<T>>>,
    options: Options,
}

/// Slot for a PUBLISH, it's free again when dropped.
struct Slot<'a, M: RawMutex, T: BoundedStore>(&'a Shared<M, T>);

impl<M: RawMutex, T: BoundedStore> Drop for Slot<'_, M, T> {
    fn drop(&mut self) {
        self.0.lock(|state| state.free_slot());
    }
}

impl<M, T> Shared<M, T>
where
    M: RawMutex,
    T: BoundedStore,
{
    pub(crate) fn new(store: T, max_inflight: u16, options: Options) -> Result<Self, MqttError> {
        let session = Session::new(store);
        let in_flight = session.in_flight()?;

        Ok(Self {
            state: Mutex::new(RefCell::new(State {
                session,
                status: Status::new(),
                traffic: Traffic::default(),
                in_flight,
                max_inflight: max_inflight.into(),
                waiting_pkid: false,
                wakers: MultiWakerRegistration::new(),
            })),
            options,
        })
    }

    pub(crate) fn into_store(self) -> T {
        self.state.into_inner().into_inner().session.into_store()
    }

    pub(crate) const fn options(&self) -> &Options {
        &self.options
    }

    /// Locks the state, the closure must not use the shared state again.
    pub(crate) fn lock<R>(&self, f: impl FnOnce(&mut State<T>) -> R) -> R {
        self.state.lock(|state| f(&mut state.borrow_mut()))
    }

    /// Waits until the closure returns a value, it's called when the state changes.
    async fn wait<R>(&self, mut f: impl FnMut(&mut State<T>) -> Option<R>) -> R {
        poll_fn(|cx| {
            self.lock(|state| match f(state) {
                Some(out) => Poll::Ready(out),
                None => {
                    state.wakers.register(cx.waker());

                    Poll::Pending
                }
            })
        })
        .await
    }

    /// Waits until the connection is closed or lost.
    pub(crate) async fn closed(&self) {
        self.wait(|state| (!state.is_connected()).then_some(()))
            .await;
    }

    /// Waits until there is something to write.
    pub(crate) async fn output(&self) {
        self.wait(|state| state.has_output().then_some(())).await;
    }

    /// The connection can't be used anymore, the client can connect again.
    pub(crate) fn lose(&self) {
        self.lock(|state| {
            let status = state.status.lose(state.status.epoch());
            if status.is_some() {
                debug!("connection lost");
            }

            state.set_status(status);
        });
    }

    /// The application closed the connection, the client can't connect again.
    pub(crate) fn close(&self) {
        self.lock(|state| {
            let status = state.status.close();
            state.set_status(status);
        });
    }

    /// Reserves a packet identifier, see [`Sender::reserve_pkid`](crate::Sender::reserve_pkid).
    pub(crate) fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.lock(|state| state.session.reserve())
            .map_err(Error::from)
    }

    /// Releases a packet identifier, see [`Sender::release_pkid`](crate::Sender::release_pkid).
    pub(crate) fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.lock(|state| {
            state.session.release(pkid)?;
            state.pkid_released();

            Ok::<_, MqttError>(())
        })
        .map_err(Error::from)
    }

    /// Reserves a packet identifier, see [`Sender::wait_pkid`](crate::Sender::wait_pkid).
    pub(crate) async fn wait_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.wait(|state| match state.session.reserve() {
            // None can be released by the Server until the client connects again
            Err(err) if err.kind() == ErrorKind::OutOfRange && state.is_connected() => {
                state.waiting_pkid = true;

                None
            }
            res => Some(res.map_err(Error::from)),
        })
        .await
    }

    /// Starts a new connection.
    pub(crate) fn start_connect(&self) -> Result<(), MqttError> {
        self.lock(|state| {
            let status = state.status.start()?;

            state.session.reset()?;
            state.traffic = Traffic::default();
            state.set_status(Some(status));

            Ok(())
        })
    }

    /// Updates the state for the CONNACK, the packets stored are then sent before any other.
    pub(crate) fn finish_connect(
        &self,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
    ) -> Result<(), MqttError> {
        self.lock(|state| {
            let status = state.status.accept(state.status.epoch())?;

            let resumed = state.session.connected(connect, connack)?;
            // Some could be discarded, or taken by a future that was never dropped
            state.in_flight = resumed.in_flight;

            state.traffic.liveness = Liveness::new(connect.get_keepalive());
            // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
            state.traffic.next_tick = state
                .traffic
                .liveness
                .as_ref()
                .map(|liveness| Time::now() + liveness.interval());
            // The CONNECT
            state.traffic.sent = true;
            state.traffic.resend = true;
            state.set_status(Some(status));

            Ok(())
        })
    }

    /// Stores a PUBLISH while there is no connection.
    pub(crate) fn queue(&self, publish: &PublishBuilder<'_>) -> Result<(), MqttError> {
        self.options.check_send_size::<Publish, _>(publish)?;

        self.lock(|state| {
            if state.state() == ConnState::Closed {
                return Err(closed_error());
            }

            let needs_slot = state.session.needs_slot(publish)?;
            if needs_slot && state.in_flight >= state.max_inflight {
                return Err(max_inflight());
            }

            if state.queue(publish, needs_slot)? {
                state.in_flight += 1;
            }

            Ok(())
        })
    }
}

fn max_inflight() -> MqttError {
    MqttError::new(ErrorKind::MaxInflight, "wait for an acknowledgement")
}

/// Writes the packets, it's locked while a packet is being written.
#[derive(Debug)]
pub(crate) struct Output<'a, W, const TX: usize> {
    writer: W,
    tx: &'a mut TxBuffer<TX>,
    /// How long the socket can be full before the connection is lost.
    ///
    /// It's [`None`] if `recv` can be polled at the same time, since it already detects it.
    max_blocked: Option<Duration>,
}

pub(crate) type OutputMutex<'a, M, W, const TX: usize> =
    embassy_sync::mutex::Mutex<M, Output<'a, W, TX>>;

impl<'a, W, const TX: usize> Output<'a, W, TX>
where
    W: Write,
{
    pub(crate) fn new(writer: W, tx: &'a mut TxBuffer<TX>, max_blocked: Option<Duration>) -> Self {
        Self {
            writer,
            tx,
            max_blocked,
        }
    }

    /// Writes everything, the connection is lost on error.
    ///
    /// It's cancel safe: the bytes left stay in the buffer.
    async fn drain<M, T>(&mut self, shared: &Shared<M, T>) -> Result<(), Error>
    where
        M: RawMutex,
        T: BoundedStore,
    {
        self.try_drain(shared).await.inspect_err(|err| {
            warn!("closing the connection on error: {}", err);

            shared.lose();
        })
    }

    async fn try_drain<M, T>(&mut self, shared: &Shared<M, T>) -> Result<(), Error>
    where
        M: RawMutex,
        T: BoundedStore,
    {
        loop {
            let is_written = shared.lock(|state| {
                if self.tx.is_empty() {
                    state.fill(self.tx)?;
                }

                state.traffic.writing = !self.tx.is_empty() || self.tx.unflushed;

                Ok::<_, MqttError>(!state.traffic.writing)
            })?;

            if is_written {
                return Ok(());
            }

            if self.tx.is_empty() {
                not_blocked(shared, self.max_blocked, self.writer.flush()).await?;
                self.tx.unflushed = false;

                continue;
            }

            let write = self.writer.write(self.tx.unwritten());
            let written = not_blocked(shared, self.max_blocked, write).await?;

            self.tx.advance(written)?;
            shared.lock(|state| state.traffic.sent = true);
        }
    }
}

/// Waits for the socket, the Server is alive if it was full and it's not anymore.
///
/// Otherwise the bytes are just buffered, also if the connection is dead.
///
/// When it becomes full `recv` is woken up, to write the bytes left if this future is dropped. It's an
/// error if it's full for longer than the maximum.
async fn not_blocked<M, T, F, O, E>(
    shared: &Shared<M, T>,
    max_blocked: Option<Duration>,
    future: F,
) -> Result<O, Error>
where
    M: RawMutex,
    T: BoundedStore,
    F: Future<Output = Result<O, E>>,
    E: embedded_io_async::Error,
{
    let mut future = pin!(future);

    let written = poll_fn(|cx| {
        let poll = future.as_mut().poll(cx);

        shared.lock(|state| {
            let was_blocked = core::mem::replace(&mut state.traffic.blocked, poll.is_pending());

            match &poll {
                Poll::Pending if !was_blocked => state.wakers.wake(),
                Poll::Ready(Ok(_)) if was_blocked => state.progress(),
                _ => {}
            }
        });

        poll
    });

    with_timeout(max_blocked.unwrap_or(Duration::MAX), written)
        .await
        .map_err(|_| Error::TimedOut)?
        .map_err(|error| Error::io(&error))
}

/// Waits for the future, it's an error if the connection is closed before it completes.
async fn while_open<M, T, F, O>(shared: &Shared<M, T>, future: F) -> Result<O, Error>
where
    M: RawMutex,
    T: BoundedStore,
    F: Future<Output = Result<O, Error>>,
{
    match embassy_futures::select::select(shared.closed(), future).await {
        embassy_futures::select::Either::First(()) => Err(closed_error().into()),
        embassy_futures::select::Either::Second(res) => res,
    }
}

/// Waits for a slot. Nothing else is locked, so the acknowledgements can still be received.
async fn acquire<M, T>(shared: &Shared<M, T>, wait: bool) -> Result<Slot<'_, M, T>, Error>
where
    M: RawMutex,
    T: BoundedStore,
{
    shared
        .wait(|state| {
            if state.in_flight < state.max_inflight {
                state.in_flight += 1;

                return Some(Ok(()));
            }

            // No slot can be freed until the client connects again
            (!wait || !state.is_connected()).then(|| Err(max_inflight()))
        })
        .await?;

    Ok(Slot(shared))
}

/// Loses the connection when dropped.
pub(crate) struct LoseGuard<'a, M: RawMutex, T: BoundedStore>(pub(crate) &'a Shared<M, T>);

impl<M: RawMutex, T: BoundedStore> Drop for LoseGuard<'_, M, T> {
    fn drop(&mut self) {
        self.0.lose();
    }
}

impl<W, M, T, const TX: usize> WriterHalf<'_, '_, W, M, T, TX>
where
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    /// Writes what is waiting to be written, if any.
    pub(crate) async fn write_output(&self) -> Result<(), Error> {
        self.output.lock().await.drain(self.shared).await
    }

    /// Writes what is waiting to be written without waiting, the bytes left will be written later.
    pub(crate) fn try_write_output(&self) -> Result<(), Error> {
        // Otherwise a packet is already being written
        let Ok(mut output) = self.output.try_lock() else {
            return Ok(());
        };

        match embassy_futures::poll_once(output.drain(self.shared)) {
            Poll::Ready(res) => res,
            Poll::Pending => Ok(()),
        }
    }

    /// Encodes and sends a packet, after the other ones.
    pub(crate) async fn send<O, F>(&self, push: F) -> Result<O, Error>
    where
        F: FnOnce(&mut State<T>, &mut TxBuffer<TX>) -> Result<O, MqttError>,
    {
        while_open(self.shared, async {
            let mut output = self.output.lock().await;
            // Left by a future that was dropped, or the packets to send again
            output.drain(self.shared).await?;

            let out = self.shared.lock(|state| {
                state.state().ensure_connected()?;

                push(state, output.tx)
            })?;

            output.drain(self.shared).await?;

            Ok(out)
        })
        .await
    }

    /// Sends the DISCONNECT and closes the connection.
    ///
    /// Nothing is sent if it's lost.
    pub(crate) async fn send_disconnect(&self) -> Result<(), Error> {
        /// Closes the connection when dropped.
        struct CloseGuard<'a, M: RawMutex, T: BoundedStore>(&'a Shared<M, T>);

        impl<M: RawMutex, T: BoundedStore> Drop for CloseGuard<'_, M, T> {
            fn drop(&mut self) {
                self.0.close();
            }
        }

        let state = self.shared.lock(|state| state.state());
        if state == ConnState::Closed {
            return Err(closed_error().into());
        }

        if state != ConnState::Connected {
            self.shared.close();

            return Ok(());
        }

        // No other packet can be sent after a DISCONNECT [MQTT-3.14.4-2], the output is locked until the
        // connection is closed
        while_open(self.shared, async {
            let output = &mut *self.output.lock().await;
            // Left by a future that was dropped, nothing is closed if this one is dropped too
            output.drain(self.shared).await?;

            let _guard = CloseGuard(self.shared);

            output
                .tx
                .push::<mcutt_packets::v3::disconnect::Disconnect, _>(&())?;
            // Only a few bytes, so the time is for all of them
            let written = output.tx.write_all(&mut output.writer);
            with_timeout(output.max_blocked.unwrap_or(Duration::MAX), written)
                .await
                .map_err(|_| Error::TimedOut)?
        })
        .await
        .inspect_err(|_| self.shared.close())
    }

    /// Sends a PUBLISH, storing it if the connection is lost.
    ///
    /// It waits if there are too many in flight only if `wait` is set.
    pub(crate) async fn send_publish(
        &self,
        publish: &PublishBuilder<'_>,
        wait: bool,
    ) -> Result<(), Error> {
        // Before waiting, since it could never be sent
        self.shared.options.check_send_size::<Publish, _>(publish)?;

        if publish.pkid().is_none() {
            return self.send(|_, tx| tx.push::<Publish, _>(publish)).await;
        }

        let needs_slot = self.shared.lock(|state| {
            state.state().ensure_can_publish()?;
            state.session.needs_slot(publish)
        })?;

        // Dropped only while the state is not locked
        let mut slot = if needs_slot {
            Some(acquire(self.shared, wait).await?)
        } else {
            None
        };
        let has_slot = slot.is_some();
        let mut is_stored = false;

        let res = self
            .send(|state, tx| {
                let taken = state
                    .session
                    .publish(publish, has_slot, || tx.push::<Publish, _>(publish))?;

                // It will be sent even if the future is dropped after this
                if taken {
                    core::mem::forget(slot.take());
                }
                is_stored = true;

                Ok(())
            })
            .await;

        match res {
            // It's sent again if the connection is lost
            Err(err) if !is_stored => self.shared.lock(|state| {
                if state.state() != ConnState::Lost {
                    return Err(err);
                }

                if state.queue(publish, has_slot)? {
                    core::mem::forget(slot.take());
                }

                Ok(())
            }),
            _ => Ok(()),
        }
    }
}
