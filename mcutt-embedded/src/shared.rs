//! State shared by the halves of a client.
//!
//! The [`ClientState`] decides what to send and when to wait. Here there are only the two locks:
//!
//! - The one of the state is locked only for short operations, never while waiting.
//! - The one of the [`Output`] is locked by the only future that writes to the socket, for its whole [`Turn`].
//!   It's taken only with the state locked and without waiting for it, so everyone is woken up by the state.
//!
//! The I/O of an async store is a [`Job`], done by one of the futures that are waiting. It's never in a `select`
//! with other events, so only the application can cancel it.
//!
//! If a future is dropped while it's writing, the bytes left stay in the buffer and they are written by the
//! other ones.

use core::cell::RefCell;
use core::future::poll_fn;
use core::num::NonZero;
use core::ops::Add;
use core::pin::pin;
use core::task::{Context, Poll};

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::MutexGuard;
use embassy_sync::waitqueue::MultiWakerRegistration;
use embassy_time::{Duration, Instant, TimeoutError, with_deadline};
use embedded_io_async::Write;
use mcutt_core::bip_buffer::{ArrayBuffer, Consumer};
use mcutt_core::logging::warn;
use mcutt_core::shared::{AsyncWait, Lock, Watched};
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_session::client::{
    ClientState, MAX_WRITES, Position, Unavailable, Written, after_failed_write,
};
use mcutt_session::records::{Operation, ToStore};
use mcutt_session::{Options, State as ConnState, session_id, write_chunk};
use mcutt_store::asynchronous::local::{AsyncStore, Records};

use crate::{BoundedStore, Error, WriterHalf};

type MqttError = mcutt_core::bytes::Error;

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

/// State of the client, with the types of this crate.
pub(crate) type Session<'a, T, const TX: usize> = ClientState<
    &'a mut <T as AsyncStore>::Index,
    <T as BoundedStore>::Queue,
    Time,
    &'a ArrayBuffer<TX>,
>;

type RecordsGuard<'d, 'a, M, T> = MutexGuard<'d, M, <T as AsyncStore>::Records<'a>>;

/// State of the client, with the futures to wake up when it changes.
pub(crate) struct State<'a, T: BoundedStore, const TX: usize> {
    pub(crate) client: Session<'a, T, TX>,
    wakers: MultiWakerRegistration<MAX_WAKERS>,
}

impl<T: BoundedStore, const TX: usize> Watched for State<'_, T, TX> {
    fn take_changed(&mut self) -> bool {
        self.client.take_changed()
    }
}

/// State shared by the halves of a client.
pub(crate) struct Shared<'a, M: RawMutex, T: BoundedStore + 'a, const TX: usize> {
    state: Mutex<M, RefCell<State<'a, T, TX>>>,
    /// Locked by the only [`Job`], with the state locked and without waiting like the [`Output`].
    records: embassy_sync::mutex::Mutex<M, T::Records<'a>>,
    /// It's [`Duration::MAX`] if it's disabled.
    keep_alive: Duration,
}

impl<'a, M, T, const TX: usize> Lock for Shared<'a, M, T, TX>
where
    M: RawMutex,
    T: BoundedStore,
{
    type State = State<'a, T, TX>;

    fn with<R>(&self, f: impl FnOnce(&mut Self::State) -> R) -> R {
        self.state.lock(|state| {
            let state = &mut *state.borrow_mut();
            let res = f(state);

            if state.take_changed() {
                state.wakers.wake();
            }

            res
        })
    }
}

impl<M, T, const TX: usize> AsyncWait for Shared<'_, M, T, TX>
where
    M: RawMutex,
    T: BoundedStore,
{
    // The wakers are limited, so the ones of the futures dropped are just woken up
    type Key = ();

    fn poll_wait<R>(
        &self,
        cx: &mut Context<'_>,
        (): &mut (),
        mut f: impl FnMut(&mut Self::State) -> Poll<R>,
    ) -> Poll<R> {
        self.state.lock(|state| {
            let state = &mut *state.borrow_mut();
            let res = f(state);

            // Before registering, or it would be woken up by its own change
            if state.take_changed() {
                state.wakers.wake();
            }
            if res.is_pending() {
                state.wakers.register(cx.waker());
            }

            res
        })
    }
}

