//! State of a TLS session, over a non blocking socket owned by the client.

use alloc::sync::Arc;
use std::io::{self, ErrorKind, Read, Write};

use mcutt_core::logging::{debug, warn};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection};

use crate::client::Written;

/// Settings of the TLS connections.
///
/// The [`ClientConfig`] is created by the application, with the crypto provider, how to verify the
/// certificate of the Server and an optional certificate for the Client.
#[derive(Debug, Clone)]
pub struct Tls {
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
}

impl Tls {
    /// Creates the settings to connect to a Server.
    ///
    /// The name is the one the certificate of the Server must be valid for, usually the host of the
    /// address.
    #[must_use]
    pub fn new(config: Arc<ClientConfig>, server_name: ServerName<'static>) -> Self {
        Self {
            config,
            server_name,
        }
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &Arc<ClientConfig> {
        &self.config
    }

    /// Returns the name to verify.
    #[must_use]
    pub fn server_name(&self) -> &ServerName<'static> {
        &self.server_name
    }
}

/// Encrypts and decrypts the bytes of a non blocking socket.
///
/// The methods never wait: they return [`WouldBlock`](ErrorKind::WouldBlock) if the socket does.
#[derive(Debug)]
pub struct TlsSession {
    conn: ClientConnection,
    /// Decrypted bytes that were not read.
    plaintext: usize,
}

impl TlsSession {
    /// Creates the state from a connection that completed the handshake.
    ///
    /// # Errors
    ///
    /// If the bytes already received are not valid.
    pub fn new(mut conn: ClientConnection) -> io::Result<Self> {
        // The Server could send some data together with the end of the handshake
        let plaintext = conn
            .process_new_packets()
            .map_err(tls_error)?
            .plaintext_bytes_to_read();

        Ok(Self { conn, plaintext })
    }

