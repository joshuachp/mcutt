//! Socket of a client, that could use TLS.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rustls::ServerConnection;

use crate::tls::ServerTls;

/// Bytes read from the socket each time with TLS.
const READ: usize = 16 * 1024;

/// Server side of a TLS connection, without the socket.
///
/// It's not locked while waiting to read or write, so a blocked write can't stop the reads.
struct TlsState {
    conn: Mutex<ServerConnection>,
    /// Bytes read from the socket and not decrypted yet.
    encrypted: Mutex<VecDeque<u8>>,
}

impl TlsState {
    fn new(conn: ServerConnection) -> Self {
        Self {
            conn: Mutex::new(conn),
            encrypted: Mutex::default(),
        }
    }

    /// Continues the handshake with the bytes received, returning whether it's completed.
    #[cfg(feature = "tokio")]
    fn accept(&self) -> io::Result<bool> {
        let mut encrypted = lock(&self.encrypted);
        let mut conn = lock(&self.conn);

        while conn.is_handshaking() && !encrypted.is_empty() {
            process(&mut conn, &mut *encrypted)?;
        }

        Ok(!conn.is_handshaking())
    }

    /// Reads the decrypted bytes, or returns [`None`] if other ones must be [received](Self::receive).
    ///
    /// It returns 0 when the connection is closed.
    fn read(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let mut encrypted = lock(&self.encrypted);
        let mut conn = lock(&self.conn);

        loop {
            match conn.reader().read(buf) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                // Without the TLS close
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(Some(0)),
                res => return res.map(Some),
            }

            if encrypted.is_empty() {
                return Ok(None);
            }

            // Only a part, it's an error if there are too many bytes already decrypted
            process(&mut conn, &mut *encrypted)?;
        }
    }

    /// Adds the bytes read from the socket, there are none when it's closed.
    fn receive(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            // It's returned by the next read
            return process(&mut lock(&self.conn), &mut io::empty());
        }

        lock(&self.encrypted).extend(bytes);

        Ok(())
    }

    /// Calls the closure, returning the encrypted bytes to write to the socket.
    ///
    /// They must be written in the same order.
    fn encrypt<O>(
        &self,
        f: impl FnOnce(&mut ServerConnection) -> io::Result<O>,
    ) -> io::Result<(O, Vec<u8>)> {
        let mut encrypted = Vec::new();
        let mut conn = lock(&self.conn);
        let out = f(&mut conn)?;

        while conn.wants_write() {
            conn.write_tls(&mut encrypted)?;
        }

        Ok((out, encrypted))
    }
}

fn process(conn: &mut ServerConnection, encrypted: &mut impl Read) -> io::Result<()> {
    conn.read_tls(encrypted)?;
    conn.process_new_packets()
        .map_err(|error| io::Error::new(ErrorKind::ConnectionAborted, error))?;

    Ok(())
}

fn refresh_keys(conn: &mut ServerConnection) -> io::Result<()> {
    conn.refresh_traffic_keys().expect("TLS 1.3 connection");

    Ok(())
}

/// Blocking socket, it can be cloned to use it from many threads.
#[derive(Clone)]
pub(crate) struct PeerStream {
    socket: Arc<TcpStream>,
    tls: Option<Arc<TlsState>>,
    /// Locked while writing with TLS, so the records are sent in the order they are encrypted.
    write: Arc<Mutex<()>>,
}

impl PeerStream {
    /// Accepts the client, with the TLS handshake.
    ///
    /// If the client refuses the handshake the stream is closed.
    pub(crate) fn new(socket: TcpStream, tls: Option<&ServerTls>) -> Self {
        let tls = tls.map(|tls| {
            let mut conn = tls.connection();

            // The error is returned by the next read
            let _ = conn.complete_io(&mut &socket);

            Arc::new(TlsState::new(conn))
        });

        Self {
            socket: Arc::new(socket),
            tls,
            write: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self.socket.set_read_timeout(timeout) {
            // macOS refuses to set the options of a socket closed in both directions. The next read
            // doesn't wait: it returns the bytes left, the end of the stream or the error.
            Err(error)
                if cfg!(target_vendor = "apple") && error.kind() == ErrorKind::InvalidInput =>
            {
                Ok(())
            }
            res => res,
        }
    }

    /// Reads some bytes, it returns 0 when the connection is closed.
    pub(crate) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(tls) = &self.tls else {
            return (&*self.socket).read(buf);
        };

        loop {
            if let Some(read) = tls.read(buf)? {
                return Ok(read);
            }

            let mut bytes = [0; READ];
            let read = (&*self.socket).read(&mut bytes)?;
            tls.receive(&bytes[..read])?;
        }
    }

