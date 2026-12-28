//! State shared by the halves of a connection.
//!
//! The packets are encoded in a queue without awaiting, and then written to the socket. If a future
//! is dropped while it's writing, the bytes left stay in the queue and are written before the next
//! packet.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mcutt_core::bytes::{Encode, Error, ErrorKind};
use mcutt_packets::v3::connect::Connect;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::disconnect::Disconnect;
use mcutt_packets::v3::ping::PingReq;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, Response};
use mcutt_session::{Liveness, Options, Resend, Session, State, closed_error, write_chunk};
use mcutt_store::Store;
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tokio::time::Instant;
use tracing::{debug, info, trace, warn};

use crate::stream::{Stream, Written};

/// Capacity of the queue that is kept after all the bytes are written.
const KEEP_CAPACITY: usize = 64 * 1024;

/// Encoded packets to write to the socket.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    buf: Vec<u8>,
    /// Bytes of the buffer already written.
    written: usize,
    /// Bytes of the responses added since the queue was last empty.
    responses: usize,
    /// The last packet is in the queue.
    finished: bool,
}

impl Queue {
    /// Encodes a packet, the queue is not changed if it's not valid.
    ///
    /// The packet is ignored after the last one, since the connection is being closed.
    pub(crate) fn push<P, V>(&mut self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        if self.finished {
            return Ok(());
        }

        let len = self.buf.len();

        P::write_sync(&mut self.buf, value)
            .map(drop)
            .inspect_err(|_| self.buf.truncate(len))
    }

    /// Encodes the response to a received packet.
    fn respond(&mut self, response: Response) -> Result<(), Error> {
        let len = self.buf.len();

        self.push::<Response, _>(&response)?;
        self.responses += self.buf.len() - len;

        debug!(?response, "sending response");

        Ok(())
    }

    /// Ignores all the packets after this call.
    pub(crate) fn finish(&mut self) {
        self.finished = true;
    }

    /// Returns the number of bytes to write.
    pub(crate) fn unwritten(&self) -> usize {
        self.buf.len() - self.written
    }

    /// Returns the bytes of the responses that could still have to be written.
    ///
    /// The packets sent by the application are not included: they are already limited by waiting
    /// for each one to be written, and must not stop the reader.
    pub(crate) fn responses(&self) -> usize {
        self.responses
    }

    /// Marks the bytes as written, releasing the space.
    fn advance(&mut self, written: usize) {
        self.written += written;

        if self.unwritten() == 0 {
            self.buf.clear();
            self.buf.shrink_to(KEEP_CAPACITY);
            self.written = 0;
            self.responses = 0;
        } else if self.written > self.unwritten() {
            // Less bytes are moved than the ones written, so the cost is amortized
            self.buf.drain(..self.written);
            self.written = 0;
        }
    }
}

/// State of the current Network Connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) state: State,
    /// Changed by every new Network Connection.
    ///
    /// A task that was waiting on the previous one must not use, or close, the new one.
    pub(crate) epoch: u64,
}

impl Status {
    /// Checks that the Network Connection is the expected one and it's open.
    fn ensure_open(self, epoch: u64) -> Result<(), Error> {
        if self.epoch == epoch && self.state.is_open() {
            Ok(())
        } else {
            Err(closed_error())
        }
    }
}

/// State to send the packets.
#[derive(Debug)]
pub(crate) struct Output<T> {
    /// Replaced together with the queue, so the bytes are never written to another connection.
    stream: Arc<Stream>,
    pub(crate) queue: Queue,
    pub(crate) session: Session<T>,
    /// A packet was sent since the last keep alive tick.
    sent: bool,
    /// The socket was full on the last write.
    blocked: bool,
    /// Detects a dead connection. It's [`None`] before the CONNACK, or if the keep alive is disabled.
    liveness: Option<Liveness<Instant>>,
}

impl<T> Output<T> {
    /// Shuts down the socket, waking up the tasks waiting on it.
    fn shutdown(&self) {
        if let Err(error) = self.stream.shutdown() {
            // The connection could already be closed by the peer
            debug!(%error, "couldn't shutdown the socket");
        }
    }

    /// Returns whether all the bytes were written to the socket.
    pub(crate) fn is_written(&self) -> bool {
        self.queue.unwritten() == 0 && !self.stream.has_pending()
    }

