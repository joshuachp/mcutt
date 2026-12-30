//! Socket using TLS, shared by the two halves of the connection.

use std::io::{self, ErrorKind, Read};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use mcutt_core::logging::warn;
use mcutt_session::client::Written;
use mcutt_session::tls::{Tls, TlsSession};
use rustls::ClientConnection;

use crate::stream::split_socket;

/// Non blocking TCP socket using TLS.
///
/// It's one of the two halves of the connection, they share the state of the TLS session.
#[derive(Debug)]
pub(crate) struct TlsStream {
    /// Different for each half, since on some platforms an event is received only by the one that
    /// returned [`WouldBlock`](ErrorKind::WouldBlock).
    socket: mio::net::TcpStream,
    /// Never locked while waiting for the socket, so a half can't block the other one.
    session: Arc<Mutex<TlsSession>>,
}

/// Sends and receives the TLS messages of the handshake on a blocking socket.
fn handshake(
    socket: &mut TcpStream,
    conn: &mut ClientConnection,
    deadline: Option<Instant>,
) -> io::Result<()> {
    // For each read or write, so the Server can't delay the deadline by sending a byte at a time
    let set_timeout = |socket: &TcpStream| {
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));

        if left.is_some_and(|left| left.is_zero()) {
            return Err(io::Error::from(ErrorKind::TimedOut));
        }

        socket.set_read_timeout(left)?;
        socket.set_write_timeout(left)
    };

    loop {
        // Also after the handshake is completed, for the last message
        while conn.wants_write() {
            set_timeout(socket)?;
            retry(|| conn.write_tls(socket))?;
        }

        if !conn.is_handshaking() {
            return Ok(());
        }

        set_timeout(socket)?;

        if retry(|| conn.read_tls(socket))? == Some(0) {
            return Err(ErrorKind::UnexpectedEof.into());
        }

        if let Err(error) = conn.process_new_packets() {
            warn!("TLS handshake failed: {}", error);

            // Sends the alert with the reason
            let _ = conn.write_tls(socket);

            return Err(io::Error::new(ErrorKind::InvalidData, error));
        }
    }
}

/// Returns [`None`] if the call was interrupted, and a single error for the timeouts.
fn retry<O>(f: impl FnOnce() -> io::Result<O>) -> io::Result<Option<O>> {
    match f() {
        Ok(out) => Ok(Some(out)),
        Err(error) => match error.kind() {
            ErrorKind::Interrupted => Ok(None),
            // The kind for the timeout of a blocking socket depends on the platform
            ErrorKind::WouldBlock => Err(ErrorKind::TimedOut.into()),
            _ => Err(error),
        },
    }
}

impl TlsStream {
    /// Completes the handshake on a blocking socket, returning the non blocking writer and reader.
    pub(crate) fn open(
        mut socket: TcpStream,
        deadline: Option<Instant>,
        tls: &Tls,
    ) -> io::Result<(Self, Self)> {
        let mut conn = ClientConnection::new(Arc::clone(tls.config()), tls.server_name().clone())
            .map_err(|error| {
            warn!("invalid TLS configuration: {}", error);

            io::Error::new(ErrorKind::InvalidInput, error)
        })?;

        handshake(&mut socket, &mut conn, deadline)?;

        let session = Arc::new(Mutex::new(TlsSession::new(conn)?));

        let (writer, reader) = split_socket(socket)?;

        let stream = |socket| Self {
            socket,
            session: Arc::clone(&session),
        };

        Ok((stream(writer), stream(reader)))
    }

    fn session(&self) -> MutexGuard<'_, TlsSession> {
        // If it panicked the TLS session is still consistent, or it returns an error
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the socket, to register it for the events.
    pub(crate) fn socket(&mut self) -> &mut mio::net::TcpStream {
        &mut self.socket
    }

    /// Writes without waiting, or only the bytes already encrypted if the buffer is empty.
    pub(crate) fn try_write(&self, buf: &[u8]) -> io::Result<Written> {
        self.session().try_write(&mut &self.socket, buf)
    }

    /// Returns whether there are encrypted bytes still to be written.
    pub(crate) fn has_pending(&self) -> bool {
        self.session().wants_write()
    }

    /// Shuts down both the read and write halves of the connection.
    pub(crate) fn shutdown(&self) -> io::Result<()> {
        self.session().close(&mut &self.socket);

        self.socket.shutdown(Shutdown::Both)
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.session().read(&mut &self.socket, buf)
    }
}