impl<'a, M, T, const TX: usize> Shared<'a, M, T, TX>
where
    M: RawMutex,
    T: BoundedStore,
{
    /// Creates the state of a client that is not connected, with one end of the buffer.
    pub(crate) fn new(
        store: &'a mut T,
        options: Options,
        connect: &ConnectBuilder<'_>,
        buffer: &'a mut ArrayBuffer<TX>,
    ) -> Result<(Self, Consumer<&'a ArrayBuffer<TX>>), MqttError> {
        let (tx, consumer) = buffer.split();
        let keep_alive = connect.get_keepalive();
        let (index, records) = store.parts();

        let shared = Self {
            state: Mutex::new(RefCell::new(State {
                client: ClientState::new(index, options, tx)?,
                wakers: MultiWakerRegistration::new(),
            })),
            records: embassy_sync::mutex::Mutex::new(records),
            keep_alive: Duration::try_from(keep_alive.read())
                .ok()
                .filter(|_| keep_alive.is_enabled())
                .unwrap_or(Duration::MAX),
        };

        Ok((shared, consumer))
    }

    /// Calls the closure with the state of the client locked.
    pub(crate) fn client<R>(&self, f: impl FnOnce(&mut Session<'a, T, TX>) -> R) -> R {
        self.with(|state| f(&mut state.client))
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.client(|client| client.status().epoch())
    }

    /// Waits until the connection is closed or lost.
    pub(crate) async fn closed(&self, epoch: u64) {
        self.wait(
            |state| match state.client.status().ensure_open(epoch).is_err() {
                true => Poll::Ready(()),
                false => Poll::Pending,
            },
        )
        .await;
    }

    /// Waits until the application closes the connection.
    pub(crate) async fn disconnected(&self) {
        self.wait(|state| match state.client.state() {
            ConnState::Closed => Poll::Ready(()),
            _ => Poll::Pending,
        })
        .await;
    }
}

impl<'a, M, T, const TX: usize> Shared<'a, M, T, TX>
where
    M: RawMutex,
    T: BoundedStore,
{
    /// Waits until no operation of the store is in progress.
    pub(crate) async fn not_busy(&self) {
        self.wait(|state| match state.client.is_busy() {
            true => Poll::Pending,
            false => Poll::Ready(()),
        })
        .await;
    }

    /// Waits until there is an operation to do on the store, and no one is doing another one.
    ///
    /// It's started when it's ready, so the [`Job`] can't be ignored.
    pub(crate) async fn operation(&self) -> (Job<'_, 'a, M, T, TX>, Operation) {
        let (records, operation) = self
            .wait(|state| {
                let Ok(records) = self.records.try_lock() else {
                    return Poll::Pending;
                };

                match state.client.next_operation() {
                    Some(operation) => Poll::Ready((records, operation)),
                    None => Poll::Pending,
                }
            })
            .await;

        (Job::new(self, records), operation)
    }

    /// Discards what is in the store, if the Server doesn't have the Session.
    ///
    /// It must be done before [`ClientState::finish_connect`].
    pub(crate) async fn reset(
        &self,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
    ) -> Result<(), MqttError> {
        // There is no operation before the connection is accepted
        let records = self.records.lock().await;
        if !self.client(|client| client.start_reset(connect, connack))? {
            return Ok(());
        }

        let mut job = Job::new(self, records);
        let res = job.records().reset(session_id(connect)).await;

        job.finish(|client| client.finish_reset(res))
    }
}

/// The only operation in progress on the records of the store.
///
/// It's cancelled if it's dropped before it's finished.
pub(crate) struct Job<'d, 'a, M: RawMutex, T: BoundedStore + 'a, const TX: usize> {
    shared: &'d Shared<'a, M, T, TX>,
    /// It's [`None`] when it's finished.
    records: Option<RecordsGuard<'d, 'a, M, T>>,
}