    /// Encodes the next packet of the previous connection to send again, if the queue is empty.
    ///
    /// They are encoded one at a time, to not copy all the packets stored in memory.
    fn fill(&mut self) -> Result<(), Error>
    where
        T: Store,
    {
        let Self { queue, session, .. } = self;

        while queue.unwritten() == 0
            && session.resend(|packet| match packet {
                Resend::Publish(publish) => queue.push::<Publish, _>(&publish),
                Resend::PubRel(response) => queue.push::<Response, _>(&response),
            })?
        {}

        Ok(())
    }

    /// Encodes the response to a received packet, if any.
    pub(crate) fn respond(&mut self, response: Option<Response>) -> Result<(), Error> {
        response.map_or(Ok(()), |response| self.queue.respond(response))
    }

    /// The Server is alive, see [`Liveness::progress`].
    pub(crate) fn progress(&mut self) {
        if let Some(liveness) = &mut self.liveness {
            liveness.progress();
        }
    }

    /// Returns when the connection is dead, see [`Liveness::deadline`].
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.liveness.as_ref().and_then(Liveness::deadline)
    }

    /// Encodes a PINGREQ if it's needed after a tick of the keep alive.
    pub(crate) fn tick(&mut self) -> Result<(), Error> {
        let written = self.is_written();

        let Some(liveness) = &mut self.liveness else {
            return Ok(());
        };

        if !liveness.tick(std::mem::take(&mut self.sent)) {
            trace!("PINGREQ not needed");

            return Ok(());
        }

        // Otherwise there are already bytes to write. The Server must read them, or the connection is
        // dead like without an answer.
        if written {
            debug!("sending PINGREQ");

            self.queue.push::<PingReq, _>(&())?;
        }

        liveness.pinged(Instant::now());

        Ok(())
    }
}

/// State shared by the halves of a connection.
#[derive(Debug)]
pub(crate) struct Shared<T> {
    /// Changed only while the output is locked.
    status: watch::Sender<Status>,
    /// Held while sending, so a packet is encoded only after the previous one was written.
    ///
    /// The responses sent by the reader don't wait for it.
    sending: tokio::sync::Mutex<()>,
    output: Mutex<Output<T>>,
    pub(crate) options: Options,
    /// Slots for the PUBLISH in flight, they are added by the reader.
    pub(crate) inflight: Semaphore,
    /// Closed when the reader is dropped, no slot can be freed after it.
    reader: watch::Receiver<()>,
}

impl<T> Shared<T> {
    pub(crate) fn new(
        stream: Arc<Stream>,
        session: Session<T>,
        options: Options,
        reader: watch::Receiver<()>,
    ) -> Self {
        Self {
            status: watch::Sender::new(Status {
                state: State::Init,
                epoch: 0,
            }),
            sending: tokio::sync::Mutex::new(()),
            output: Mutex::new(Output {
                stream,
                queue: Queue::default(),
                session,
                sent: false,
                blocked: false,
                liveness: None,
            }),
            options,
            inflight: Semaphore::new(options.get_max_inflight().get().into()),
            reader,
        }
    }

    pub(crate) fn into_store(self) -> T
    where
        T: Store,
    {
        self.output
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .session
            .into_store()
    }

    pub(crate) fn status(&self) -> Status {
        *self.status.borrow()
    }

    pub(crate) fn state(&self) -> State {
        self.status().state
    }

    /// Waits for the state to change.
    async fn wait_for(&self, f: impl FnMut(&Status) -> bool) {
        // The sender is not dropped while borrowed, so it can't fail
        let _ = self.status.subscribe().wait_for(f).await;
    }

    /// Waits until the Network Connection is closed, or replaced by a new one.
    pub(crate) async fn closed(&self, epoch: u64) {
        self.wait_for(|status| status.ensure_open(epoch).is_err())
            .await;
    }

    /// Waits until the application closes the connection.
    pub(crate) async fn disconnected(&self) {
        self.wait_for(|status| status.state == State::Closed).await;
    }

    /// Changes the state, the output must be locked.
    fn set_state(&self, state: State) {
        self.status.send_modify(|status| status.state = state);
    }

