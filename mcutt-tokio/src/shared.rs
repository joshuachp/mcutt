//! State shared by the halves of a connection.
//!
//! The packets are encoded in a queue without awaiting, and then written to the socket. If a future
//! is dropped while it's writing, the bytes left stay in the queue and are written before the next
//! packet.

use std::net::Shutdown;
use std::num::NonZero;
use std::sync::{Mutex, MutexGuard};

use mcutt_core::bytes::{Encode, Error, ErrorKind};
use mcutt_packets::v3::ping::PingReq;
use mcutt_packets::v3::publish::Response;
use mcutt_session::{Inflight, Session, State, closed_error};
use socket2::SockRef;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{debug, info, trace, warn};

/// Capacity of the queue that is kept after all the bytes are written.
const KEEP_CAPACITY: usize = 64 * 1024;

/// Encoded packets to write to the socket.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    buf: Vec<u8>,
    /// Bytes of the buffer already written.
    written: usize,
    /// Bytes of the responses added since the queue was last empty.
    responses: usize,
    /// The last packet is in the queue.
    finished: bool,
}

impl Queue {
    /// Encodes a packet, the queue is not changed if it's not valid.
    ///
    /// The packet is ignored after the last one, since the connection is being closed.
    pub(crate) fn push<P, V>(&mut self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        if self.finished {
            return Ok(());
        }

        let len = self.buf.len();

        P::write_sync(&mut self.buf, value)
            .map(drop)
            .inspect_err(|_| self.buf.truncate(len))
    }

    /// Encodes the response to a received packet.
    fn respond(&mut self, response: Response) -> Result<(), Error> {
        let len = self.buf.len();

        self.push::<Response, _>(&response)?;
        self.responses += self.buf.len() - len;

        debug!(?response, "sending response");

        Ok(())
    }

    /// Ignores all the packets after this call.
    pub(crate) fn finish(&mut self) {
        self.finished = true;
    }

    /// Returns the number of bytes to write.
    pub(crate) fn unwritten(&self) -> usize {
        self.buf.len() - self.written
    }

    /// Returns the bytes of the responses that could still have to be written.
    ///
    /// The packets sent by the application are not included: they are already limited by waiting
    /// for each one to be written, and must not stop the reader.
    pub(crate) fn responses(&self) -> usize {
        self.responses
    }

    /// Marks the bytes as written, releasing the space.
    fn advance(&mut self, written: usize) {
        self.written += written;

        if self.unwritten() == 0 {
            self.buf.clear();
            self.buf.shrink_to(KEEP_CAPACITY);
            self.written = 0;
            self.responses = 0;
        } else if self.written > self.unwritten() {
            // Less bytes are moved than the ones written, so the cost is amortized
            self.buf.drain(..self.written);
            self.written = 0;
        }
    }
}

/// State to send the packets.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) queue: Queue,
    pub(crate) session: Session,
    /// A packet was sent since the last keep alive tick.
    sent: bool,
}

impl Output {
    /// Encodes a packet with a new packet identifier.
    pub(crate) fn push_inflight<F>(
        &mut self,
        inflight: Inflight,
        push: F,
    ) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(&mut Queue, NonZero<u16>) -> Result<(), Error>,
    {
        let queue = &mut self.queue;

        self.session.send(inflight, |pkid| push(queue, pkid))
    }

    /// Encodes the response to a received packet, if any.
    pub(crate) fn respond(&mut self, response: Option<Response>) -> Result<(), Error> {
        response.map_or(Ok(()), |response| self.queue.respond(response))
    }

    /// Encodes a PINGREQ if no other packet was sent since the last tick.
    pub(crate) fn ping(&mut self) -> Result<(), Error> {
        if std::mem::take(&mut self.sent) || self.queue.unwritten() > 0 {
            trace!("control packet already sent");

            return Ok(());
        }

        debug!("sending PINGREQ");

        self.queue.push::<PingReq, _>(&())
    }
}

/// State shared by the halves of a connection.
#[derive(Debug)]
pub(crate) struct Shared {
    stream: TcpStream,
    state: watch::Sender<State>,
    /// Held while sending, so a packet is encoded only after the previous one was written.
    ///
    /// The responses sent by the reader don't wait for it.
    sending: tokio::sync::Mutex<()>,
    output: Mutex<Output>,
}