    pub(crate) fn read_exact(&self, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read(buf)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                read => buf = &mut buf[read..],
            }
        }

        Ok(())
    }

    pub(crate) fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        let Some(tls) = &self.tls else {
            return (&*self.socket).write_all(buf);
        };

        while !buf.is_empty() {
            let written = self.write_tls(tls, |conn| conn.writer().write(buf))?;
            buf = &buf[written..];
        }

        Ok(())
    }

    /// Changes the keys used to send, and asks the client to do the same.
    pub(crate) fn refresh_keys(&self) {
        let tls = self.tls.as_ref().expect("TLS connection");

        self.write_tls(tls, refresh_keys).expect("write to client");
    }

    /// Writes the bytes encrypted by the closure.
    fn write_tls<O>(
        &self,
        tls: &TlsState,
        f: impl FnOnce(&mut ServerConnection) -> io::Result<O>,
    ) -> io::Result<O> {
        let _write = lock(&self.write);
        let (out, encrypted) = tls.encrypt(f)?;

        (&*self.socket).write_all(&encrypted)?;

        Ok(out)
    }

    /// Closes the socket, without the TLS close.
    pub(crate) fn shutdown(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// Socket of tokio, it can be cloned to use it from many tasks.
#[cfg(feature = "tokio")]
#[derive(Clone)]
pub(crate) struct AsyncStream {
    socket: Arc<tokio::net::TcpStream>,
    tls: Option<Arc<TlsState>>,
    /// Like the one of [`PeerStream`].
    write: Arc<tokio::sync::Mutex<()>>,
}

#[cfg(feature = "tokio")]
impl AsyncStream {
    /// Accepts the client, like [`PeerStream::new`].
    pub(crate) async fn new(socket: tokio::net::TcpStream, tls: Option<&ServerTls>) -> Self {
        let stream = Self {
            socket: Arc::new(socket),
            tls: tls.map(|tls| Arc::new(TlsState::new(tls.connection()))),
            write: Arc::default(),
        };

        if let Some(tls) = &stream.tls {
            // The error is returned by the next read
            let _ = stream.handshake(tls).await;
        }

        stream
    }

    async fn handshake(&self, tls: &TlsState) -> io::Result<()> {
        loop {
            let res = tls.accept();
            // Also the alert, if it failed
            self.write_tls(tls, |_| Ok(())).await?;

            if res? {
                return Ok(());
            }

            let mut bytes = [0; READ];
            let read = self.read_socket(&mut bytes).await?;
            if read == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            tls.receive(&bytes[..read])?;
        }
    }

    async fn read_socket(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.socket.readable().await?;

            match self.socket.try_read(buf) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                res => return res,
            }
        }
    }

    async fn write_socket(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            self.socket.writable().await?;

            match self.socket.try_write(buf) {
                Ok(written) => buf = &buf[written..],
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    /// Reads some bytes, it returns 0 when the connection is closed.
    ///
    /// No byte is lost if the future is dropped.
    pub(crate) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(tls) = &self.tls else {
            return self.read_socket(buf).await;
        };

        loop {
            if let Some(read) = tls.read(buf)? {
                return Ok(read);
            }

            let mut bytes = [0; READ];
            let read = self.read_socket(&mut bytes).await?;
            tls.receive(&bytes[..read])?;
        }
    }

    pub(crate) async fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        let Some(tls) = &self.tls else {
            return self.write_socket(buf).await;
        };

        while !buf.is_empty() {
            let written = self.write_tls(tls, |conn| conn.writer().write(buf)).await?;
            buf = &buf[written..];
        }

        Ok(())
    }

    /// Changes the keys used to send, and asks the client to do the same.
    pub(crate) async fn refresh_keys(&self) {
        let tls = self.tls.as_ref().expect("TLS connection");

        self.write_tls(tls, refresh_keys)
            .await
            .expect("write to client");
    }

    /// Writes the bytes encrypted by the closure.
    async fn write_tls<O>(
        &self,
        tls: &TlsState,
        f: impl FnOnce(&mut ServerConnection) -> io::Result<O>,
    ) -> io::Result<O> {
        let _write = self.write.lock().await;
        let (out, encrypted) = tls.encrypt(f)?;

        self.write_socket(&encrypted).await?;

        Ok(out)
    }

    /// Sets the size of the receive buffer of the socket, so the system doesn't change it.
    pub(crate) fn set_receive_buffer(&self, size: usize) -> io::Result<()> {
        socket2::SockRef::from(&*self.socket).set_recv_buffer_size(size)
    }

    /// Closes the socket, without the TLS close.
    pub(crate) fn shutdown(&self) {
        let _ = socket2::SockRef::from(&*self.socket).shutdown(Shutdown::Both);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("not poisoned")
}