impl<M: RawMutex, T: BoundedStore, const TX: usize> Drop for Job<'_, '_, M, T, TX> {
    fn drop(&mut self) {
        let Some(records) = self.records.take() else {
            return;
        };

        // Before the state changes, so the others can start the next one
        drop(records);
        self.shared.client(ClientState::cancel_operation);
    }
}

impl<'d, 'a, M, T, const TX: usize> Job<'d, 'a, M, T, TX>
where
    M: RawMutex,
    T: BoundedStore,
{
    fn new(shared: &'d Shared<'a, M, T, TX>, records: RecordsGuard<'d, 'a, M, T>) -> Self {
        Self {
            shared,
            records: Some(records),
        }
    }

    fn records(&mut self) -> &mut T::Records<'a> {
        self.records.as_mut().expect("the job is not finished")
    }

    /// Updates the state after the operation.
    fn finish<R>(mut self, f: impl FnOnce(&mut Session<'a, T, TX>) -> R) -> R {
        drop(self.records.take());

        self.shared.client(f)
    }

    /// Does the operation, the connection is lost on error.
    pub(crate) async fn run(mut self, operation: Operation) {
        let shared = self.shared;
        let records = self.records();

        let res = match operation {
            // The message is in the buffer of the records
            Operation::Read(pkid) => records
                .read(pkid, |publish| {
                    shared.client(|client| client.add_read(pkid, publish))
                })
                .await
                .flatten(),
            Operation::WritePubRel { pkid, seq } => records.write_pubrel(pkid, seq).await,
            Operation::Remove(pkid) => records.remove(pkid).await,
            Operation::InsertReceived(pkid) => records.insert_received(pkid).await,
            Operation::RemoveReceived(pkid) => records.remove_received(pkid).await,
        };

        // The socket is closed by the reader
        self.finish(|client| client.finish_operation(operation, res));
    }

    /// Stores a PUBLISH, then adds it to the buffer.
    async fn store(
        mut self,
        ToStore { pkid, seq, publish }: ToStore<'_>,
    ) -> Result<Option<Position>, MqttError> {
        let res = self.records().write(pkid, seq, publish).await;

        self.finish(|client| client.finish_publish(publish, res))
    }
}

/// Socket and end of the buffer used by who writes.
pub(crate) struct Output<'a, W, const TX: usize> {
    writer: W,
    consumer: Consumer<&'a ArrayBuffer<TX>>,
    /// Bytes accepted by the socket that still have to be flushed.
    accepted: usize,
}

pub(crate) type OutputMutex<'a, M, W, const TX: usize> =
    embassy_sync::mutex::Mutex<M, Output<'a, W, TX>>;

impl<'a, W, const TX: usize> Output<'a, W, TX> {
    pub(crate) const fn new(writer: W, consumer: Consumer<&'a ArrayBuffer<TX>>) -> Self {
        Self {
            writer,
            consumer,
            accepted: 0,
        }
    }
}

/// The only future that can write to the socket, until it's dropped.
pub(crate) struct Turn<'d, 'a, W, M: RawMutex, T: BoundedStore, const TX: usize> {
    /// It's [`None`] only while it's dropped.
    output: Option<MutexGuard<'d, M, Output<'a, W, TX>>>,
    shared: &'d Shared<'a, M, T, TX>,
}

impl<W, M: RawMutex, T: BoundedStore, const TX: usize> Drop for Turn<'_, '_, W, M, T, TX> {
    fn drop(&mut self) {
        drop(self.output.take());
        // After it, so they can take the turn
        self.shared.client(ClientState::finish_write);
    }
}

