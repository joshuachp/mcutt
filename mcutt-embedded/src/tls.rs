//! Connector for TLS, using embedded-tls over the TCP sockets of embassy-net.
//!
//! A read or a write of embedded-tls breaks the connection if it's dropped in the middle of a record,
//! but the client does it often. So the [`TlsSocket`] stores the records: a received one is passed to
//! embedded-tls only when it's complete, and one to send is always accepted immediately. Then
//! embedded-tls waits only between the records.

use core::cell::RefCell;
use core::fmt::{Debug, Display};
use core::future::poll_fn;
use core::pin::pin;
use core::task::{Context, Poll, ready};

use embassy_net::tcp;
use embedded_io_async::{Error as _, ErrorKind, ErrorType, Read, Write};
use embedded_tls::{
    CryptoProvider, FlushPolicy, MaxFragmentLength, TlsCipherSuite, TlsConfig, TlsContext,
};

use crate::macros::impl_debug;
use crate::net::{TcpConnector, TcpError};
use crate::{Connector, Split};

pub use embedded_tls::TlsReader;

/// Length of the header of a record.
const HEADER: usize = 5;
/// Biggest content of a record, without its header and the encryption.
const MAX_FRAGMENT: usize = 16 * 1024;

/// The TLS connection can't be opened.
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum TlsError {
    /// The TCP connection can't be opened.
    Tcp(TcpError),
    /// The TLS handshake failed, for example if the certificate of the Server is not valid.
    Tls(embedded_tls::TlsError),
    /// The [`CryptoProvider`] has no verifier, so the Server would not be authenticated.
    NoVerifier,
}

impl Display for TlsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            TlsError::Tcp(error) => write!(f, "{error}"),
            TlsError::Tls(error) => write!(f, "TLS handshake failed: {error:?}"),
            TlsError::NoVerifier => write!(f, "the crypto provider has no verifier"),
        }
    }
}

impl core::error::Error for TlsError {}

/// Buffers of the [`TlsConnector`].
///
/// The type parameters are the sizes of the biggest record that can be received and sent. Each one is
/// used for two buffers, so it's `2 * (RX + TX)` bytes.
///
/// The Server chooses the size of its records, so `RX` should be 16640. It can be smaller only if the
/// Server supports [`TlsConnector::max_fragment_length`], or it's known to never send bigger ones.
/// `TX` must have the space for the handshake, 1024 is usually enough. A bigger packet is sent with
/// more than one record.
pub struct TlsBuffers<const RX: usize, const TX: usize> {
    /// Records being decrypted and encrypted.
    tls_rx: [u8; RX],
    tls_tx: [u8; TX],
    /// Records from and to the socket.
    socket_rx: [u8; RX],
    socket_tx: [u8; TX],
}

impl<const RX: usize, const TX: usize> TlsBuffers<RX, TX> {
    /// Creates the buffers, it can be used for a `static`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tls_rx: [0; RX],
            tls_tx: [0; TX],
            socket_rx: [0; RX],
            socket_tx: [0; TX],
        }
    }
}

impl<const RX: usize, const TX: usize> Default for TlsBuffers<RX, TX> {
    fn default() -> Self {
        Self::new()
    }
}

/// Opens TLS connections, using embedded-tls over a [`TcpConnector`].
///
/// Only TLS 1.3 is supported. The TCP connection is closed without a TLS `close_notify`.
///
/// # Verifying the Server
///
/// The [`CryptoProvider`] has the random number generator, and the verifier for the certificate of the
/// Server. It must be a cryptographically secure generator.
///
/// The default [`CryptoProvider::verifier`] is not implemented, and embedded-tls would accept any
/// certificate. The connector returns [`TlsError::NoVerifier`] instead. This is also the case for the
/// `UnsecureProvider`.
///
/// The `rustpki` feature of embedded-tls has a verifier that doesn't allocate, for the certificates that
/// use ECDSA with P-256. The ones with P-384 or Ed25519 need another feature, and the RSA ones also an
/// allocator. An expired certificate is refused only if its `TlsClock` has the current time.
///
/// It needs a recent version of the `der` crate: if it doesn't compile because Cargo selected a
/// pre-release, use `cargo update` with `--precise` to select the 0.8.3.
pub struct TlsConnector<'b, P, const RX: usize, const TX: usize> {
    link: RefCell<Link<'b, RX, TX>>,
    server_name: &'b str,
    config: TlsConfig<'b>,
    /// Biggest content of the records sent.
    max_fragment: usize,
    provider: P,
    tls_rx: &'b mut [u8; RX],
    tls_tx: &'b mut [u8; TX],
}

