//! State shared by the halves of a client.
//!
//! The [`ClientState`] decides what to send and when to wait. Here there is only what depends on tokio: the
//! lock with the tasks to wake up, and the writes to the socket.
//!
//! Only one task at a time writes to the socket, the one that has the [`Turn`]. The state is not locked in the
//! meantime, so the other ones can add their packets to the buffer and it writes them too. There is no await
//! during a turn, and every task that is waiting is woken up after it. So none of them depends on a future
//! that could not be polled anymore.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZero;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use mcutt_core::bip_buffer::{Consumer, HeapBuffer};
use mcutt_core::bytes::Error;
use mcutt_core::logging::{debug, warn};
use mcutt_core::shared::{AsyncWait, Lock, Watched};
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_session::client::{
    ClientState, MAX_WRITES, Position, Unavailable, Written, after_failed_write,
};
use mcutt_session::{Options, State, Status, write_chunk};
use mcutt_store::Store;
use tokio::time::Instant;

use crate::stream::Stream;

type Buffer = Arc<HeapBuffer>;

type Client<T> = ClientState<T, VecDeque<NonZero<u16>>, Instant, Buffer>;

/// Result of a write, with the socket if it's full.
type WriteResult = Result<Option<Arc<Stream>>, Error>;

/// State of the client, with what is needed to write to the socket.
#[derive(Debug)]
pub(crate) struct Output<T> {
    pub(crate) client: Client<T>,
    /// It's [`None`] while a task is writing.
    consumer: Option<Consumer<Buffer>>,
    /// Replaced together with the bytes in the buffer, so they are never written to another connection.
    ///
    /// It's empty until the first connection.
    stream: Option<Arc<Stream>>,
}

impl<T> Watched for Output<T> {
    fn take_changed(&mut self) -> bool {
        self.client.take_changed()
    }
}

/// What the reader is waiting for, except for the socket.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Interest {
    /// The connection, it's always woken up when it's closed.
    pub(crate) epoch: u64,
    /// Some bytes were left in the buffer, and no one is writing them.
    pub(crate) output: bool,
    /// There is space for another response.
    pub(crate) space: bool,
}

impl Interest {
    fn is_ready<T>(self, output: &Output<T>) -> bool {
        output.client.status().ensure_open(self.epoch).is_err()
            || (self.output && output.consumer.is_some() && output.client.has_output())
            || (self.space && output.client.can_read())
    }
}

/// Tasks to wake up when the state changes.
///
/// The wakers removed must be dropped after unlocking the state. One could be the last reference to a task, and
/// its futures lock the state when they are dropped.
#[derive(Debug, Default)]
struct Waiting {
    /// One for each future, removed when it's dropped.
    tasks: BTreeMap<u64, Waker>,
    /// Key of the next future.
    next: u64,
    /// Apart from the others, to not wake it up every time that a packet is sent.
    reader: Option<(Interest, Waker)>,
}

impl Waiting {
    /// Registers the task of a future until the next change, returning the waker that it replaces.
    fn register(&mut self, key: &mut Option<u64>, waker: &Waker) -> Option<Waker> {
        let key = *key.get_or_insert_with(|| {
            let key = self.next;
            self.next += 1;

            key
        });

        self.tasks.insert(key, waker.clone())
    }

    /// Forgets the task of a future, it does nothing if it was already woken up.
    fn remove(&mut self, key: &mut Option<u64>) -> Option<Waker> {
        key.take().and_then(|key| self.tasks.remove(&key))
    }
}

#[derive(Debug)]
struct Locked<T> {
    output: Output<T>,
    waiting: Waiting,
}

