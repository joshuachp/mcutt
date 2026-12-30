//! Timer implemented with a Windows waitable timer.
//!
//! The [`mio::Poll`] waits on an I/O completion port, which cannot wait on the handle of a timer.
//! The system thread pool waits on it instead, and wakes up the poll with a [`mio::Waker`].

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mcutt_core::logging::error;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{
    CancelWaitableTimer, CreateWaitableTimerExW, INFINITE, RegisterWaitForSingleObject,
    SYNCHRONIZATION_SYNCHRONIZE, SetWaitableTimer, TIMER_MODIFY_STATE, UnregisterWaitEx,
    WT_EXECUTEINWAITTHREAD,
};

/// State shared with the callback.
#[derive(Debug)]
struct Shared {
    expired: AtomicBool,
    waker: mio::Waker,
}

#[derive(Debug)]
pub(crate) struct Timer {
    // Must be the first field, the callback has to be unregistered before the others are dropped
    _wait: Wait,
    handle: OwnedHandle,
    shared: Arc<Shared>,
}

impl Timer {
    pub(crate) fn new(registry: &mio::Registry, token: mio::Token) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            expired: AtomicBool::new(false),
            waker: mio::Waker::new(registry, token)?,
        });

        // Without flags the timer is reset when a wait on it completes, so the callback is called
        // once for each tick.
        //
        // SAFETY: the attributes and the name are optional and can be null.
        let handle = unsafe {
            CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                0,
                TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            )
        };

        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: the handle is valid, not owned by anything else and closed with `CloseHandle`.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };

        let wait = Wait::register(&handle, Arc::clone(&shared))?;

        Ok(Self {
            _wait: wait,
            handle,
            shared,
        })
    }

    pub(crate) fn set(&mut self, interval: Option<Duration>) -> io::Result<()> {
        let handle = self.handle.as_raw_handle();

        let res = match interval {
            Some(interval) => {
                let millis = i32::try_from(interval.as_millis())
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
                // In units of 100ns, a negative value is relative to the current time
                let due_time = -i64::from(millis) * 10_000;

                // SAFETY: the handle is valid and has the `TIMER_MODIFY_STATE` access. The due
                // time is only read during the call, and there is no completion routine.
                unsafe { SetWaitableTimer(handle, &due_time, millis, None, ptr::null(), 0) }
            }
            // SAFETY: the handle is valid and has the `TIMER_MODIFY_STATE` access.
            None => unsafe { CancelWaitableTimer(handle) },
        };

        if res == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }

    // Fallible and mutable to have the same interface of the other platforms
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn expired(&mut self) -> io::Result<bool> {
        Ok(self.shared.expired.swap(false, Ordering::AcqRel))
    }
}

/// Registered wait of the thread pool on the timer.
#[derive(Debug)]
struct Wait {
    handle: HANDLE,
    /// Keeps the context of the callback alive.
    shared: Arc<Shared>,
}

// SAFETY: the handle identifies a wait of the thread pool, it's not bound to a thread and it's only
// used once to unregister it.
unsafe impl Send for Wait {}
// SAFETY: there are no operations on a shared reference.
unsafe impl Sync for Wait {}

impl Wait {
    fn register(timer: &OwnedHandle, shared: Arc<Shared>) -> io::Result<Self> {
        let mut handle: HANDLE = ptr::null_mut();

        // The callback doesn't block, so it can be executed directly in the wait thread.
        //
        // SAFETY: the timer handle is valid and has the `SYNCHRONIZE` access. The context is valid
        // until the wait is unregistered, since it's kept alive by the returned value.
        let res = unsafe {
            RegisterWaitForSingleObject(
                &mut handle,
                timer.as_raw_handle(),
                Some(on_tick),
                Arc::as_ptr(&shared).cast(),
                INFINITE,
                WT_EXECUTEINWAITTHREAD,
            )
        };

        if res == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { handle, shared })
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        // `INVALID_HANDLE_VALUE` waits for the running callbacks to complete, it can't deadlock
        // because the callback never drops the timer.
        //
        // SAFETY: the handle was returned by `RegisterWaitForSingleObject` and it's used only once.
        let res = unsafe { UnregisterWaitEx(self.handle, INVALID_HANDLE_VALUE) };

        if res == 0 {
            error!(
                "couldn't unregister the timer callback: {}",
                io::Error::last_os_error()
            );

            // The callback could still be called, leak the context so it's always valid
            std::mem::forget(Arc::clone(&self.shared));
        }
    }
}

/// Called by the thread pool at each tick of the timer.
unsafe extern "system" fn on_tick(context: *mut c_void, _timed_out: u8) {
    // SAFETY: the context is the pointer to the `Shared` passed when registering the wait, which is
    // kept alive until the wait is unregistered.
    let shared = unsafe { &*context.cast::<Shared>() };

    shared.expired.store(true, Ordering::Release);

    if let Err(error) = shared.waker.wake() {
        error!("couldn't wake up the poll for the timer: {}", error);
    }
}
