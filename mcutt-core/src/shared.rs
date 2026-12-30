//! State shared by the halves of a client.
//!
//! The state doesn't know how it's locked, or who is waiting for it to change. Each client implements the
//! traits with the types of its platform: [`AsyncWait`] for the futures, or `BlockingWait` for the threads.

use core::fmt::{self, Debug};
use core::pin::Pin;
use core::task::{Context, Poll};
#[cfg(feature = "std")]
use std::time::Instant;

/// State that knows when someone could be waiting for its last change.
pub trait Watched {
    /// Returns `true` if everyone that is waiting must be woken up, only once for each change.
    fn take_changed(&mut self) -> bool;
}

/// Lock for a state that is changed by many tasks or threads.
pub trait Lock {
    /// The state that is locked.
    type State: Watched;

    /// Calls the closure with the state locked.
    ///
    /// The closure must be short and it can't lock the state again.
    ///
    /// After it, everyone that is waiting must be woken up if the state [changed](Watched::take_changed).
    /// It must be all of them: one alone could be a future that is not polled anymore.
    fn with<R>(&self, f: impl FnOnce(&mut Self::State) -> R) -> R;
}

/// [`Lock`] with futures that wait for the state to change.
pub trait AsyncWait: Lock {
    /// Identifies a future that is waiting, the default is for one that was never polled.
    ///
    /// It's `()` if the futures are not told apart.
    type Key: Default;

    /// Calls the closure with the state locked, and registers the task if it's pending.
    ///
    /// The task is registered before the state is unlocked, so it can't miss a change. The key must always be
    /// the same one for a future.
    fn poll_wait<R>(
        &self,
        cx: &mut Context<'_>,
        key: &mut Self::Key,
        f: impl FnMut(&mut Self::State) -> Poll<R>,
    ) -> Poll<R>;

    /// The future is not waiting anymore, so its task can be forgotten.
    ///
    /// By default it does nothing, and the task is woken up by the next change anyway.
    fn cancel(&self, _key: &mut Self::Key) {}

    /// Waits until the closure is ready, it's called again each time the state changes.
    ///
    /// The state is not locked while waiting. The future can be dropped at any time, but not with the state
    /// locked since it [cancels](AsyncWait::cancel) the wait.
    fn wait<R, F>(&self, f: F) -> Wait<'_, Self, F>
    where
        F: FnMut(&mut Self::State) -> Poll<R>,
    {
        Wait {
            lock: self,
            key: Self::Key::default(),
            f,
        }
    }
}

/// Future returned by [`AsyncWait::wait`].
///
/// It can be sent to other threads if the lock and the closure can.
#[must_use = "futures do nothing unless they are polled"]
pub struct Wait<'a, L: AsyncWait + ?Sized, F> {
    lock: &'a L,
    key: L::Key,
    f: F,
}

// The key and the closure are never pinned
impl<L: AsyncWait + ?Sized, F> Unpin for Wait<'_, L, F> {}

impl<L: AsyncWait + ?Sized, F> Drop for Wait<'_, L, F> {
    fn drop(&mut self) {
        self.lock.cancel(&mut self.key);
    }
}

impl<L, F, R> Future for Wait<'_, L, F>
where
    L: AsyncWait + ?Sized,
    F: FnMut(&mut L::State) -> Poll<R>,
{
    type Output = R;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<R> {
        let Self { lock, key, f } = self.get_mut();

        lock.poll_wait(cx, key, f)
    }
}

impl<L: AsyncWait + ?Sized, F> Debug for Wait<'_, L, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Wait").finish_non_exhaustive()
    }
}

/// [`Lock`] with threads that wait for the state to change.
#[cfg(feature = "std")]
pub trait BlockingWait: Lock {
    /// Blocks until the closure is ready, it's called again each time the state changes.
    ///
    /// The state is not locked while waiting. Returns [`None`] if it's still pending after the deadline.
    fn wait_until<R>(
        &self,
        deadline: Option<Instant>,
        f: impl FnMut(&mut Self::State) -> Poll<R>,
    ) -> Option<R>;
}