    pub(crate) fn output(&self) -> Result<MutexGuard<'_, Output<T>>, Error> {
        self.output
            .lock()
            .map_err(|_| Error::new(ErrorKind::Invalid, "connection state poisoned"))
    }

    /// Locks the output to close the connection, even if a task panicked.
    fn lock_to_close(&self) -> MutexGuard<'_, Output<T>> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes the Network Connection, waking up the tasks waiting on it.
    ///
    /// No other packet can be sent after this call, and the client can't reconnect.
    pub(crate) fn close(&self) {
        self.close_locked(&self.lock_to_close());
    }

    fn close_locked(&self, output: &Output<T>) {
        if self.state() == State::Closed {
            return;
        }

        self.set_state(State::Closed);
        output.shutdown();

        info!("connection closed");
    }

    /// Closes the Network Connection after an error, the client can reconnect.
    ///
    /// It does nothing if it's already closed, or replaced by a new one.
    pub(crate) fn lose(&self, epoch: u64) {
        self.lose_locked(&self.lock_to_close(), epoch);
    }

    fn lose_locked(&self, output: &Output<T>, epoch: u64) {
        if self.status().ensure_open(epoch).is_err() {
            return;
        }

        self.set_state(State::Lost);
        output.shutdown();

        info!("connection lost");
    }
}

