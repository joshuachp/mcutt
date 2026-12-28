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
    /// Not locked while waiting to read.
    tls: Option<Arc<Mutex<ServerConnection>>>,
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
        }
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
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
            let mut conn = lock(tls);

            let written = conn.writer().write(buf)?;
            buf = &buf[written..];

            while conn.wants_write() {
                conn.write_tls(&mut &*self.socket)?;
            }
        }

        Ok(())
    }

    /// Changes the keys used to send, and asks the client to do the same.
    pub(crate) fn refresh_keys(&self) {
        let mut conn = lock(self.tls.as_ref().expect("TLS connection"));

        conn.refresh_traffic_keys().expect("TLS 1.3 connection");

        while conn.wants_write() {
            conn.write_tls(&mut &*self.socket).expect("write to client");
        }
    }

    /// Closes the socket, without the TLS close.
    pub(crate) fn shutdown(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

fn lock(tls: &Mutex<ServerConnection>) -> MutexGuard<'_, ServerConnection> {
    tls.lock().expect("TLS connection")
}
