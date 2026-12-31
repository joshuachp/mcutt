//! State shared by the halves of a client.
//!
//! The [`ClientState`] decides what to send and when to wait. Here there is only what depends on the threads:
//! the lock with its [`Condvar`], and the writes to the socket.
//!
//! Only one thread at a time writes to the socket, the one that has the [`Turn`]. The state is not locked in
//! the meantime, also while the socket is full. So the other ones can add their packets to the buffer, that are
//! written too, and the reader can still handle the acknowledgements.

use std::collections::VecDeque;
use std::num::NonZero;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Instant;

use mcutt_core::bip_buffer::{Consumer, HeapBuffer};
use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_core::logging::{debug, warn};
use mcutt_core::shared::{BlockingWait, Lock, Watched};
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_session::client::{
    ClientState, MAX_WRITES, Position, Unavailable, Written, after_failed_write,
};
use mcutt_session::{Options, State, Status, write_chunk};
use mcutt_store::Store;

use crate::stream::Stream;
use crate::writer::SocketWriter;

type Buffer = Arc<HeapBuffer>;

type Client<T> = ClientState<T, VecDeque<NonZero<u16>>, Instant, Buffer>;

/// State of the client, with what is needed to write to the socket.
#[derive(Debug)]
pub(crate) struct Output<T> {
    pub(crate) client: Client<T>,
    /// It's [`None`] while a thread is writing.
    consumer: Option<Consumer<Buffer>>,
    /// Taken with the consumer. It's also [`None`] until the first connection.
    ///
    /// It's replaced together with the bytes in the buffer, so they are never written to another connection.
    writer: Option<SocketWriter>,
    /// Socket of the writer, to close it during a write.
    stream: Option<Arc<Stream>>,
}

impl<T> Watched for Output<T> {
    fn take_changed(&mut self) -> bool {
        self.client.take_changed()
    }
}

#[derive(Debug)]
struct Locked<T> {
    output: Output<T>,
    /// Threads waiting for a change, to not wake them up if there are none.
    waiting: usize,
}

/// Guard of the state, it wakes up the threads when it's dropped.
struct Guard<'a, T> {
    /// It's [`None`] only while it's dropped, or waiting.
    locked: Option<MutexGuard<'a, Locked<T>>>,
    changed: &'a Condvar,
    /// The thread was already panicking, for example if it's dropping the client.
    panicking: bool,
}

