//! Timer implemented with the `EVFILT_TIMER` of the BSD `kqueue`.
//!
//! The timer has its own kqueue, since the one of the [`mio::Poll`] is not accessible. The file
//! descriptor of a kqueue is readable when it has pending events, so it can be polled by mio.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::Duration;

use nix::errno::Errno;
use nix::libc::timespec;
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};

#[derive(Debug)]
pub(crate) struct Timer {
    kqueue: Kqueue,
}

impl Timer {
    /// Identifier of the only timer in the kqueue.
    const IDENT: usize = 0;
    /// Returns immediately from the `kevent` call.
    const NO_WAIT: timespec = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };

    pub(crate) fn new(registry: &mio::Registry, token: mio::Token) -> io::Result<Self> {
        let kqueue = Kqueue::new()?;

        registry.register(
            &mut mio::unix::SourceFd(&kqueue.as_fd().as_raw_fd()),
            token,
            mio::Interest::READABLE,
        )?;

        Ok(Self { kqueue })
    }

    pub(crate) fn set(&mut self, interval: Option<Duration>) -> io::Result<()> {
        match interval {
            Some(interval) => {
                // The default unit is milliseconds on all the platforms
                let millis = interval
                    .as_millis()
                    .try_into()
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;

                self.change(EvFlags::EV_ADD | EvFlags::EV_ENABLE, millis)?;
            }
            None => match self.change(EvFlags::EV_DELETE, 0) {
                // ENOENT if it's already disarmed
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(errno) => return Err(errno.into()),
            },
        }

        Ok(())
    }

    fn change(&self, flags: EvFlags, millis: isize) -> nix::Result<()> {
        let change = Self::event(flags, millis);

        self.kqueue
            .kevent(&[change], &mut [], Some(Self::NO_WAIT))
            .map(drop)
    }

    pub(crate) fn expired(&mut self) -> io::Result<bool> {
        let mut events = [Self::event(EvFlags::empty(), 0)];

        // The tick is cleared when the event is retrieved
        let count = self.kqueue.kevent(&[], &mut events, Some(Self::NO_WAIT))?;

        Ok(count > 0)
    }

    fn event(flags: EvFlags, millis: isize) -> KEvent {
        KEvent::new(
            Self::IDENT,
            EventFilter::EVFILT_TIMER,
            flags,
            FilterFlag::empty(),
            millis,
            0,
        )
    }
}