impl<'b, P, const RX: usize, const TX: usize> TlsConnector<'b, P, RX, TX>
where
    P: CryptoProvider,
{
    /// Creates the connector, the TCP one has the address of the broker.
    ///
    /// The certificate of the Server must be valid for the server name. It replaces the one of the
    /// configuration, since the name is not verified without it.
    ///
    /// The maximum fragment length of the configuration is ignored, use
    /// [`TlsConnector::max_fragment_length`].
    pub fn new(
        tcp: TcpConnector<'b>,
        server_name: &'b str,
        config: TlsConfig<'b>,
        provider: P,
        buffers: &'b mut TlsBuffers<RX, TX>,
    ) -> Self {
        let TlsBuffers {
            tls_rx,
            tls_tx,
            socket_rx,
            socket_tx,
        } = buffers;

        Self {
            link: RefCell::new(Link {
                tcp,
                rx: RxRecord {
                    buf: socket_rx,
                    pos: 0,
                    record: 0,
                    filled: 0,
                },
                tx: TxRecord {
                    buf: socket_tx,
                    written: 0,
                    len: 0,
                },
            }),
            server_name,
            // embedded-tls doesn't apply it to the records it sends, and it can't be read
            config: config.reset_max_fragment_length(),
            max_fragment: MAX_FRAGMENT,
            provider,
            tls_rx,
            tls_tx,
        }
    }

    /// Asks the Server to send only records with at most this length, and does the same.
    ///
    /// Many Servers don't support it and send bigger ones, see [`TlsBuffers`].
    #[must_use]
    pub fn max_fragment_length(mut self, max: MaxFragmentLength) -> Self {
        self.config = self.config.with_max_fragment_length(max);
        self.max_fragment = match max {
            MaxFragmentLength::Bits9 => 1 << 9,
            MaxFragmentLength::Bits10 => 1 << 10,
            MaxFragmentLength::Bits11 => 1 << 11,
            MaxFragmentLength::Bits12 => 1 << 12,
        };
        self
    }

    /// Waits until the broker received everything that was sent, see [`TcpConnector::flush`].
    ///
    /// # Errors
    ///
    /// If the connection was reset.
    pub async fn flush(&mut self) -> Result<(), tcp::Error> {
        self.link.get_mut().tcp.flush().await
    }
}

impl<P, const RX: usize, const TX: usize> Debug for TlsConnector<'_, P, RX, TX> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TlsConnector")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

impl<'b, P, const RX: usize, const TX: usize> Connector for TlsConnector<'b, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    type Error = TlsError;

    type Conn<'a>
        = TlsConnection<'a, 'b, P::CipherSuite, RX, TX>
    where
        Self: 'a;

    async fn connect(&mut self) -> Result<Self::Conn<'_>, Self::Error> {
        // The handshake would continue without verifying the certificate
        if self.provider.verifier().is_err() {
            return Err(TlsError::NoVerifier);
        }

        let link = self.link.get_mut();
        link.reset();
        link.tcp.open().await.map_err(TlsError::Tcp)?;

        let socket = TlsSocket(&self.link);
        let mut conn = TlsConnection {
            tls: embedded_tls::TlsConnection::new(socket, self.tls_rx, self.tls_tx),
            socket,
            max_fragment: self.max_fragment,
        };

        let config = self.config.clone().with_server_name(self.server_name);
        conn.tls
            .open(TlsContext::new(&config, &mut self.provider))
            .await
            .map_err(TlsError::Tls)?;
        // The records are written by the `TlsWriter`, it must not wait after encrypting them
        conn.tls.set_flush_policy(FlushPolicy::Relaxed);

        Ok(conn)
    }
}

/// TCP connection, with the records received and to send.
struct Link<'b, const RX: usize, const TX: usize> {
    tcp: TcpConnector<'b>,
    rx: RxRecord<'b, RX>,
    tx: TxRecord<'b, TX>,
}

