//! Limits how many PUBLISH are in flight.

use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_session::closed_error;

/// Semaphore with a slot for each PUBLISH in flight, given in order to the threads waiting.
///
/// It has its own lock, never held while writing to the socket or with the one of the session. So
/// the acknowledgements are handled while the threads are waiting.
#[derive(Debug)]
pub(crate) struct Semaphore {
    max: usize,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    /// Slots taken, they can be more than the maximum after [`Semaphore::set_used`].
    used: usize,
    next_ticket: u64,
    /// Tickets of the threads waiting, in order.
    waiting: VecDeque<u64>,
    /// The application closed the connection.
    closed: bool,
    /// The connection was lost, no slot can be freed until the client reconnects.
    down: bool,
    reader_dropped: bool,
}

impl State {
    /// Checks that a slot can still be freed.
    fn ensure_open(&self) -> Result<(), Error> {
        if self.closed || (self.down && self.reader_dropped) {
            return Err(closed_error());
        }

        if self.reader_dropped {
            return Err(Error::new(ErrorKind::Invalid, "the reader was dropped"));
        }

        if self.down {
            return Err(Error::new(ErrorKind::MaxInflight, "the connection is lost"));
        }

        Ok(())
    }
}

/// Slot of the [`Semaphore`], it's free again when dropped.
#[derive(Debug)]
#[must_use]
pub(crate) struct Permit<'a>(&'a Semaphore);