impl<'a, W, M, T, const TX: usize> Turn<'_, 'a, W, M, T, TX>
where
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    fn output(&mut self) -> &mut Output<'a, W, TX> {
        self.output.as_mut().expect("the turn is not dropped")
    }

    /// Starts to send the CONNECT on a new connection, discarding the bytes of the previous one.
    pub(crate) fn start_connect(
        &mut self,
        connect: &ConnectBuilder<'_>,
    ) -> Result<Position, MqttError> {
        let shared = self.shared;
        let output = self.output();
        output.accepted = 0;

        shared.client(|client| client.start_connect(connect, &mut output.consumer))
    }

    /// Writes the buffer, waiting for the socket for at most `max_blocked` each time.
    ///
    /// The connection is lost on error. It's cancel safe: the bytes left stay in the buffer.
    pub(crate) async fn write(&mut self, epoch: u64, max_blocked: Duration) -> Result<(), Error> {
        self.try_write(max_blocked).await.inspect_err(|err| {
            warn!("closing the connection on error: {}", err);

            self.shared.client(|client| client.lose(epoch));
        })
    }

    async fn try_write(&mut self, max_blocked: Duration) -> Result<(), Error> {
        let shared = self.shared;
        let Output {
            writer,
            consumer,
            accepted,
        } = self.output();

        for _ in 0..MAX_WRITES {
            if *accepted == 0 {
                shared.client(|client| client.fill(consumer))?;

                let chunk = write_chunk(consumer.read());
                if chunk.is_empty() {
                    return Ok(());
                }

                *accepted = not_blocked(shared, max_blocked, writer.write(chunk)).await?;
                if *accepted == 0 {
                    return Err(Error::Io(embedded_io_async::ErrorKind::WriteZero));
                }
            }

            // Left in the buffer until then, so they are never forgotten if the future is dropped
            not_blocked(shared, max_blocked, writer.flush()).await?;

            let written = Written {
                accepted: core::mem::take(accepted),
                progress: true,
                blocked: false,
            };
            shared.client(|client| client.written(consumer, written));
        }

        Ok(())
    }
}

/// Waits for the socket, it's an error if it's full for longer than the maximum.
async fn not_blocked<M, T, F, O, E, const TX: usize>(
    shared: &Shared<'_, M, T, TX>,
    max: Duration,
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
        if poll.is_pending() {
            shared.client(ClientState::block);
        }

        poll
    });

    with_timeout(max, written)
        .await
        .map_err(|_| Error::TimedOut)?
        .map_err(|error| Error::io(&error))
}

/// Wakes up the other futures when it's dropped, if there are bytes that only they can write.
struct Leave<'d, 'a, M: RawMutex, T: BoundedStore, const TX: usize>(&'d Shared<'a, M, T, TX>);

impl<M: RawMutex, T: BoundedStore, const TX: usize> Drop for Leave<'_, '_, M, T, TX> {
    fn drop(&mut self) {
        self.0.client(|client| {
            if client.has_output() {
                client.finish_write();
            }
        });
    }
}

/// Closes the connection for the application when it's dropped.
struct CloseGuard<'d, 'a, M: RawMutex, T: BoundedStore, const TX: usize>(&'d Shared<'a, M, T, TX>);

impl<M: RawMutex, T: BoundedStore, const TX: usize> Drop for CloseGuard<'_, '_, M, T, TX> {
    fn drop(&mut self) {
        self.0.client(ClientState::close);
    }
}