impl<const RX: usize, const TX: usize> Link<'_, RX, TX> {
    /// Discards the bytes of the previous connection.
    fn reset(&mut self) {
        self.rx.pos = 0;
        self.rx.record = 0;
        self.rx.filled = 0;
        self.tx.written = 0;
        self.tx.len = 0;
    }

    /// Reads some bytes of a record, only when it's complete.
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut [u8],
    ) -> Poll<Result<usize, ErrorKind>> {
        while self.rx.record == 0 {
            if self.rx.next_record()? {
                break;
            }

            let read = {
                let future = pin!(self.tcp.socket.read(&mut self.rx.buf[self.rx.filled..]));
                // It has no state, so it can be dropped
                ready!(future.poll(cx)).map_err(|error| error.kind())?
            };
            if read == 0 {
                return Poll::Ready(Ok(0));
            }
            self.rx.filled += read;
        }

        Poll::Ready(Ok(self.rx.take(out)))
    }

    /// Writes the bytes stored to the socket.
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ErrorKind>> {
        while self.tx.written < self.tx.len {
            let bytes = &self.tx.buf[self.tx.written..self.tx.len];
            let written = {
                let future = pin!(self.tcp.socket.write(bytes));
                // It has no state, so it can be dropped
                ready!(future.poll(cx)).map_err(|error| error.kind())?
            };
            if written == 0 {
                return Poll::Ready(Err(ErrorKind::WriteZero));
            }
            self.tx.written += written;
        }

        Poll::Ready(Ok(()))
    }

    /// Stores the bytes to send, it waits only if there are other ones.
    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<Result<usize, ErrorKind>> {
        ready!(self.poll_drain(cx))?;

        let len = bytes.len().min(TX);
        self.tx.buf[..len].copy_from_slice(&bytes[..len]);
        self.tx.written = 0;
        self.tx.len = len;

        Poll::Ready(Ok(len))
    }
}

/// Bytes received from the socket.
struct RxRecord<'b, const RX: usize> {
    buf: &'b mut [u8; RX],
    /// Start of the bytes not read yet.
    pos: usize,
    /// Bytes left of the current record, it's `0` if it's not complete.
    record: usize,
    /// End of the bytes received.
    filled: usize,
}

impl<const RX: usize> RxRecord<'_, RX> {
    /// Moves to the next record, returning whether it's complete.
    ///
    /// Otherwise there is always space to receive more bytes.
    fn next_record(&mut self) -> Result<bool, ErrorKind> {
        if self.pos == self.filled {
            self.pos = 0;
            self.filled = 0;
        }

        let len = match self.buf[self.pos..self.filled] {
            [_, _, _, high, low, ..] => HEADER + usize::from(u16::from_be_bytes([high, low])),
            _ => HEADER,
        };
        if len > RX {
            return Err(ErrorKind::OutOfMemory);
        }
        if self.filled - self.pos < len {
            // Moved only if it doesn't fit, since many small records can be received together
            if self.pos + len > RX {
                self.buf.copy_within(self.pos..self.filled, 0);
                self.filled -= self.pos;
                self.pos = 0;
            }

            return Ok(false);
        }

        self.record = len;

        Ok(true)
    }

    /// Copies some bytes of the current record.
    fn take(&mut self, out: &mut [u8]) -> usize {
        let len = out.len().min(self.record);
        out[..len].copy_from_slice(&self.buf[self.pos..self.pos + len]);
        self.pos += len;
        self.record -= len;

        len
    }
}

/// Bytes to write to the socket.
struct TxRecord<'b, const TX: usize> {
    buf: &'b mut [u8; TX],
    written: usize,
    len: usize,
}

/// Socket used by embedded-tls, shared by its two halves.
///
/// It's borrowed only while it's polled.
pub struct TlsSocket<'a, 'b, const RX: usize, const TX: usize>(&'a RefCell<Link<'b, RX, TX>>);

impl<const RX: usize, const TX: usize> Clone for TlsSocket<'_, '_, RX, TX> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<const RX: usize, const TX: usize> Copy for TlsSocket<'_, '_, RX, TX> {}

impl<const RX: usize, const TX: usize> ErrorType for TlsSocket<'_, '_, RX, TX> {
    type Error = ErrorKind;
}