impl Permit<'_> {
    /// Keeps the slot taken, until [`Semaphore::release`].
    pub(crate) fn forget(self) {
        std::mem::forget(self);
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Semaphore {
    pub(crate) fn new(max: NonZero<u16>) -> Self {
        Self {
            max: max.get().into(),
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Locks the state. It's always valid, since nothing can panic while changing it.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the state and wakes up the threads waiting.
    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());

        // All of them, since only the first one can take the slot
        self.changed.notify_all();
    }

    /// Frees a slot.
    pub(crate) fn release(&self) {
        self.release_many(1);
    }

    /// Frees many slots.
    pub(crate) fn release_many(&self, slots: usize) {
        self.update(|state| state.used = state.used.saturating_sub(slots));
    }

    /// Sets how many slots are taken, even if they are more than the maximum.
    pub(crate) fn set_used(&self, used: usize) {
        self.update(|state| state.used = used);
    }

    /// Sets if the connection was lost, it stops the threads waiting.
    ///
    /// The free slots can still be taken.
    pub(crate) fn set_down(&self, down: bool) {
        self.update(|state| state.down = down);
    }

    /// Returns `true` if the reader was dropped, so the client can't reconnect.
    pub(crate) fn is_reader_dropped(&self) -> bool {
        self.lock().reader_dropped
    }

    /// Stops the threads waiting, since the connection was closed.
    pub(crate) fn close(&self) {
        self.update(|state| state.closed = true);
    }

    /// Takes a slot, without waiting.
    pub(crate) fn try_acquire(&self) -> Result<Permit<'_>, Error> {
        let mut state = self.lock();

        if state.used >= self.max || !state.waiting.is_empty() {
            return Err(Error::new(
                ErrorKind::MaxInflight,
                "wait for an acknowledgement",
            ));
        }

        state.used += 1;

        Ok(Permit(self))
    }

    /// Takes a slot, waiting for a free one until the deadline.
    pub(crate) fn acquire(&self, deadline: Option<Instant>) -> Result<Permit<'_>, Error> {
        let mut state = self.lock();

        let ticket = state.next_ticket;
        state.next_ticket += 1;
        state.waiting.push_back(ticket);

        loop {
            if state.used < self.max && state.waiting.front() == Some(&ticket) {
                state.used += 1;
                state.waiting.pop_front();
                drop(state);

                // There could be a free slot for the next one too
                self.changed.notify_all();

                return Ok(Permit(self));
            }

            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));

            let res = match left {
                Some(left) if left.is_zero() => Err(Error::new(
                    ErrorKind::MaxInflight,
                    "timeout while waiting for an acknowledgement",
                )),
                _ => state.ensure_open(),
            };

            if let Err(err) = res {
                state.waiting.retain(|waiting| *waiting != ticket);
                drop(state);

                // It could have been the first one
                self.changed.notify_all();

                return Err(err);
            }

            state = match left {
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(left) => {
                    self.changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

/// Held by the reader, no slot can be freed by an acknowledgement after it's dropped.
#[derive(Debug)]
pub(crate) struct ReaderGuard(pub(crate) Arc<Semaphore>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.update(|state| state.reader_dropped = true);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};
    use std::thread::Scope;
    use std::time::Duration;

    use pretty_assertions::assert_eq;

    use super::*;

    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(5);

    fn semaphore(max: u16) -> Semaphore {
        Semaphore::new(NonZero::new(max).unwrap())
    }

    /// Waits until there are this many threads in the queue.
    fn wait_queue(semaphore: &Semaphore, len: usize) {
        let start = Instant::now();

        while semaphore.lock().waiting.len() != len {
            assert!(start.elapsed() < LONG, "the threads are not waiting");
            std::thread::yield_now();
        }
    }

    /// Takes the slots from many threads, returning their index when they have one.
    fn spawn<'s>(
        scope: &'s Scope<'s, '_>,
        semaphore: &'s Semaphore,
        threads: usize,
    ) -> Receiver<usize> {
        let (tx, rx) = channel();

        for i in 0..threads {
            let tx = tx.clone();
            scope.spawn(move || {
                semaphore.acquire(None).unwrap().forget();
                tx.send(i).unwrap();
            });
            wait_queue(semaphore, i + 1);
        }

        rx
    }

    #[test]
    fn in_order() {
        let semaphore = semaphore(1);
        semaphore.acquire(None).unwrap().forget();

        std::thread::scope(|scope| {
            let rx = spawn(scope, &semaphore, 5);
            assert!(rx.recv_timeout(SHORT).is_err());

            for i in 0..5 {
                semaphore.release();
                assert_eq!(rx.recv_timeout(LONG), Ok(i));
                assert!(rx.recv_timeout(Duration::from_millis(5)).is_err());
            }
        });
    }

    #[test]
    fn many_slots_at_once() {
        let semaphore = semaphore(4);
        semaphore.set_used(4);

        std::thread::scope(|scope| {
            let rx = spawn(scope, &semaphore, 4);

            semaphore.set_used(1);
            let mut ids: Vec<_> = (0..3).map(|_| rx.recv_timeout(LONG).unwrap()).collect();
            ids.sort_unstable();
            assert_eq!(ids, [0, 1, 2]);
            assert!(rx.recv_timeout(SHORT).is_err());

            semaphore.release();
            assert_eq!(rx.recv_timeout(LONG), Ok(3));
        });
    }

    #[test]
    fn over_the_maximum() {
        let semaphore = semaphore(2);
        semaphore.set_used(4);

        for _ in 0..2 {
            semaphore.release();
            let err = semaphore.try_acquire().unwrap_err();
            assert_eq!(err.kind(), ErrorKind::MaxInflight);
        }

        semaphore.release();
        semaphore.try_acquire().unwrap().forget();
        assert!(semaphore.try_acquire().is_err());
    }

    #[test]
    fn permit_is_released_when_dropped() {
        let semaphore = semaphore(1);

        drop(semaphore.try_acquire().unwrap());
        drop(semaphore.acquire(None).unwrap());

        semaphore.try_acquire().unwrap().forget();
        assert!(semaphore.try_acquire().is_err());
    }

    #[test]
    fn timeout_does_not_block_the_next_ones() {
        let semaphore = semaphore(1);
        // A free slot is taken even after the deadline
        semaphore.acquire(Some(Instant::now())).unwrap().forget();

        std::thread::scope(|scope| {
            let timeout = scope.spawn(|| {
                semaphore
                    .acquire(Some(Instant::now() + SHORT))
                    .map(Permit::forget)
            });
            wait_queue(&semaphore, 1);
            let next = scope.spawn(|| semaphore.acquire(None).map(Permit::forget));
            wait_queue(&semaphore, 2);

            let err = timeout.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), ErrorKind::MaxInflight);

            semaphore.release();
            next.join().unwrap().unwrap();
        });
    }

    #[test]
    fn stops_waiting() {
        for (reader, kind) in [(false, ErrorKind::Closed), (true, ErrorKind::Invalid)] {
            let semaphore = Arc::new(semaphore(1));
            let guard = ReaderGuard(Arc::clone(&semaphore));
            semaphore.try_acquire().unwrap().forget();

            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| semaphore.acquire(None).map(Permit::forget));
                wait_queue(&semaphore, 1);

                if reader {
                    drop(guard);
                } else {
                    semaphore.close();
                }

                let err = waiting.join().unwrap().unwrap_err();
                assert_eq!(err.kind(), kind);
            });

            // A free slot can still be used
            semaphore.release();
            semaphore.acquire(None).unwrap().forget();
            assert!(semaphore.acquire(None).is_err());
        }
    }

    #[test]
    fn does_not_wait_while_down() {
        let semaphore = Arc::new(semaphore(1));
        let guard = ReaderGuard(Arc::clone(&semaphore));
        semaphore.try_acquire().unwrap().forget();

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| semaphore.acquire(None).map(Permit::forget));
            wait_queue(&semaphore, 1);
            semaphore.set_down(true);

            let err = waiting.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), ErrorKind::MaxInflight);
        });

        // Free slots can be used
        semaphore.release();
        semaphore.acquire(None).unwrap().forget();

        // It waits again
        semaphore.set_down(false);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| semaphore.acquire(None).map(Permit::forget));
            wait_queue(&semaphore, 1);
            semaphore.release_many(1);
            waiting.join().unwrap().unwrap();
        });

        semaphore.set_down(true);
        drop(guard);
        assert!(semaphore.is_reader_dropped());
        let err = semaphore.acquire(None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);
    }
}
