//! Socket of a connection, that could use TLS.

use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr};
#[cfg(feature = "rustls")]
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[cfg(feature = "rustls")]
use mcutt_session::tls::{Tls, TlsSession};
use socket2::SockRef;
use tokio::net::TcpStream;

/// Settings to open the socket, they are used again to reconnect.
#[derive(Debug, Clone)]
pub(crate) enum Transport {
    Tcp,
    #[cfg(feature = "rustls")]
    Tls(Tls),
}

/// Result of a write that didn't fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Written {
    /// Bytes of the buffer that must not be written again.
    pub(crate) accepted: usize,
    /// Some bytes were written to the socket, they could be of a previous write.
    pub(crate) progress: bool,
    /// The socket is full.
    pub(crate) blocked: bool,
}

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
    pub(crate) async fn connect(addr: SocketAddr, transport: &Transport) -> io::Result<Self> {
        let socket = TcpStream::connect(addr).await?;
        socket.set_nodelay(true)?;

        match transport {
            Transport::Tcp => Ok(Self::Tcp(socket)),
            #[cfg(feature = "rustls")]
            Transport::Tls(tls) => TlsStream::handshake(socket, tls)
                .await
                .map(|stream| Self::Tls(Box::new(stream))),
        }
    }

    /// Returns the settings to open the same socket.
    pub(crate) fn transport(&self) -> Transport {
        match self {
            Self::Tcp(_) => Transport::Tcp,
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => Transport::Tls(stream.tls.clone()),
        }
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
            Self::Tls(stream) => stream
                .session()
                .read(&mut SocketIo::new(&stream.socket), buf),
        }
    }

    /// Writes without waiting.
    ///
    /// With TLS the bytes accepted could still have to be written, see [`Stream::has_pending`]. The
    /// buffer can be empty to write only them.
    pub(crate) fn try_write(&self, buf: &[u8]) -> io::Result<Written> {
        let (res, progress, pending) = match self {
            Self::Tcp(socket) => {
                let res = socket.try_write(buf);
                let progress = res.is_ok();

                (res, progress, false)
            }
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => {
                let mut session = stream.session();
                let mut io = SocketIo::new(&stream.socket);

                let res = if buf.is_empty() {
                    session.flush(&mut io).map(|()| 0)
                } else {
                    session.write(&mut io, buf)
                };

                (res, io.written, session.wants_write())
            }
        };

        match res {
            Ok(0) if !buf.is_empty() => Err(ErrorKind::WriteZero.into()),
            Ok(accepted) => Ok(Written {
                accepted,
                progress,
                blocked: pending,
            }),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(Written {
                accepted: 0,
                progress,
                blocked: true,
            }),
            Err(error) => Err(error),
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
            stream.session().close(&mut SocketIo::new(&stream.socket));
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
    tls: Tls,
}

#[cfg(feature = "rustls")]
impl TlsStream {
    async fn handshake(socket: TcpStream, tls: &Tls) -> io::Result<Self> {
        let (socket, conn) = tokio_rustls::TlsConnector::from(Arc::clone(tls.config()))
            .connect(tls.server_name().clone(), socket)
            .await
            .inspect_err(|error| tracing::warn!(%error, "TLS handshake failed"))?
            .into_inner();

        Ok(Self {
            socket,
            session: Mutex::new(TlsSession::new(conn)?),
            tls: tls.clone(),
        })
    }

    fn session(&self) -> MutexGuard<'_, TlsSession> {
        // If it panicked the TLS session is still consistent, or it returns an error
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads and writes the socket without waiting.
#[cfg(feature = "rustls")]
struct SocketIo<'a> {
    socket: &'a TcpStream,
    /// Whether some bytes were written.
    written: bool,
}

#[cfg(feature = "rustls")]
impl<'a> SocketIo<'a> {
    fn new(socket: &'a TcpStream) -> Self {
        Self {
            socket,
            written: false,
        }
    }
}

#[cfg(feature = "rustls")]
impl io::Read for SocketIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.try_read(buf)
    }
}

#[cfg(feature = "rustls")]
impl io::Write for SocketIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.socket.try_write(buf)?;
        self.written |= written > 0;

        Ok(written)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let written = self.socket.try_write_vectored(bufs)?;
        self.written |= written > 0;

        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