/// Guard of the state, it wakes up the tasks when it's dropped.
struct Guard<'a, T> {
    /// It's [`None`] only while it's dropped.
    locked: Option<MutexGuard<'a, Locked<T>>>,
    /// The thread was already panicking, for example if it's dropping the client.
    panicking: bool,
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
        let Some(mut locked) = self.locked.take() else {
            return;
        };

        if !self.panicking && std::thread::panicking() {
            locked.output.client.poison();
        }
        if !locked.output.take_changed() {
            return;
        }

        let Locked { output, waiting } = &mut *locked;
        let reader = waiting
            .reader
            .take_if(|(interest, _)| interest.is_ready(output));
        let tasks = std::mem::take(&mut waiting.tasks);

        // The tasks could be polled immediately by other threads
        drop(locked);

        if let Some((_, waker)) = reader {
            waker.wake();
        }
        tasks.into_values().for_each(Waker::wake);
    }
}

/// State shared by the halves of a client.
#[derive(Debug)]
pub(crate) struct Shared<T> {
    /// Never locked while writing to the socket, or waiting for it.
    locked: Mutex<Locked<T>>,
}

impl<T> Lock for Shared<T> {
    type State = Output<T>;

    fn with<R>(&self, f: impl FnOnce(&mut Output<T>) -> R) -> R {
        f(&mut self.lock().output)
    }
}

impl<T> AsyncWait for Shared<T> {
    type Key = Option<u64>;

    fn poll_wait<R>(
        &self,
        cx: &mut Context<'_>,
        key: &mut Option<u64>,
        mut f: impl FnMut(&mut Output<T>) -> Poll<R>,
    ) -> Poll<R> {
        let mut guard = self.lock();

        let res = f(&mut guard.output);
        let old = if res.is_pending() {
            guard.waiting.register(key, cx.waker())
        } else {
            guard.waiting.remove(key)
        };

        drop(guard);
        drop(old);

        res
    }

    fn cancel(&self, key: &mut Option<u64>) {
        if key.is_none() {
            return;
        }

        let old = self.lock().waiting.remove(key);
        drop(old);
    }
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
            panicking: std::thread::panicking(),
        }
    }

    pub(crate) fn status(&self) -> Status {
        self.with(|output| output.client.status())
    }

    pub(crate) fn state(&self) -> State {
        self.status().state()
    }

    /// Waits until the application closes the connection.
    pub(crate) async fn disconnected(&self) {
        self.wait(|output| match output.client.state() {
            State::Closed => Poll::Ready(()),
            _ => Poll::Pending,
        })
        .await;
    }

    /// Waits for a change that the reader is interested in. There is only one reader.
    pub(crate) async fn changed(&self, interest: Interest) {
        std::future::poll_fn(|cx| {
            let mut guard = self.lock();

            if interest.is_ready(&guard.output) {
                return Poll::Ready(());
            }

            let old = guard.waiting.reader.replace((interest, cx.waker().clone()));

            drop(guard);
            drop(old);

            Poll::Pending
        })
        .await;
    }

    /// Closes the Network Connection, waking up the tasks waiting on it.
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

    /// Starts to write, if there is something to write and no other task is doing it.
    ///
    /// The turn locks the state when it's dropped, so it must be returned by the closure.
    fn start_turn<'a>(&'a self, output: &mut Output<T>) -> Option<Turn<'a, T>> {
        if !output.client.has_output() {
            return None;
        }

        let stream = Arc::clone(output.stream.as_ref()?);
        let consumer = output.consumer.take()?;

        Some(Turn {
            shared: self,
            consumer: Some(consumer),
            stream,
            epoch: output.client.status().epoch(),
        })
    }
}

/// Shuts down the socket, waking up the tasks waiting on it.
fn shutdown(stream: Option<&Stream>) {
    if let Some(Err(error)) = stream.map(Stream::shutdown) {
        // The connection could already be closed by the peer
        debug!("couldn't shutdown the socket: {}", error);
    }
}

/// The only task that can write to the socket, until it's dropped.
struct Turn<'a, T> {
    shared: &'a Shared<T>,
    /// Returned at the end of the turn.
    consumer: Option<Consumer<Buffer>>,
    stream: Arc<Stream>,
    epoch: u64,
}

