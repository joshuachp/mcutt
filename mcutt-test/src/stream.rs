//! Socket of a client, that could use TLS.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rustls::ServerConnection;

use crate::tls::ServerTls;

/// Blocking socket, it can be cloned to use it from many threads.
#[derive(Clone)]
pub(crate) struct PeerStream {
    socket: Arc<TcpStream>,
    /// Not locked while waiting to read or write, so a blocked write can't stop the reads.
    tls: Option<Arc<Mutex<ServerConnection>>>,
    /// Locked while writing with TLS, so the records are sent in the order they are encrypted.
    ///
    /// Must be locked before `tls`.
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

            Arc::new(Mutex::new(conn))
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

        let mut encrypted = [0; 16 * 1024];

        loop {
            match lock(tls).reader().read(buf) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                // Without the TLS close
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(0),
                res => return res,
            }

            let read = (&*self.socket).read(&mut encrypted)?;
            let mut encrypted = &encrypted[..read];
            let mut conn = lock(tls);

            loop {
                conn.read_tls(&mut encrypted)?;
                conn.process_new_packets()
                    .map_err(|error| io::Error::new(ErrorKind::ConnectionAborted, error))?;

                if encrypted.is_empty() {
                    break;
                }
            }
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

        self.write_tls(tls, |conn| {
            conn.refresh_traffic_keys().expect("TLS 1.3 connection");

            Ok(())
        })
        .expect("write to client");
    }

    /// Writes the bytes encrypted by the closure.
    fn write_tls<O>(
        &self,
        tls: &Mutex<ServerConnection>,
        f: impl FnOnce(&mut ServerConnection) -> io::Result<O>,
    ) -> io::Result<O> {
        let _write = lock(&self.write);
        let mut encrypted = Vec::new();

        let out = {
            let mut conn = lock(tls);
            let out = f(&mut conn)?;

            while conn.wants_write() {
                conn.write_tls(&mut encrypted)?;
            }

            out
        };

        (&*self.socket).write_all(&encrypted)?;

        Ok(out)
    }

    /// Closes the socket, without the TLS close.
    pub(crate) fn shutdown(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("TLS connection")
}