impl<'d, 'a, W, M, T, const TX: usize> WriterHalf<'d, 'a, W, M, T, TX>
where
    W: Write,
    M: RawMutex,
    T: BoundedStore,
{
    /// Waits for the turn, also without something to write.
    pub(crate) async fn turn(self) -> Turn<'d, 'a, W, M, T, TX> {
        let output = self
            .shared
            .wait(|_| match self.output.try_lock() {
                Ok(output) => Poll::Ready(output),
                Err(_) => Poll::Pending,
            })
            .await;

        Turn {
            output: Some(output),
            shared: self.shared,
        }
    }

    /// Waits until there is something to write and no one is doing it, then writes it.
    ///
    /// There could be more to write after it.
    pub(crate) async fn write(self) -> Result<(), Error> {
        let (output, epoch) = self
            .shared
            .wait(|state| {
                if !state.client.has_output() {
                    return Poll::Pending;
                }

                match self.output.try_lock() {
                    Ok(output) => Poll::Ready((output, state.client.status().epoch())),
                    Err(_) => Poll::Pending,
                }
            })
            .await;

        let mut turn = Turn {
            output: Some(output),
            shared: self.shared,
        };

        // The turn must end when the connection is lost, or the client can't connect again
        match select(
            self.shared.closed(epoch),
            turn.write(epoch, self.max_blocked()),
        )
        .await
        {
            Either::First(()) => Ok(()),
            Either::Second(res) => res,
        }
    }

    /// Writes without waiting, the bytes left will be written later.
    pub(crate) fn try_write(self) -> Result<(), Error> {
        match embassy_futures::poll_once(self.write()) {
            Poll::Ready(res) => res,
            Poll::Pending => Ok(()),
        }
    }

    /// Returns how long the socket can be full before the connection is lost.
    ///
    /// If it can be polled at the same time, `recv` already detects it.
    fn max_blocked(self) -> Duration {
        match self.unavailable {
            Unavailable::Wait => Duration::MAX,
            Unavailable::Fail => self.shared.keep_alive,
        }
    }

    /// Calls the operation until it's ready, writing to the socket what it could be waiting for.
    async fn run<R>(
        self,
        mut operation: impl FnMut(&mut Session<'a, T, TX>) -> Poll<Result<R, MqttError>>,
    ) -> Result<R, Error> {
        let _leave = Leave(self.shared);

        loop {
            let ready = self.shared.wait(|state| operation(&mut state.client));

            let err = match select3(ready, self.shared.operation(), self.write()).await {
                Either3::First(res) => return res.map_err(Error::from),
                Either3::Second((job, operation)) => {
                    job.run(operation).await;

                    continue;
                }
                Either3::Third(Ok(())) => continue,
                Either3::Third(Err(err)) => err,
            };

            let res = after_failed_write(self.shared.client(&mut operation), err);
            if let Poll::Ready(res) = res {
                return res;
            }
        }
    }

    /// Adds a packet to the buffer, then waits until it's written to the socket.
    pub(crate) async fn send<R: Copy>(
        self,
        mut push: impl FnMut(&mut Session<'a, T, TX>) -> Poll<Result<(R, Position), MqttError>>,
    ) -> Result<R, Error> {
        let mut added = None;

        self.run(|client| client.poll_sent(&mut added, &mut push))
            .await
    }

    /// Sends a PUBLISH, if it's dropped while waiting nothing is sent.
    pub(crate) async fn send_publish(self, publish: &PublishBuilder<'_>) -> Result<(), Error> {
        let shared = self.shared;
        let mut added = None;

        let storing = self
            .run(|client| {
                // It's always free when the PUBLISH must be stored, since no other operation is in progress
                let records = shared.records.try_lock().ok();

                client
                    .poll_publish_started(&mut added, publish, self.unavailable)
                    .map_ok(|started| started.zip(records))
            })
            .await?;

        let Some((to_store, records)) = storing else {
            return Ok(());
        };

        let position = Job::new(shared, records).store(to_store).await?;
        if let Some(position) = position {
            // The packet is stored, so it's sent again if the connection is lost
            let _: Result<(), Error> = self.run(|client| client.poll_written(position)).await;
        }

        Ok(())
    }

    /// Reserves a packet identifier, waiting for a free one only if it can be received.
    pub(crate) async fn reserve(self) -> Result<NonZero<u16>, Error> {
        if self.unavailable == Unavailable::Fail {
            return self
                .shared
                .client(ClientState::reserve_pkid)
                .map_err(Error::from);
        }

        self.shared
            .wait(|state| state.client.poll_reserve_pkid())
            .await
            .map_err(Error::from)
    }

    /// Sends the DISCONNECT and closes the connection.
    ///
    /// Nothing is sent if it's lost.
    pub(crate) async fn send_disconnect(self) -> Result<(), Error> {
        let position = self.run(ClientState::poll_disconnect).await?;
        // Also if the future is dropped after this
        let _guard = CloseGuard(self.shared);

        match position {
            Some(position) => self.run(|client| client.poll_written(position)).await,
            None => Ok(()),
        }
    }
}