impl<T> Turn<'_, T>
where
    T: Store,
{
    /// Writes the buffer without waiting.
    ///
    /// Returns the socket if it's full. Otherwise everything was written, or it's the turn of another task.
    ///
    /// The connection is lost on error, since a packet could be partially written.
    fn write(mut self) -> WriteResult {
        for left in (0..MAX_WRITES).rev() {
            let Some(consumer) = &self.consumer else {
                break;
            };

            let written = match self.stream.try_write(write_chunk(consumer.read())) {
                Ok(written) => written,
                Err(error) => return Err(self.fail(Error::from_io(&error, "while writing"))),
            };

            if let Err(err) = self.end_write(written, left == 0) {
                return Err(self.fail(err));
            }

            if written.blocked {
                return Ok(Some(Arc::clone(&self.stream)));
            }
        }

        Ok(None)
    }

    /// Updates the state after a write, the turn is ended if there is nothing else to do.
    fn end_write(&mut self, written: Written, last: bool) -> Result<(), Error> {
        let Self {
            shared, consumer, ..
        } = self;

        shared.with(|output| {
            let Some(current) = consumer else {
                return Ok(());
            };

            let has_more = output.client.advance(current, written)?;

            // With the same lock, or a packet added in the meantime could be left in the buffer
            if last || !has_more {
                output.consumer = consumer.take();
                output.client.finish_write();
            }

            Ok(())
        })
    }

    /// Closes the connection after an error, if it's still open.
    fn fail(self, err: Error) -> Error {
        // It's the reason of the error
        if let Err(closed) = self.shared.status().ensure_open(self.epoch) {
            return closed;
        }

        warn!("closing the connection on error: {}", err);

        // The turn is dropped
        err
    }
}