impl<T> Guard<'_, T> {
    /// Wakes up all the threads if the state changed.
    fn notify(&mut self) {
        if self.output.take_changed() && self.waiting > 0 {
            self.changed.notify_all();
        }
    }

    /// Unlocks the state until it changes, or until the deadline.
    fn wait(&mut self, deadline: Option<Instant>) {
        let Some(mut locked) = self.locked.take() else {
            return;
        };

        locked.waiting += 1;

        let mut locked = match deadline {
            None => self
                .changed
                .wait(locked)
                .unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());

                self.changed
                    .wait_timeout(locked, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };

        locked.waiting -= 1;
        self.locked = Some(locked);
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = Locked<T>;

    fn deref(&self) -> &Locked<T> {
        self.locked.as_ref().expect("the guard is not dropped")
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut Locked<T> {
        self.locked.as_mut().expect("the guard is not dropped")
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        if self.locked.is_none() {
            return;
        }

        if !self.panicking && std::thread::panicking() {
            self.output.client.poison();
        }

        self.notify();
    }
}

/// State shared by the halves of a client.
#[derive(Debug)]
pub(crate) struct Shared<T> {
    /// Never locked while writing to the socket, or waiting for it.
    locked: Mutex<Locked<T>>,
    changed: Condvar,
}

impl<T> Lock for Shared<T> {
    type State = Output<T>;

    fn with<R>(&self, f: impl FnOnce(&mut Output<T>) -> R) -> R {
        f(&mut self.lock().output)
    }
}

impl<T> BlockingWait for Shared<T> {
    fn wait_until<R>(
        &self,
        deadline: Option<Instant>,
        mut f: impl FnMut(&mut Output<T>) -> Poll<R>,
    ) -> Option<R> {
        let mut guard = self.lock();

        loop {
            if let Poll::Ready(res) = f(&mut guard.output) {
                return Some(res);
            }
            guard.notify();

            if is_expired(deadline) {
                return None;
            }

            guard.wait(deadline);
        }
    }
}

fn is_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

impl<T> Shared<T> {
    fn lock(&self) -> Guard<'_, T> {
        let locked = self.locked.lock().unwrap_or_else(|err| {
            let mut locked = err.into_inner();
            // It can still be closed, but the other operations fail
            locked.output.client.poison();

            locked
        });

        Guard {
            locked: Some(locked),
            changed: &self.changed,
            panicking: std::thread::panicking(),
        }
    }

    pub(crate) fn status(&self) -> Status {
        self.with(|output| output.client.status())
    }

    pub(crate) fn state(&self) -> State {
        self.status().state()
    }

    /// Closes the Network Connection, waking up the threads waiting on it.
    ///
    /// No other packet can be sent after this call, and the client can't reconnect.
    pub(crate) fn close(&self) {
        let stream = self.with(|output| {
            output.client.close();

            output.stream.clone()
        });

        shutdown(stream.as_deref());
    }

    /// Closes the Network Connection after an error, the client can reconnect.
    ///
    /// It does nothing if it's already closed, or replaced by a new one.
    pub(crate) fn lose(&self, epoch: u64) {
        let stream = self.with(|output| {
            output
                .client
                .lose(epoch)
                .then(|| output.stream.clone())
                .flatten()
        });

        shutdown(stream.as_deref());
    }

    /// No packet can be received anymore, see [`ClientState::drop_reader`].
    pub(crate) fn drop_reader(&self) {
        self.with(|output| output.client.drop_reader());
    }
}

impl<T> Shared<T>
where
    T: Store,
{
    /// Starts to write, if there is something to write and no other thread is doing it.
    ///
    /// The turn locks the state when it's dropped, so it must be returned by the closure.
    fn start_turn<'a>(&'a self, output: &mut Output<T>) -> Option<Turn<'a, T>> {
        if !output.client.has_output() || output.writer.is_none() {
            return None;
        }

        let consumer = output.consumer.take()?;

        Some(Turn {
            shared: self,
            io: output.writer.take().map(|writer| (consumer, writer)),
            epoch: output.client.status().epoch(),
        })
    }
}

/// Shuts down the socket, waking up the threads waiting on it.
fn shutdown(stream: Option<&Stream>) {
    if let Some(Err(error)) = stream.map(Stream::shutdown) {
        // The connection could already be closed by the peer
        debug!("couldn't shutdown the socket: {}", error);
    }
}

/// The only thread that can write to the socket, until it's dropped.
struct Turn<'a, T> {
    shared: &'a Shared<T>,
    /// Returned at the end of the turn.
    io: Option<(Consumer<Buffer>, SocketWriter)>,
    epoch: u64,
}