impl<T> Shared<T>
where
    T: Store,
{
    /// Writes the queue without waiting, returning whether there is nothing left.
    ///
    /// When it's empty, it continues with the next packet to send again. So all of them are written
    /// before the ones that wait for the queue to be drained.
    ///
    /// There is at most one write, so the output is not locked for long with a big packet. The bytes
    /// left could be written immediately if the socket is still writable.
    ///
    /// The connection is lost on error, since a packet could be partially written.
    fn write(&self, output: &mut Output<T>) -> Result<bool, Error> {
        self.try_write_queue(output).inspect_err(|err| {
            warn!(%err, "closing the connection on error");

            // The output is locked, so it's the current one
            self.lose_locked(output, self.status().epoch);
        })
    }

    fn try_write_queue(&self, output: &mut Output<T>) -> Result<bool, Error> {
        output.fill()?;

        if output.is_written() {
            return Ok(true);
        }

        let queue = &mut output.queue;
        // It's empty if there are only bytes already encrypted
        let chunk = write_chunk(&queue.buf[queue.written..]);

        match output.stream.try_write(chunk) {
            Ok(Written {
                accepted,
                progress,
                blocked,
            }) => {
                if accepted > 0 {
                    queue.advance(accepted);
                    output.sent = true;
                }

                // The Server is probably reading if the socket was full. Otherwise the bytes are just
                // buffered by the operating system, also if the connection is dead.
                //
                // The buffers of the system can also accept more bytes for a while without the Server
                // reading, for example on Windows. It only delays the detection of a dead connection,
                // since they are limited.
                if std::mem::replace(&mut output.blocked, blocked) && progress {
                    output.progress();
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::from_io(&error, "while writing")),
        }

        output.fill()?;

        Ok(output.is_written())
    }

    /// Writes the queue without waiting, the bytes left will be written later.
    pub(crate) fn try_write(&self) -> Result<(), Error> {
        self.push(|_| Ok(()))
    }

    /// Encodes some packets and writes them without waiting, the bytes left will be written later.
    pub(crate) fn push<O, F>(&self, push: F) -> Result<O, Error>
    where
        F: FnOnce(&mut Output<T>) -> Result<O, Error>,
    {
        let mut output = self.output()?;

        let out = push(&mut output)?;

        self.write(&mut output)?;

        Ok(out)
    }

    /// Waits until all the queue is written.
    ///
    /// It's an error if the Network Connection is not open anymore, or it's a new one.
    pub(crate) async fn drain(&self, epoch: u64) -> Result<(), Error> {
        loop {
            let stream = {
                let mut output = self.output()?;
                self.status().ensure_open(epoch)?;

                if self.write(&mut output)? {
                    return Ok(());
                }

                Arc::clone(&output.stream)
            };

            let res = tokio::select! {
                biased;

                () = self.closed(epoch) => return Err(closed_error()),
                res = stream.writable() => res,
            };

            res.map_err(|error| Error::from_io(&error, "while waiting to write"))
                .inspect_err(|_| self.lose(epoch))?;
        }
    }

    /// Encodes and sends a packet.
    ///
    /// The previous packets are written before it.
    pub(crate) async fn send<O, F>(&self, push: F) -> Result<O, Error>
    where
        F: FnOnce(&mut Output<T>) -> Result<O, Error>,
    {
        let _sending = self.sending.lock().await;

        let Status { state, epoch } = self.status();
        state.ensure_connected()?;
        // Left by a future that was dropped
        self.drain(epoch).await?;

        let out = {
            let mut output = self.output()?;
            self.status().ensure_open(epoch)?;

            let out = push(&mut output)?;
            self.write(&mut output)?;

            out
        };

        self.drain(epoch).await?;

        Ok(out)
    }

    /// Checks that the CONNECT can be sent with the packets stored.
    pub(crate) fn check_connect(&self, connect: &ConnectBuilder<'_>) -> Result<(), Error> {
        self.output()?.session.check_session(connect)?;

        self.options.check_send_size::<Connect, _>(connect)
    }

    /// Starts to send the CONNECT, returning the epoch of the connection.
    ///
    /// The state must be the expected one. With a new stream it replaces the previous one, with the
    /// bytes that were not written.
    pub(crate) fn start_connect(
        &self,
        expected: State,
        stream: Option<Arc<Stream>>,
        connect: &ConnectBuilder<'_>,
    ) -> Result<u64, Error> {
        // Nothing is changed if it's not valid
        let mut queue = Queue::default();
        queue.push::<Connect, _>(connect)?;

        let mut output = self.output()?;

        if self.state() != expected {
            return Err(closed_error());
        }

        output.session.reset()?;
        output.queue = queue;
        output.sent = false;
        output.blocked = false;
        output.liveness = None;
        if let Some(stream) = stream {
            output.stream = stream;
        }

        self.status.send_modify(|status| {
            status.epoch += 1;
            status.state = State::Connecting;
        });

        Ok(self.status().epoch)
    }

    /// Updates the session for the CONNACK, and starts to send the packets stored.
    ///
    /// The liveness is the one of the new connection.
    ///
    /// Returns how many PUBLISH in flight were discarded.
    pub(crate) fn finish_connect(
        &self,
        epoch: u64,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
        liveness: Option<Liveness<Instant>>,
    ) -> Result<usize, Error> {
        let mut output = self.output()?;
        self.status().ensure_open(epoch)?;

        let discarded = output.session.connected(connect, connack)?;
        output.liveness = liveness;

        // With the same lock, so a PUBLISH is either stored before or sent after the ones stored
        self.set_state(State::Connected);

        // The error is returned by the next call, the packets discarded must be counted
        let _ = self.write(&mut output);

        Ok(discarded)
    }

    /// Sends the DISCONNECT and closes the Network Connection, see [`Shared::close`].
    ///
    /// Nothing is sent if it's lost.
    pub(crate) async fn disconnect(&self) -> Result<(), Error> {
        let _sending = self.sending.lock().await;

        loop {
            let Status { state, epoch } = self.status();

            if state == State::Connected {
                // Left by a future that was dropped. If it fails the state is different
                let _ = self.drain(epoch).await;
            }

            let output = &mut *self.output()?;

            match self.status() {
                Status {
                    state: state @ (State::Init | State::Closed),
                    ..
                } => return state.ensure_connected(),
                Status {
                    state: State::Connecting | State::Lost,
                    ..
                } => {
                    self.close_locked(output);

                    return Ok(());
                }
                status if status.epoch != epoch || state != State::Connected => continue,
                Status { .. } => {}
            }

            output.queue.push::<Disconnect, _>(&())?;
            // No other packet can be sent after a DISCONNECT [MQTT-3.14.4-2]
            output.queue.finish();

            if let Err(err) = self.write(output) {
                self.close_locked(output);

                return Err(err);
            }

            break;
        }

        let _guard = CloseGuard(self);

        self.drain(self.status().epoch).await
    }

    /// Sends a PUBLISH, without waiting if there are too many in flight.
    pub(crate) async fn publish(&self, publish: &PublishBuilder<'_>) -> Result<(), Error> {
        let permit = if self.needs_slot(publish)? {
            let permit = self
                .inflight
                .try_acquire()
                .map_err(|_| Error::new(ErrorKind::MaxInflight, "wait for an acknowledgement"))?;

            Some(permit)
        } else {
            None
        };

        self.publish_with(publish, permit).await
    }

    /// Sends a PUBLISH, waiting if there are too many in flight.
    ///
    /// If it's dropped while waiting nothing is sent.
    pub(crate) async fn publish_wait(&self, publish: &PublishBuilder<'_>) -> Result<(), Error> {
        let permit = if self.needs_slot(publish)? {
            Some(self.acquire().await?)
        } else {
            None
        };

        self.publish_with(publish, permit).await
    }

    /// Checks that the PUBLISH can be sent, returning whether it needs a slot.
    fn needs_slot(&self, publish: &PublishBuilder<'_>) -> Result<bool, Error> {
        match self.state() {
            state @ (State::Init | State::Closed) => state.ensure_connected()?,
            State::Connecting | State::Connected | State::Lost => {}
        }
        // Before waiting, since it could never be sent
        self.options.check_send_size::<Publish, _>(publish)?;

        self.output()?.session.needs_slot(publish)
    }

    /// Waits for a slot. No lock is held, so the acknowledgements can still be sent and handled.
    async fn acquire(&self) -> Result<SemaphorePermit<'_>, Error> {
        let mut reader = self.reader.clone();

        tokio::select! {
            biased;

            // First, so a free slot can be used after the reader is dropped
            res = self.inflight.acquire() => res.map_err(|_| closed_error()),
            // No slot can be freed until the client reconnects
            () = self.wait_for(|status| status.state != State::Connected) => {
                if self.state() == State::Closed || self.is_reader_dropped() {
                    return Err(closed_error());
                }

                Err(Error::new(ErrorKind::MaxInflight, "the connection is lost"))
            }
            // It's never changed
            _ = reader.changed() => {
                Err(Error::new(ErrorKind::Invalid, "the reader was dropped"))
            }
        }
    }

    /// Returns `true` if the reader was dropped, so the client can't reconnect.
    fn is_reader_dropped(&self) -> bool {
        self.reader.has_changed().is_err()
    }

    async fn publish_with(
        &self,
        publish: &PublishBuilder<'_>,
        permit: Option<SemaphorePermit<'_>>,
    ) -> Result<(), Error> {
        if publish.pkid().is_none() {
            return self
                .send(|output| output.queue.push::<Publish, _>(publish))
                .await;
        }

        let _sending = self.sending.lock().await;

        let epoch = loop {
            let Status { state, epoch } = self.status();

            if state == State::Connected {
                // The packets stored are written before this one. If it fails the state is different
                let _ = self.drain(epoch).await;
            }

            let output = &mut *self.output()?;
            let status = self.status();

            let taken = match status.state {
                State::Init | State::Closed => return status.state.ensure_connected(),
                State::Connecting | State::Lost => {
                    self.queue_publish(output, publish, permit.is_some())?
                }
                // It connected again in the meantime
                State::Connected if status.epoch != epoch || state != State::Connected => continue,
                State::Connected => {
                    let Output { queue, session, .. } = output;

                    session.publish(publish, permit.is_some(), || {
                        queue.push::<Publish, _>(publish)
                    })?
                }
            };

            // It will be sent even if the future is dropped after this
            if let Some(permit) = permit.filter(|_| taken) {
                permit.forget();
            }

            // It's stored, so it will be sent again if the connection is lost
            if status.state != State::Connected || self.write(output).is_err() {
                return Ok(());
            }

            break epoch;
        };

        let _ = self.drain(epoch).await;

        debug!(qos = %publish.publish_qos(), "PUBLISH packet sent");

        Ok(())
    }

    /// Stores a PUBLISH with QoS 1 or 2, to send it after the client reconnects.
    fn queue_publish(
        &self,
        output: &mut Output<T>,
        publish: &PublishBuilder<'_>,
        has_slot: bool,
    ) -> Result<bool, Error> {
        // Nothing would ever send it
        if self.is_reader_dropped() {
            return Err(closed_error());
        }

        // An invalid one would make every reconnection fail
        Publish::write_sync(&mut std::io::sink(), publish)?;

        debug!("connection lost, storing the PUBLISH");

        output.session.queue(publish, has_slot)
    }
}

/// Closes the connection when dropped, see [`Shared::close`].
#[derive(Debug)]
struct CloseGuard<'a, T>(&'a Shared<T>);

impl<T> Drop for CloseGuard<'_, T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Closes the connection when dropped, see [`Shared::lose`].
#[derive(Debug)]
pub(crate) struct LoseGuard<'a, T>(Option<(&'a Shared<T>, u64)>);

impl<'a, T> LoseGuard<'a, T> {
    pub(crate) fn new(shared: &'a Shared<T>, epoch: u64) -> Self {
        Self(Some((shared, epoch)))
    }

    /// Keeps the connection open.
    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl<T> Drop for LoseGuard<'_, T> {
    fn drop(&mut self) {
        if let Some((shared, epoch)) = self.0 {
            shared.lose(epoch);
        }
    }
}