impl<const RX: usize, const TX: usize> Read for TlsSocket<'_, '_, RX, TX> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| self.0.borrow_mut().poll_read(cx, buf)).await
    }
}

impl<const RX: usize, const TX: usize> Write for TlsSocket<'_, '_, RX, TX> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| self.0.borrow_mut().poll_write(cx, buf)).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        poll_fn(|cx| self.0.borrow_mut().poll_drain(cx)).await
    }
}

/// TLS connection opened by the [`TlsConnector`].
///
/// The TCP connection is closed when it's dropped, the bytes already flushed are still sent.
pub struct TlsConnection<'a, 'b, C, const RX: usize, const TX: usize>
where
    C: TlsCipherSuite + 'static,
{
    tls: embedded_tls::TlsConnection<'a, TlsSocket<'a, 'b, RX, TX>, C>,
    socket: TlsSocket<'a, 'b, RX, TX>,
    max_fragment: usize,
}

impl<C, const RX: usize, const TX: usize> Drop for TlsConnection<'_, '_, C, RX, TX>
where
    C: TlsCipherSuite + 'static,
{
    fn drop(&mut self) {
        self.socket.0.borrow_mut().tcp.socket.close();
    }
}

impl<C, const RX: usize, const TX: usize> ErrorType for TlsConnection<'_, '_, C, RX, TX>
where
    C: TlsCipherSuite + 'static,
{
    type Error = embedded_tls::TlsError;
}

impl<'a, 'b, C, const RX: usize, const TX: usize> Split for TlsConnection<'a, 'b, C, RX, TX>
where
    C: TlsCipherSuite + 'static,
{
    type Reader<'s>
        = TlsReader<'s, TlsSocket<'a, 'b, RX, TX>, C>
    where
        Self: 's;

    type Writer<'s>
        = TlsWriter<'s, 'a, 'b, C, RX, TX>
    where
        Self: 's;

    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>) {
        let (reader, tls) = self.tls.split();
        let writer = TlsWriter {
            tls,
            socket: self.socket,
            max_fragment: self.max_fragment,
        };

        (reader, writer)
    }
}

/// Writer half of a [`TlsConnection`].
pub struct TlsWriter<'s, 'a, 'b, C, const RX: usize, const TX: usize>
where
    C: TlsCipherSuite + 'static,
{
    tls: embedded_tls::TlsWriter<'s, TlsSocket<'a, 'b, RX, TX>, C>,
    socket: TlsSocket<'a, 'b, RX, TX>,
    max_fragment: usize,
}

impl<C, const RX: usize, const TX: usize> TlsWriter<'_, '_, '_, C, RX, TX>
where
    C: TlsCipherSuite + 'static,
{
    /// Writes the last record to the socket, so the next one is stored without waiting.
    async fn drain(&mut self) -> Result<(), embedded_tls::TlsError> {
        self.socket
            .flush()
            .await
            .map_err(embedded_tls::TlsError::Io)
    }
}

impl<C, const RX: usize, const TX: usize> ErrorType for TlsWriter<'_, '_, '_, C, RX, TX>
where
    C: TlsCipherSuite + 'static,
{
    type Error = embedded_tls::TlsError;
}

impl<'s, 'a: 's, 'b: 's, C, const RX: usize, const TX: usize> Write
    for TlsWriter<'s, 'a, 'b, C, RX, TX>
where
    C: TlsCipherSuite + 'static,
{
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.drain().await?;

        // One record for each write, otherwise the next one is added to it. It never waits, since the
        // last record was already written to the socket
        let len = buf.len().min(self.max_fragment);
        let written = self.tls.write(&buf[..len]).await?;
        self.tls.flush().await?;

        Ok(written)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.drain().await?;
        self.tls.flush().await?;
        self.drain().await
    }
}

impl_debug! {
    [const RX: usize, const TX: usize] "TlsBuffers" TlsBuffers<RX, TX>;
    [const RX: usize, const TX: usize] "TlsSocket" TlsSocket<'_, '_, RX, TX>;
    [C: TlsCipherSuite + 'static, const RX: usize, const TX: usize]
        "TlsConnection" TlsConnection<'_, '_, C, RX, TX>;
    [C: TlsCipherSuite + 'static, const RX: usize, const TX: usize]
        "TlsWriter" TlsWriter<'_, '_, '_, C, RX, TX>;
}