impl<T> Turn<'_, T>
where
    T: Store,
{
    /// Writes the buffer until the socket is full, returning `false` when the turn is ended.
    ///
    /// The other threads are woken up if their packets could be written.
    fn write(&mut self) -> Result<bool, Error> {
        for left in (0..MAX_WRITES).rev() {
            let Some((consumer, writer)) = &self.io else {
                break;
            };

            let written = match writer.stream().try_write(write_chunk(consumer.read())) {
                Ok(written) => written,
                Err(error) => return Err(self.fail(Error::from_io(&error, "while writing"))),
            };

            self.end_write(written, left == 0)
                .map_err(|err| self.fail(err))?;

            if written.blocked {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Updates the state after a write, the turn is ended if there is nothing else to do.
    fn end_write(&mut self, written: Written, last: bool) -> Result<(), Error> {
        let Self { shared, io, .. } = self;

        shared.with(|output| {
            let Some((consumer, _)) = io else {
                return Ok(());
            };

            let has_more = output.client.advance(consumer, written)?;

            if written.blocked {
                // The turn continues, but there is space for the packets of the other threads
                if written.accepted > 0 {
                    output.client.finish_write();
                }
            } else if last || !has_more {
                // With the same lock, or a packet added in the meantime could be left in the buffer
                release(output, io);
            }

            Ok(())
        })
    }

    /// Waits for the socket to be writable, returning `false` after the deadline.
    fn wait(&mut self, deadline: Option<Instant>) -> Result<bool, Error> {
        let Some((_, writer)) = &mut self.io else {
            return Ok(false);
        };

        writer
            .wait(deadline)
            .map_err(|error| self.fail(Error::from_io(&error, "while waiting to write")))
    }

    /// Returns the reason of an error, the connection is closed when the turn is dropped.
    fn fail(&self, err: Error) -> Error {
        if let Err(closed) = self.shared.status().ensure_open(self.epoch) {
            return closed;
        }

        warn!("closing the connection on error: {}", err);
        self.shared.lose(self.epoch);

        err
    }

    /// Ends the turn, some bytes could be left in the buffer.
    fn end(mut self) {
        let Self { shared, io, .. } = &mut self;

        shared.with(|output| release(output, io));
    }
}

/// Another thread can write to the socket.
fn release<T>(output: &mut Output<T>, io: &mut Option<(Consumer<Buffer>, SocketWriter)>) {
    if let Some((consumer, writer)) = io.take() {
        output.consumer = Some(consumer);
        output.writer = Some(writer);
        output.client.finish_write();
    }
}

impl<T> Drop for Turn<'_, T> {
    fn drop(&mut self) {
        // There was an error or a panic, and the other threads would wait forever
        if self.io.is_none() {
            return;
        }

        self.shared.lose(self.epoch);
        // After it, since a new connection can start now
        self.shared.with(|output| release(output, &mut self.io));
    }
}

impl<T> Shared<T>
where
    T: Store,
{
    pub(crate) fn new(store: T, options: Options) -> Result<Self, Error> {
        let (tx, consumer) = HeapBuffer::with_capacity(options.send_buffer_size()?).into_split();

        Ok(Self {
            locked: Mutex::new(Locked {
                output: Output {
                    client: ClientState::new(store, options, tx)?,
                    consumer: Some(consumer),
                    writer: None,
                    stream: None,
                },
                waiting: 0,
            }),
            changed: Condvar::new(),
        })
    }

    pub(crate) fn into_store(self) -> T {
        self.locked
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .output
            .client
            .into_store()
    }

    /// Changes the state and writes to the socket without waiting, the bytes left will be written later.
    ///
    /// Returns also the result of the write.
    pub(crate) fn push<R>(
        &self,
        push: impl FnOnce(&mut Output<T>) -> Result<R, Error>,
    ) -> Result<(R, Result<(), Error>), Error> {
        let (res, turn) = self.with(|output| {
            let res = push(output)?;

            Ok((res, self.start_turn(output)))
        })?;

        let written = turn.map_or(Ok(()), |mut turn| {
            if turn.write()? {
                turn.end();
            }

            Ok(())
        });

        Ok((res, written))
    }

    /// Calls the operation until it's ready, writing to the socket what it could be waiting for.
    ///
    /// Returns [`None`] if it's not ready before the deadline.
    fn run<R>(
        &self,
        deadline: Option<Instant>,
        mut operation: impl FnMut(&mut Output<T>) -> Poll<Result<R, Error>>,
    ) -> Option<Result<R, Error>> {
        enum Event<'a, T, R> {
            Ready(Result<R, Error>),
            Turn(Turn<'a, T>),
        }

        loop {
            let event = self.wait_until(deadline, |output| match operation(output) {
                Poll::Ready(res) => Poll::Ready(Event::Ready(res)),
                Poll::Pending if is_expired(deadline) => Poll::Pending,
                Poll::Pending => self
                    .start_turn(output)
                    .map_or(Poll::Pending, |turn| Poll::Ready(Event::Turn(turn))),
            })?;

            let mut turn = match event {
                Event::Ready(res) => return Some(res),
                Event::Turn(turn) => turn,
            };

            let err = loop {
                match turn.write() {
                    Ok(false) => break None,
                    Ok(true) => {}
                    Err(err) => break Some(err),
                }

                // The bytes left could be of the other threads
                if let Poll::Ready(res) = self.with(&mut operation) {
                    turn.end();

                    return Some(res);
                }

                match turn.wait(deadline) {
                    Ok(true) => {}
                    Ok(false) => {
                        turn.end();

                        break None;
                    }
                    Err(err) => break Some(err),
                }
            };

            if let Some(err) = err
                && let Poll::Ready(res) = after_failed_write(self.with(&mut operation), err)
            {
                return Some(res);
            }
        }
    }

    /// Like [`Shared::run`], without a deadline.
    fn block<R>(
        &self,
        operation: impl FnMut(&mut Output<T>) -> Poll<Result<R, Error>>,
    ) -> Result<R, Error> {
        self.run(None, operation)
            .unwrap_or_else(|| Err(timed_out()))
    }

    /// Adds a packet to the buffer, then waits until it's written to the socket.
    pub(crate) fn send<R: Copy>(
        &self,
        mut push: impl FnMut(&mut Client<T>) -> Poll<Result<(R, Position), Error>>,
    ) -> Result<R, Error> {
        let mut added = None;

        self.block(|output| output.client.poll_sent(&mut added, &mut push))
    }

    /// Sends a PUBLISH.
    pub(crate) fn publish(
        &self,
        publish: &PublishBuilder<'_>,
        unavailable: Unavailable,
    ) -> Result<(), Error> {
        self.wait_published(publish, unavailable, None)
    }

    /// Sends a PUBLISH, the deadline is only to add it to the buffer.
    pub(crate) fn publish_until(
        &self,
        publish: &PublishBuilder<'_>,
        deadline: Instant,
    ) -> Result<(), Error> {
        let added = self.run(Some(deadline), |output| {
            output.client.poll_publish(publish, Unavailable::Wait)
        });

        let position = match added {
            Some(res) => res?,
            // For the reason why it's still waiting
            None => {
                match self.with(|output| output.client.poll_publish(publish, Unavailable::Fail)) {
                    Poll::Ready(res) => res?,
                    Poll::Pending => return Err(timed_out()),
                }
            }
        };

        self.wait_published(publish, Unavailable::Wait, Some(position))
    }

    /// Waits until the PUBLISH is written, adding it to the buffer if it's not already `added`.
    fn wait_published(
        &self,
        publish: &PublishBuilder<'_>,
        unavailable: Unavailable,
        mut added: Option<Position>,
    ) -> Result<(), Error> {
        self.block(|output| {
            output
                .client
                .poll_publish_sent(&mut added, publish, unavailable)
        })
    }

    /// Sends the DISCONNECT and closes the Network Connection, see [`Shared::close`].
    ///
    /// Nothing is sent if it's lost.
    pub(crate) fn disconnect(&self) -> Result<(), Error> {
        let position = self.block(|output| output.client.poll_disconnect())?;

        let res = position.map_or(Ok(()), |position| self.written(position));
        self.close();

        res
    }

    /// Starts to send the CONNECT, after the thread that is still writing to the previous connection.
    ///
    /// It's an error if the client is already connected, or if it was closed in the meantime.
    pub(crate) fn start_connect(
        &self,
        writer: SocketWriter,
        connect: &ConnectBuilder<'_>,
    ) -> Result<Position, Error> {
        let mut writer = Some(writer);

        self.block(|output| {
            let Some(consumer) = &mut output.consumer else {
                return Poll::Pending;
            };

            let position = output.client.start_connect(connect, consumer)?;
            output.stream = writer.as_ref().map(|writer| Arc::clone(writer.stream()));
            output.writer = writer.take();

            Poll::Ready(Ok(position))
        })
    }

    /// Waits until the bytes before the position are written.
    pub(crate) fn written(&self, position: Position) -> Result<(), Error> {
        self.block(|output| output.client.poll_written(position))
    }
}

fn timed_out() -> Error {
    Error::new(
        ErrorKind::StdIo(std::io::ErrorKind::TimedOut),
        "while waiting to send the packet",
    )
}
