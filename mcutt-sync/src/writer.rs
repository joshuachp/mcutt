//! Writes to a non blocking socket, waiting when it's not writable.

use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mcutt_session::write_chunk;

use crate::stream::Stream;

/// Writer that blocks until the non blocking socket is writable.
#[derive(Debug)]
pub(crate) struct SocketWriter {
    stream: Arc<Stream>,
    poll: mio::Poll,
    events: mio::Events,
    timeout: Duration,
}

impl SocketWriter {
    /// Registers the socket, the timeout is for each time it's not writable.
    pub(crate) fn new(mut stream: Stream, timeout: Duration) -> io::Result<Self> {
        let poll = mio::Poll::new()?;

        poll.registry()
            .register(&mut stream, mio::Token(0), mio::Interest::WRITABLE)?;

        Ok(Self {
            stream: Arc::new(stream),
            poll,
            events: mio::Events::with_capacity(1),
            timeout,
        })
    }

    /// Returns the socket, to close it during a write.
    pub(crate) fn stream(&self) -> &Arc<Stream> {
        &self.stream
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

    /// Calls the closure until it doesn't block.
    fn retry<O>(&mut self, mut f: impl FnMut(&Stream) -> io::Result<O>) -> io::Result<O> {
        loop {
            match f(&self.stream) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.wait()?,
                res => return res,
            }
        }
    }
}

impl Write for SocketWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.retry(|mut stream| stream.write(write_chunk(buf)))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.retry(|mut stream| stream.flush())
    }
}