    /// Reads the decrypted bytes.
    ///
    /// It returns [`WouldBlock`](ErrorKind::WouldBlock) only after the socket did, so the client can
    /// wait for it to be readable.
    ///
    /// # Errors
    ///
    /// With [`InvalidData`](ErrorKind::InvalidData) if the bytes received are not valid.
    pub fn read<S>(&mut self, io: &mut S, buf: &mut [u8]) -> io::Result<usize>
    where
        S: Read + Write,
    {
        // Left by a previous read, there could be no other write. An error is returned by the next
        // read or write.
        let _ = self.flush(io);

        loop {
            match self.conn.reader().read(buf) {
                Ok(read) => {
                    self.plaintext -= read;

                    return Ok(read);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }

            self.conn.read_tls(io)?;

            match self.conn.process_new_packets() {
                Ok(state) => self.plaintext = state.plaintext_bytes_to_read(),
                Err(error) => {
                    // Sends the alert with the reason
                    let _ = self.flush(io);

                    return Err(tls_error(error));
                }
            }

            // Response to a message of the TLS protocol
            let _ = self.flush(io);
        }
    }

    /// Encrypts the bytes and writes them.
    ///
    /// The bytes returned are accepted, but they could still have to be written by
    /// [`TlsSession::flush`]. No other one is accepted until then.
    ///
    /// # Errors
    ///
    /// If the socket returns one, also for the bytes accepted before.
    pub fn write<S>(&mut self, io: &mut S, buf: &[u8]) -> io::Result<usize>
    where
        S: Write,
    {
        self.write_with(io, buf, &mut false)
    }

    /// Writes like [`TlsSession::write`], or like [`TlsSession::flush`] if the buffer is empty.
    ///
    /// # Errors
    ///
    /// If the socket returns one, except for [`WouldBlock`](ErrorKind::WouldBlock).
    pub fn try_write<S>(&mut self, io: &mut S, buf: &[u8]) -> io::Result<Written>
    where
        S: Write,
    {
        let mut progress = false;

        let res = if buf.is_empty() {
            self.flush_with(io, &mut progress).map(|()| 0)
        } else {
            self.write_with(io, buf, &mut progress)
        };
        let written = Written::from_io(res, buf)?;

        Ok(Written {
            progress,
            blocked: written.blocked || self.wants_write(),
            ..written
        })
    }

    fn write_with<S>(&mut self, io: &mut S, buf: &[u8], progress: &mut bool) -> io::Result<usize>
    where
        S: Write,
    {
        self.flush_with(io, progress)?;

        let written = self.conn.writer().write(buf)?;

        match self.flush_with(io, progress) {
            // They are accepted, so they must not be written again
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(written),
            res => res.map(|()| written),
        }
    }

    /// Writes all the encrypted bytes.
    ///
    /// # Errors
    ///
    /// If the socket returns one.
    pub fn flush<S>(&mut self, io: &mut S) -> io::Result<()>
    where
        S: Write,
    {
        self.flush_with(io, &mut false)
    }

    /// Sets `progress` if some bytes were written, also if it returns an error.
    fn flush_with<S>(&mut self, io: &mut S, progress: &mut bool) -> io::Result<()>
    where
        S: Write,
    {
        while self.conn.wants_write() {
            match self.conn.write_tls(io) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(_) => *progress = true,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    /// Returns whether there are encrypted bytes to write, see [`TlsSession::flush`].
    #[must_use]
    pub fn wants_write(&self) -> bool {
        self.conn.wants_write()
    }

    /// Returns whether there are bytes to read without waiting for the socket.
    #[must_use]
    pub fn has_plaintext(&self) -> bool {
        self.plaintext > 0
    }

    /// Tells the Server that the connection is being closed, if the socket is writable.
    pub fn close<S>(&mut self, io: &mut S)
    where
        S: Write,
    {
        self.conn.send_close_notify();

        if let Err(error) = self.flush(io) {
            debug!("couldn't send the TLS close: {}", error);
        }
    }
}

/// Logs the reason of the error, since only the kind is returned to the application.
fn tls_error(error: rustls::Error) -> io::Error {
    warn!("invalid TLS session: {}", error);

    io::Error::new(ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use alloc::collections::VecDeque;
    use std::vec::Vec;

    use mcutt_test::tls::ServerTls;
    use pretty_assertions::assert_eq;
    use rustls::ServerConnection;

    use super::*;

    /// Socket of the client, with a limited buffer to write.
    #[derive(Debug, Default)]
    struct Socket {
        incoming: VecDeque<u8>,
        outgoing: Vec<u8>,
        /// Bytes that can be written before it blocks.
        space: usize,
        eof: bool,
    }

    impl Read for Socket {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.incoming.is_empty() && !self.eof {
                return Err(ErrorKind::WouldBlock.into());
            }

            self.incoming.read(buf)
        }
    }

    impl Write for Socket {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.space == 0 {
                return Err(ErrorKind::WouldBlock.into());
            }

            let len = buf.len().min(self.space);
            self.space -= len;
            self.outgoing.extend(&buf[..len]);

            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Moves the bytes written by the client to the server.
    fn receive(server: &mut ServerConnection, socket: &mut Socket) -> Vec<u8> {
        let outgoing = std::mem::take(&mut socket.outgoing);
        let mut outgoing = outgoing.as_slice();
        let mut out = Vec::new();

        while !outgoing.is_empty() {
            server.read_tls(&mut outgoing).unwrap();
            server.process_new_packets().unwrap();

            let mut buf = [0; 1024];
            while let Ok(read @ 1..) = server.reader().read(&mut buf) {
                out.extend(&buf[..read]);
            }
        }

        out
    }

    fn send(server: &mut ServerConnection, socket: &mut Socket) {
        while server.wants_write() {
            server.write_tls(&mut socket.incoming).unwrap();
        }
    }

    fn connected() -> (TlsSession, ServerConnection, Socket) {
        let tls = ServerTls::new();
        let mut server = tls.connection();
        let mut client =
            ClientConnection::new(tls.client_config(), "localhost".try_into().unwrap()).unwrap();
        let mut socket = Socket {
            space: usize::MAX,
            ..Socket::default()
        };

        while client.is_handshaking() || server.is_handshaking() {
            while client.wants_write() {
                client.write_tls(&mut socket).unwrap();
            }
            receive(&mut server, &mut socket);
            send(&mut server, &mut socket);
            while !socket.incoming.is_empty() {
                client.read_tls(&mut socket).unwrap();
                client.process_new_packets().unwrap();
            }
        }

        (TlsSession::new(client).unwrap(), server, socket)
    }

    fn kind<O: core::fmt::Debug>(res: io::Result<O>) -> ErrorKind {
        res.unwrap_err().kind()
    }

    #[test]
    fn write_doesnt_accept_more_while_blocked() {
        let (mut client, mut server, mut socket) = connected();
        socket.space = 10;

        // The first is accepted, but not completely written
        assert_eq!(client.write(&mut socket, b"first").unwrap(), 5);
        assert!(client.wants_write());
        assert_eq!(
            kind(client.write(&mut socket, b"second")),
            ErrorKind::WouldBlock
        );
        assert_eq!(kind(client.flush(&mut socket)), ErrorKind::WouldBlock);

        socket.space = usize::MAX;
        assert_eq!(client.write(&mut socket, b"third").unwrap(), 5);
        assert!(!client.wants_write());
        assert_eq!(receive(&mut server, &mut socket), b"firstthird");
    }

    #[test]
    fn read_returns_the_decrypted_bytes_first() {
        let (mut client, mut server, mut socket) = connected();
        let mut buf = [0; 4];

        assert_eq!(
            kind(client.read(&mut socket, &mut buf)),
            ErrorKind::WouldBlock
        );
        assert!(!client.has_plaintext());

        server.writer().write_all(b"first").unwrap();
        server.writer().write_all(b"second").unwrap();
        send(&mut server, &mut socket);

        let mut read: Vec<u8> = Vec::new();
        while read.len() < 11 {
            let len = client.read(&mut socket, &mut buf).unwrap();
            read.extend(&buf[..len]);

            assert_eq!(client.has_plaintext(), read.len() < 11);
        }
        assert_eq!(read, b"firstsecond");
        assert_eq!(
            kind(client.read(&mut socket, &mut buf)),
            ErrorKind::WouldBlock
        );
    }

    #[test]
    fn read_waits_for_the_whole_record() {
        let (mut client, mut server, mut socket) = connected();
        let mut buf = [0; 16];

        server.writer().write_all(b"payload").unwrap();
        send(&mut server, &mut socket);
        let mut rest = socket.incoming.split_off(10);

        assert_eq!(
            kind(client.read(&mut socket, &mut buf)),
            ErrorKind::WouldBlock
        );
        socket.incoming.append(&mut rest);
        assert_eq!(client.read(&mut socket, &mut buf).unwrap(), 7);
        assert_eq!(&buf[..7], b"payload");
    }

    /// The bytes left by a write that was blocked don't need another write.
    #[test]
    fn read_writes_the_bytes_left() {
        let (mut client, mut server, mut socket) = connected();
        socket.space = 0;
        assert_eq!(client.write(&mut socket, b"payload").unwrap(), 7);

        socket.space = usize::MAX;
        assert_eq!(
            kind(client.read(&mut socket, &mut [0; 4])),
            ErrorKind::WouldBlock
        );
        assert!(!client.wants_write());
        assert_eq!(receive(&mut server, &mut socket), b"payload");
    }

    #[test]
    fn eof_is_returned_after_the_data() {
        for clean in [true, false] {
            let (mut client, mut server, mut socket) = connected();
            let mut buf = [0; 16];

            server.writer().write_all(b"last").unwrap();
            if clean {
                server.send_close_notify();
            }
            send(&mut server, &mut socket);
            socket.eof = true;

            assert_eq!(client.read(&mut socket, &mut buf).unwrap(), 4);

            let res = client.read(&mut socket, &mut buf);
            if clean {
                assert_eq!(res.unwrap(), 0);
            } else {
                assert_eq!(kind(res), ErrorKind::UnexpectedEof);
            }
        }
    }

    #[test]
    fn invalid_record_sends_an_alert() {
        let (mut client, mut server, mut socket) = connected();

        server.writer().write_all(b"payload").unwrap();
        send(&mut server, &mut socket);
        *socket.incoming.back_mut().unwrap() ^= 1;

        assert_eq!(
            kind(client.read(&mut socket, &mut [0; 16])),
            ErrorKind::InvalidData
        );
        assert!(!socket.outgoing.is_empty());
    }

    #[test]
    fn close_is_received_by_the_server() {
        let (mut client, mut server, mut socket) = connected();

        client.close(&mut socket);
        receive(&mut server, &mut socket);

        assert_eq!(server.reader().read(&mut [0; 4]).unwrap(), 0);
    }
}
