//! Socket of a connection, that could use TLS.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Instant;

use mcutt_session::Transport;

#[cfg(feature = "rustls")]
use crate::tls::TlsStream;

/// Non blocking socket, it's one of the two halves of the connection.
#[derive(Debug)]
pub(crate) enum Stream {
    Tcp(mio::net::TcpStream),
    #[cfg(feature = "rustls")]
    Tls(TlsStream),
}

impl Stream {
    /// Starts to use a blocking socket, returning the non blocking writer and reader.
    ///
    /// It's an error if the TLS handshake is not completed before the deadline, there is none if
    /// it's too far to be represented.
    pub(crate) fn open(
        socket: TcpStream,
        #[cfg_attr(not(feature = "rustls"), expect(unused_variables))] deadline: Option<Instant>,
        #[cfg_attr(not(feature = "rustls"), expect(unused_variables))] transport: &Transport,
    ) -> io::Result<(Self, Self)> {
        #[cfg(feature = "rustls")]
        if let Some(tls) = transport.tls() {
            return TlsStream::open(socket, deadline, tls)
                .map(|(writer, reader)| (Self::Tls(writer), Self::Tls(reader)));
        }

        split_socket(socket).map(|(writer, reader)| (Self::Tcp(writer), Self::Tcp(reader)))
    }

    /// Shuts down both the read and write halves of the connection.
    pub(crate) fn shutdown(&self) -> io::Result<()> {
        match self {
            Self::Tcp(socket) => socket.shutdown(Shutdown::Both),
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => stream.shutdown(),
        }
    }

    fn source(&mut self) -> &mut mio::net::TcpStream {
        match self {
            Self::Tcp(socket) => socket,
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => stream.socket(),
        }
    }
}

/// Makes the socket non blocking, returning the writer and the reader.
pub(crate) fn split_socket(
    socket: TcpStream,
) -> io::Result<(mio::net::TcpStream, mio::net::TcpStream)> {
    socket.set_nonblocking(true)?;

    let reader = socket.try_clone().map(mio::net::TcpStream::from_std)?;

    Ok((mio::net::TcpStream::from_std(socket), reader))
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(socket) => socket.read(buf),
            #[cfg(feature = "rustls")]
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(socket) => (&*socket).write(buf),
            #[cfg(feature = "rustls")]
            Stream::Tls(stream) => (&*stream).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(socket) => (&*socket).flush(),
            #[cfg(feature = "rustls")]
            Stream::Tls(stream) => (&*stream).flush(),
        }
    }
}

impl mio::event::Source for Stream {
    fn register(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interests: mio::Interest,
    ) -> io::Result<()> {
        self.source().register(registry, token, interests)
    }

    fn reregister(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interests: mio::Interest,
    ) -> io::Result<()> {
        self.source().reregister(registry, token, interests)
    }

    fn deregister(&mut self, registry: &mio::Registry) -> io::Result<()> {
        self.source().deregister(registry)
    }
}
