//! Timer implemented with the Linux `timerfd`.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

#[derive(Debug)]
pub(crate) struct Timer {
    fd: TimerFd,
}

impl Timer {
    pub(crate) fn new(registry: &mio::Registry, token: mio::Token) -> io::Result<Self> {
        let fd = TimerFd::new(
            ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
        )?;

        registry.register(
            &mut mio::unix::SourceFd(&fd.as_fd().as_raw_fd()),
            token,
            mio::Interest::READABLE,
        )?;

        Ok(Self { fd })
    }

    pub(crate) fn set(&mut self, interval: Option<Duration>) -> io::Result<()> {
        match interval {
            Some(interval) => self.fd.set(
                Expiration::Interval(TimeSpec::from(interval)),
                TimerSetTimeFlags::empty(),
            )?,
            None => self.fd.unset()?,
        }

        Ok(())
    }

    pub(crate) fn expired(&mut self) -> io::Result<bool> {
        match self.fd.wait() {
            Ok(()) => Ok(true),
            Err(Errno::EAGAIN) => Ok(false),
            Err(errno) => Err(errno.into()),
        }
    }
}