impl<T> Drop for Turn<'_, T> {
    fn drop(&mut self) {
        // There was an error or a panic, and the other tasks would wait forever
        let Some(consumer) = self.consumer.take() else {
            return;
        };

        self.shared.lose(self.epoch);
        // After it, since a new connection can start now
        self.shared.with(|output| {
            output.consumer = Some(consumer);
            output.client.finish_write();
        });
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
                    stream: None,
                },
                waiting: Waiting::default(),
            }),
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
    /// Returns the result of the closure, and the socket if it's full.
    pub(crate) fn push<R>(
        &self,
        push: impl FnOnce(&mut Output<T>) -> Result<R, Error>,
    ) -> Result<(R, WriteResult), Error> {
        let (res, turn) = self.with(|output| {
            let res = push(output)?;

            Ok((res, self.start_turn(output)))
        })?;

        Ok((res, turn.map_or(Ok(None), Turn::write)))
    }

    /// Writes the bytes left without waiting, also the ones that only the TLS session knows about.
    pub(crate) fn flush(&self, stream: &Stream, epoch: u64) -> Result<(), Error> {
        let ((), written) = self.push(|_| Ok(()))?;
        written?;

        if stream.has_pending() {
            stream.try_write(&[]).map_err(|error| {
                self.lose(epoch);

                Error::from_io(&error, "while writing")
            })?;
        }

        Ok(())
    }

    /// Calls the operation until it's ready, writing to the socket what it could be waiting for.
    ///
    /// Everyone that waits also writes, so it doesn't matter if the other futures are not polled anymore.
    async fn run<R>(
        &self,
        mut operation: impl FnMut(&mut Output<T>) -> Poll<Result<R, Error>>,
    ) -> Result<R, Error> {
        enum Event<'a, T, R> {
            Ready(Result<R, Error>),
            Turn(Turn<'a, T>),
            Writable,
        }

        // Usually it never waits, but the other tasks must run anyway
        tokio::task::coop::consume_budget().await;

        let mut full: Option<Arc<Stream>> = None;

        loop {
            let event = {
                let next = self.wait(|output| match operation(output) {
                    Poll::Ready(res) => Poll::Ready(Event::Ready(res)),
                    // It would fail until the socket is writable
                    Poll::Pending if full.is_some() => Poll::Pending,
                    Poll::Pending => self
                        .start_turn(output)
                        .map_or(Poll::Pending, |turn| Poll::Ready(Event::Turn(turn))),
                });

                tokio::select! {
                    biased;

                    event = next => event,
                    // The error is returned by the next write
                    _ = writable(full.as_deref()) => Event::Writable,
                }
            };

            full = match event {
                Event::Ready(res) => return res,
                Event::Writable => None,
                Event::Turn(turn) => match turn.write() {
                    Ok(full) => full,
                    Err(err) => match after_failed_write(self.with(&mut operation), err) {
                        Poll::Ready(res) => return res,
                        Poll::Pending => None,
                    },
                },
            };
        }
    }

    /// Adds a packet to the buffer, then waits until it's written to the socket.
    pub(crate) async fn send<R: Copy>(
        &self,
        mut push: impl FnMut(&mut Client<T>) -> Poll<Result<(R, Position), Error>>,
    ) -> Result<R, Error> {
        let mut added = None;

        self.run(|output| output.client.poll_sent(&mut added, &mut push))
            .await
    }

    /// Sends a PUBLISH, if it's dropped while waiting nothing is sent.
    pub(crate) async fn publish(
        &self,
        publish: &PublishBuilder<'_>,
        unavailable: Unavailable,
    ) -> Result<(), Error> {
        let mut added = None;

        self.run(|output| {
            output
                .client
                .poll_publish_sent(&mut added, publish, unavailable)
        })
        .await
    }

    /// Sends the DISCONNECT and closes the Network Connection, see [`Shared::close`].
    ///
    /// Nothing is sent if it's lost.
    pub(crate) async fn disconnect(&self) -> Result<(), Error> {
        let position = self.run(|output| output.client.poll_disconnect()).await?;
        // Also if the future is dropped after this
        let _guard = CloseGuard(self);

        match position {
            Some(position) => self.written(position).await,
            None => Ok(()),
        }
    }

    /// Starts to send the CONNECT, after the task that is still writing to the previous connection.
    ///
    /// It's an error if the client is already connected, or if it was closed in the meantime.
    pub(crate) async fn start_connect(
        &self,
        stream: &Arc<Stream>,
        connect: &ConnectBuilder<'_>,
    ) -> Result<Position, Error> {
        self.wait(|output| {
            let Some(consumer) = &mut output.consumer else {
                return Poll::Pending;
            };

            let res = output.client.start_connect(connect, consumer);
            if res.is_ok() {
                output.stream = Some(Arc::clone(stream));
            }

            Poll::Ready(res)
        })
        .await
    }

    /// Waits until the bytes before the position are written.
    pub(crate) async fn written(&self, position: Position) -> Result<(), Error> {
        self.run(|output| output.client.poll_written(position))
            .await
    }
}

/// Waits until the socket could be writable, forever if there is none.
pub(crate) async fn writable(stream: Option<&Stream>) -> std::io::Result<()> {
    match stream {
        Some(stream) => stream.writable().await,
        None => std::future::pending().await,
    }
}

/// Closes the connection when it's dropped, unless it's disarmed.
pub(crate) struct LoseGuard<'a, T> {
    shared: &'a Shared<T>,
    epoch: u64,
}

impl<'a, T> LoseGuard<'a, T> {
    pub(crate) fn new(shared: &'a Shared<T>, epoch: u64) -> Self {
        Self { shared, epoch }
    }

    pub(crate) fn disarm(self) {
        std::mem::forget(self);
    }
}

impl<T> Drop for LoseGuard<'_, T> {
    fn drop(&mut self) {
        self.shared.lose(self.epoch);
    }
}

/// Closes the connection for the application when it's dropped.
struct CloseGuard<'a, T>(&'a Shared<T>);

impl<T> Drop for CloseGuard<'_, T> {
    fn drop(&mut self) {
        self.0.close();
    }
}
