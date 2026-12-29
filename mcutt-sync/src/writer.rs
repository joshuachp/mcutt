//! Writes to a non blocking socket, waiting when it's not writable.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use mcutt_session::write_chunk;

/// Waits for a socket to be writable.
#[derive(Debug)]
pub(crate) struct WriteWait {
    poll: mio::Poll,
    events: mio::Events,
    timeout: Duration,
}

impl WriteWait {
    /// Registers the socket, the timeout is for each time it's not writable.
    pub(crate) fn new<S>(socket: &mut S, timeout: Duration) -> io::Result<Self>
    where
        S: mio::event::Source + ?Sized,
    {
        let poll = mio::Poll::new()?;

        poll.registry()
            .register(socket, mio::Token(0), mio::Interest::WRITABLE)?;

        Ok(Self {
            poll,
            events: mio::Events::with_capacity(1),
            timeout,
        })
    }

    /// Waits for the next event, after a write returned [`WouldBlock`](io::ErrorKind::WouldBlock).
    ///
    /// The event could be an old one, so the write must be tried again.
    fn wait(&mut self) -> io::Result<()> {
        let start = Instant::now();

        loop {
            let left = self.timeout.saturating_sub(start.elapsed());

            match self.poll.poll(&mut self.events, Some(left)) {
                Ok(()) if !self.events.is_empty() => return Ok(()),
                Ok(()) if start.elapsed() >= self.timeout => {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// Writer that blocks until the non blocking socket is writable.
#[derive(Debug)]
pub(crate) struct BlockingWriter<'a, W> {
    inner: &'a W,
    wait: &'a mut WriteWait,
}

impl<'a, W> BlockingWriter<'a, W> {
    pub(crate) fn new(inner: &'a W, wait: &'a mut WriteWait) -> Self {
        Self { inner, wait }
    }

    /// Calls the closure until it doesn't block.
    fn retry<O>(&mut self, mut f: impl FnMut(&'a W) -> io::Result<O>) -> io::Result<O> {
        loop {
            match f(self.inner) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.wait.wait()?,
                res => return res,
            }
        }
    }
}

impl<W> Write for BlockingWriter<'_, W>
where
    for<'w> &'w W: Write,
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.retry(|mut inner| inner.write(write_chunk(buf)))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.retry(|mut inner| inner.flush())
    }
}
