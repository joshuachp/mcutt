//! Socket of a connection, that could use TLS.

use std::io;
use std::net::{Shutdown, SocketAddr};
#[cfg(feature = "rustls")]
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[cfg(feature = "rustls")]
use mcutt_core::logging::warn;
use mcutt_session::Transport;
use mcutt_session::client::Written;
#[cfg(feature = "rustls")]
use mcutt_session::tls::{Tls, TlsSession};
use socket2::SockRef;
use tokio::net::TcpStream;

/// Socket shared by the halves of the connection.
///
/// The TLS session is used directly, instead of the stream of `tokio-rustls`, because the halves
/// wait for the socket at the same time and nothing can be lost if one of the futures is dropped.
#[derive(Debug)]
pub(crate) enum Stream {
    Tcp(TcpStream),
    #[cfg(feature = "rustls")]
    Tls(Box<TlsStream>),
}

impl Stream {
    /// Opens the socket, with the TLS handshake.
    pub(crate) async fn connect(
        addr: SocketAddr,
        #[cfg_attr(not(feature = "rustls"), expect(unused_variables))] transport: &Transport,
    ) -> io::Result<Self> {
        let socket = TcpStream::connect(addr).await?;
        socket.set_nodelay(true)?;

        #[cfg(feature = "rustls")]
        if let Some(tls) = transport.tls() {
            return TlsStream::handshake(socket, tls)
                .await
                .map(|stream| Self::Tls(Box::new(stream)));
        }

        Ok(Self::Tcp(socket))
    }

    fn socket(&self) -> &TcpStream {
        match self {
            Self::Tcp(socket) => socket,
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => &stream.socket,
        }
    }

    /// Waits until there could be something to read.
    pub(crate) async fn readable(&self) -> io::Result<()> {
        // Already received, so the socket could never be readable again
        #[cfg(feature = "rustls")]
        if let Self::Tls(stream) = self
            && stream.session().has_plaintext()
        {
            return Ok(());
        }

        self.socket().readable().await
    }

    /// Waits until the socket could be writable.
    pub(crate) async fn writable(&self) -> io::Result<()> {
        self.socket().writable().await
    }

    /// Reads without waiting.
    pub(crate) fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(socket) => socket.try_read(buf),
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => stream.session().read(&mut SocketIo(&stream.socket), buf),
        }
    }

    /// Writes without waiting.
    ///
    /// With TLS the bytes accepted could still have to be written, see [`Stream::has_pending`]. The
    /// buffer can be empty to write only them.
    pub(crate) fn try_write(&self, buf: &[u8]) -> io::Result<Written> {
        match self {
            Self::Tcp(socket) => Written::from_io(socket.try_write(buf), buf),
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => stream
                .session()
                .try_write(&mut SocketIo(&stream.socket), buf),
        }
    }

    /// Returns whether there are bytes accepted by [`Stream::try_write`] still to be written.
    pub(crate) fn has_pending(&self) -> bool {
        match self {
            Self::Tcp(_) => false,
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => stream.session().wants_write(),
        }
    }

    /// Shuts down the socket, waking up the tasks waiting on it.
    pub(crate) fn shutdown(&self) -> io::Result<()> {
        #[cfg(feature = "rustls")]
        if let Self::Tls(stream) = self {
            stream.session().close(&mut SocketIo(&stream.socket));
        }

        SockRef::from(self.socket()).shutdown(Shutdown::Both)
    }
}

/// Socket using TLS, after the handshake.
#[cfg(feature = "rustls")]
#[derive(Debug)]
pub(crate) struct TlsStream {
    socket: TcpStream,
    /// Never locked while waiting for the socket.
    session: Mutex<TlsSession>,
}

#[cfg(feature = "rustls")]
impl TlsStream {
    async fn handshake(socket: TcpStream, tls: &Tls) -> io::Result<Self> {
        let (socket, conn) = tokio_rustls::TlsConnector::from(Arc::clone(tls.config()))
            .connect(tls.server_name().clone(), socket)
            .await
            .inspect_err(|error| warn!("TLS handshake failed: {}", error))?
            .into_inner();

        Ok(Self {
            socket,
            session: Mutex::new(TlsSession::new(conn)?),
        })
    }

    fn session(&self) -> MutexGuard<'_, TlsSession> {
        // If it panicked the TLS session is still consistent, or it returns an error
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads and writes the socket without waiting.
#[cfg(feature = "rustls")]
struct SocketIo<'a>(&'a TcpStream);

#[cfg(feature = "rustls")]
impl io::Read for SocketIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buf)
    }
}

#[cfg(feature = "rustls")]
impl io::Write for SocketIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.try_write(buf)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.0.try_write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