impl Shared {
    pub(crate) fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            state: watch::Sender::new(State::Init),
            sending: tokio::sync::Mutex::new(()),
            output: Mutex::new(Output {
                queue: Queue::default(),
                session: Session::new(),
                sent: false,
            }),
        }
    }

    pub(crate) fn stream(&self) -> &TcpStream {
        &self.stream
    }

    pub(crate) fn state(&self) -> State {
        *self.state.borrow()
    }

    /// Waits until the connection is closed.
    pub(crate) async fn closed(&self) {
        // The sender is not dropped while borrowed, so it can't fail
        let _ = self
            .state
            .subscribe()
            .wait_for(|state| *state == State::Closed)
            .await;
    }

    pub(crate) fn set_connected(&self) {
        self.state.send_replace(State::Connected);
    }

    pub(crate) fn output(&self) -> Result<MutexGuard<'_, Output>, Error> {
        self.output
            .lock()
            .map_err(|_| Error::new(ErrorKind::Invalid, "connection state poisoned"))
    }

    /// Closes the Network Connection, waking up the tasks waiting on it.
    ///
    /// No other packet can be sent after this call.
    pub(crate) fn close(&self) {
        if self.state.send_replace(State::Closed) == State::Closed {
            return;
        }

        if let Err(error) = SockRef::from(&self.stream).shutdown(Shutdown::Both) {
            // The connection could already be closed by the peer
            debug!(%error, "couldn't shutdown the socket");
        }

        info!("connection closed");
    }

    /// Closes the Network Connection if the result is an error.
    pub(crate) fn close_on_err<T>(&self, res: Result<T, Error>) -> Result<T, Error> {
        res.inspect_err(|err| {
            warn!(%err, "closing the connection on error");

            self.close();
        })
    }

    /// Writes the queue without waiting, returning the bytes left.
    ///
    /// There is at most one write, so the output is not locked for long with a big packet. The bytes
    /// left could be written immediately if the socket is still writable.
    ///
    /// The connection is closed on error, since a packet could be partially written.
    fn write(&self, output: &mut Output) -> Result<usize, Error> {
        let queue = &mut output.queue;

        if queue.unwritten() == 0 {
            return Ok(0);
        }

        let res = match self.stream.try_write(&queue.buf[queue.written..]) {
            Ok(0) => Err(Error::new(
                ErrorKind::StdIo(std::io::ErrorKind::WriteZero),
                "while writing",
            )),
            Ok(written) => {
                queue.advance(written);
                output.sent = true;

                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(Error::from_io(&error, "while writing")),
        };

        self.close_on_err(res)?;

        Ok(output.queue.unwritten())
    }

    /// Writes the queue without waiting, the bytes left will be written later.
    pub(crate) fn try_write(&self) -> Result<(), Error> {
        self.push(|_| Ok(()))
    }

    /// Encodes some packets and writes them without waiting, the bytes left will be written later.
    pub(crate) fn push<T, F>(&self, push: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Output) -> Result<T, Error>,
    {
        let mut output = self.output()?;

        let out = push(&mut output)?;

        self.write(&mut output)?;

        Ok(out)
    }

    /// Waits until all the queue is written.
    pub(crate) async fn drain(&self) -> Result<(), Error> {
        loop {
            let left = self.write(&mut *self.output()?)?;

            if left == 0 {
                return Ok(());
            }

            let res = tokio::select! {
                biased;

                () = self.closed() => return Err(closed_error()),
                res = self.stream.writable() => res,
            };

            self.close_on_err(
                res.map_err(|error| Error::from_io(&error, "while waiting to write")),
            )?;
        }
    }

    /// Waits for the previous packets to be written.
    ///
    /// No other packet is sent by the application until the guard is dropped.
    pub(crate) async fn start_send(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        let guard = self.sending.lock().await;

        self.state().ensure_connected()?;
        // Left by a future that was dropped
        self.drain().await?;

        Ok(guard)
    }

    /// Encodes a packet, if the connection is still open.
    pub(crate) fn commit<T, F>(&self, push: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Output) -> Result<T, Error>,
    {
        self.push(|output| {
            self.state().ensure_connected()?;

            push(output)
        })
    }

    /// Encodes and sends a packet.
    pub(crate) async fn send<T, F>(&self, push: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Output) -> Result<T, Error>,
    {
        let _sending = self.start_send().await?;

        let out = self.commit(push)?;

        self.drain().await?;

        Ok(out)
    }
}

/// Closes the connection when dropped.
#[derive(Debug)]
pub(crate) struct CloseGuard<'a>(Option<&'a Shared>);

impl<'a> CloseGuard<'a> {
    pub(crate) fn new(shared: &'a Shared) -> Self {
        Self(Some(shared))
    }

    /// Keeps the connection open.
    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CloseGuard<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.0 {
            shared.close();
        }
    }
}
