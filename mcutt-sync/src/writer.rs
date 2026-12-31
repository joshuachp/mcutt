//! Waits for a non blocking socket to be writable.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::stream::Stream;

/// Socket of the thread that is writing.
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

    /// Returns the socket, also to close it during a write.
    pub(crate) fn stream(&self) -> &Arc<Stream> {
        &self.stream
    }

    /// Waits for the next event after the socket is full, returning `false` after the deadline.
    ///
    /// The event could be an old one, so the write must be tried again.
    pub(crate) fn wait(&mut self, deadline: Option<Instant>) -> io::Result<bool> {
        let start = Instant::now();

        loop {
            let now = Instant::now();
            let left = self.timeout.saturating_sub(now - start);
            let until = deadline.map(|deadline| deadline.saturating_duration_since(now));

            if until.is_some_and(|until| until.is_zero()) {
                return Ok(false);
            }
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }

            let wait = until.map_or(left, |until| until.min(left));
            match self.poll.poll(&mut self.events, Some(wait)) {
                Ok(()) if !self.events.is_empty() => return Ok(true),
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}
