//! Connector for TLS, using embedded-tls over the TCP sockets of embassy-net.
//!
//! A read or a write of embedded-tls breaks the connection if it's dropped in the middle of a record,
//! but the client does it often. So embedded-tls never uses the socket, only the [`Records`] in memory: a
//! received one is passed to it only when it's complete, and one to send is always accepted immediately. Then
//! it waits only between the records, and the halves move the bytes from and to the socket.
//!
//! embedded-tls can't connect twice, so there is a new [`TlsConnection`] each time that uses the same buffers.

use core::cell::RefCell;
use core::fmt::{Debug, Display};
use core::future::poll_fn;
use core::marker::PhantomData;
use core::pin::pin;
use core::task::{Context, Poll, Waker, ready};

use embassy_net::tcp;
use embedded_io_async::{Error as _, ErrorKind, ErrorType, Read, Write};
use embedded_tls::{
    CryptoProvider, FlushPolicy, MaxFragmentLength, TlsConfig, TlsConnection, TlsContext,
};

use crate::macros::impl_debug;
use crate::net::{TcpConnector, TcpError};
use crate::{Connect, Split};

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
    records: RefCell<Records<RX, TX>>,
}

impl<const RX: usize, const TX: usize> TlsBuffers<RX, TX> {
    /// Creates the buffers, it can be used for a `static`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tls_rx: [0; RX],
            tls_tx: [0; TX],
            records: RefCell::new(Records {
                rx: RxRecord {
                    buf: [0; RX],
                    pos: 0,
                    record: 0,
                    filled: 0,
                },
                tx: TxRecord {
                    buf: [0; TX],
                    written: 0,
                    len: 0,
                },
            }),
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
pub struct TlsConnector<'b, P, const RX: usize, const TX: usize>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    /// Dropped before the buffers it uses. It's [`None`] without a connection.
    tls: RefCell<Option<Tls<'b, P, RX, TX>>>,
    buffers: RecordBuffers<'b>,
    records: &'b RefCell<Records<RX, TX>>,
    tcp: TcpConnector<'b>,
    server_name: &'b str,
    config: TlsConfig<'b>,
    /// Biggest content of the records sent.
    max_fragment: usize,
    provider: P,
}

/// Connection of embedded-tls, it owns nothing of the connector.
type Tls<'b, P, const RX: usize, const TX: usize> =
    TlsConnection<'b, RecordSocket<'b, RX, TX>, <P as CryptoProvider>::CipherSuite>;

/// Buffers of the [`TlsConnection`], that doesn't return them when it's dropped.
struct RecordBuffers<'b> {
    rx: *mut [u8],
    tx: *mut [u8],
    _borrow: PhantomData<&'b mut [u8]>,
}

impl<'b, P, const RX: usize, const TX: usize> TlsConnector<'b, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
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
            records,
        } = buffers;

        Self {
            tls: RefCell::new(None),
            buffers: RecordBuffers {
                rx: tls_rx,
                tx: tls_tx,
                _borrow: PhantomData,
            },
            records,
            tcp,
            server_name,
            // embedded-tls doesn't apply it to the records it sends, and it can't be read
            config: config.reset_max_fragment_length(),
            max_fragment: MAX_FRAGMENT,
            provider,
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
        self.tcp.flush().await
    }
}

impl<P, const RX: usize, const TX: usize> Debug for TlsConnector<'_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TlsConnector")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

impl<'b, P, const RX: usize, const TX: usize> Split for TlsConnector<'b, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    type Reader<'a>
        = TlsReader<'a, 'b, P, RX, TX>
    where
        Self: 'a;

    type Writer<'a>
        = TlsWriter<'a, 'b, P, RX, TX>
    where
        Self: 'a;

    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>) {
        let link = Link {
            tcp: &self.tcp,
            records: self.records,
            tls: &self.tls,
        };

        let reader = TlsReader {
            link,
            buffers: &mut self.buffers,
            provider: &mut self.provider,
            config: &self.config,
            server_name: self.server_name,
        };
        let writer = TlsWriter {
            link,
            max_fragment: self.max_fragment,
        };

        (reader, writer)
    }
}

/// Borrow of the connector shared by the two halves.
///
/// Everything is borrowed only while it's polled.
struct Link<'a, 'b, P, const RX: usize, const TX: usize>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    tcp: &'a TcpConnector<'b>,
    records: &'b RefCell<Records<RX, TX>>,
    tls: &'a RefCell<Option<Tls<'b, P, RX, TX>>>,
}

impl<P, const RX: usize, const TX: usize> Clone for Link<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<P, const RX: usize, const TX: usize> Copy for Link<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
}

impl<P, const RX: usize, const TX: usize> Link<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    /// Receives some bytes from the socket, returning `false` if it was closed.
    ///
    /// The current record must not be complete, so there is always space.
    fn poll_fill(self, cx: &mut Context<'_>) -> Poll<Result<bool, ErrorKind>> {
        let rx = &mut self.records.borrow_mut().rx;

        let read = ready!(self.tcp.poll_read(cx, &mut rx.buf[rx.filled..]))
            .map_err(|error| error.kind())?;
        rx.filled += read;

        Poll::Ready(Ok(read > 0))
    }

    /// Writes the records to the socket.
    fn poll_drain(self, cx: &mut Context<'_>) -> Poll<Result<(), ErrorKind>> {
        let tx = &mut self.records.borrow_mut().tx;

        while tx.has_output() {
            let written = ready!(self.tcp.poll_write(cx, &tx.buf[tx.written..tx.len]))
                .map_err(|error| error.kind())?;
            if written == 0 {
                return Poll::Ready(Err(ErrorKind::WriteZero));
            }
            tx.written += written;
        }

        Poll::Ready(Ok(()))
    }
}

/// Reader half of a [`TlsConnector`], that also connects it.
pub struct TlsReader<'a, 'b, P, const RX: usize, const TX: usize>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    link: Link<'a, 'b, P, RX, TX>,
    buffers: &'a mut RecordBuffers<'b>,
    provider: &'a mut P,
    config: &'a TlsConfig<'b>,
    server_name: &'b str,
}

impl<'b, P, const RX: usize, const TX: usize> TlsReader<'_, 'b, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    /// Opens the TLS connection over the TCP one.
    async fn handshake(&mut self) -> Result<Tls<'b, P, RX, TX>, embedded_tls::TlsError> {
        let link = self.link;

        // SAFETY: the pointers are valid for `'b`, and only the connection uses them. There is never
        // another one: the one of the link was dropped by `connect`, that is the only one that stores it,
        // and one of a future that was dropped can't be used anymore.
        let (rx, tx) = unsafe { (&mut *self.buffers.rx, &mut *self.buffers.tx) };
        let mut tls = TlsConnection::new(RecordSocket(link.records), rx, tx);

        let config = self.config.clone().with_server_name(self.server_name);
        {
            let mut open = pin!(tls.open(TlsContext::new(&config, &mut *self.provider)));

            poll_fn(|cx| {
                loop {
                    let opened = open.as_mut().poll(cx);

                    let had_output = link.records.borrow().tx.has_output();
                    let drained = link.poll_drain(cx).map_err(embedded_tls::TlsError::Io)?;

                    if let Poll::Ready(res) = opened {
                        // The last record could still have to be written, it's done by the writer
                        return Poll::Ready(res);
                    }
                    if had_output && drained.is_ready() {
                        // It could be waiting to write another one
                        continue;
                    }

                    let has_record = link.records.borrow_mut().rx.next_record();
                    if has_record.map_err(embedded_tls::TlsError::Io)? {
                        // It can only be waiting to write
                        ready!(drained);

                        return Poll::Ready(Err(embedded_tls::TlsError::InternalError));
                    }
                    if !ready!(link.poll_fill(cx)).map_err(embedded_tls::TlsError::Io)? {
                        return Poll::Ready(Err(embedded_tls::TlsError::ConnectionClosed));
                    }
                }
            })
            .await?;
        }
        // The records are written by the writer, it must not wait after encrypting them
        tls.set_flush_policy(FlushPolicy::Relaxed);

        Ok(tls)
    }
}

impl<P, const RX: usize, const TX: usize> ErrorType for TlsReader<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    type Error = embedded_tls::TlsError;
}

impl<P, const RX: usize, const TX: usize> Read for TlsReader<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| {
            loop {
                {
                    let mut tls = self.link.tls.borrow_mut();
                    let tls = tls.as_mut().ok_or_else(not_connected)?;

                    // It waits only for the next record, so it can be dropped
                    if let Poll::Ready(res) = pin!(tls.read(buf)).poll(cx) {
                        return Poll::Ready(res);
                    }
                }

                if !ready!(self.link.poll_fill(cx)).map_err(embedded_tls::TlsError::Io)? {
                    return Poll::Ready(Ok(0));
                }
            }
        })
        .await
    }
}

impl<P, const RX: usize, const TX: usize> Connect for TlsReader<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    type ConnectError = TlsError;

    async fn connect(&mut self) -> Result<(), Self::ConnectError> {
        // The handshake would continue without verifying the certificate
        if self.provider.verifier().is_err() {
            return Err(TlsError::NoVerifier);
        }

        // Before using its buffers again
        *self.link.tls.borrow_mut() = None;
        self.link.records.borrow_mut().reset();

        self.link.tcp.open().await.map_err(TlsError::Tcp)?;
        let tls = self.handshake().await.map_err(TlsError::Tls)?;

        *self.link.tls.borrow_mut() = Some(tls);

        Ok(())
    }

    fn close(&mut self) {
        self.link.tcp.close();
    }
}

/// Writer half of a [`TlsConnector`].
pub struct TlsWriter<'a, 'b, P, const RX: usize, const TX: usize>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    link: Link<'a, 'b, P, RX, TX>,
    max_fragment: usize,
}

impl<P, const RX: usize, const TX: usize> ErrorType for TlsWriter<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    type Error = embedded_tls::TlsError;
}

impl<P, const RX: usize, const TX: usize> Write for TlsWriter<'_, '_, P, RX, TX>
where
    P: CryptoProvider,
    P::CipherSuite: 'static,
{
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| {
            let mut tls = self.link.tls.borrow_mut();
            let tls = tls.as_mut().ok_or_else(not_connected)?;

            // So the next record is stored without waiting
            ready!(self.link.poll_drain(cx)).map_err(embedded_tls::TlsError::Io)?;

            // One record for each write, otherwise the next one is added to it
            let len = buf.len().min(self.max_fragment);
            let write = pin!(async {
                let written = tls.write(&buf[..len]).await?;
                tls.flush().await?;

                Ok(written)
            });

            match write.poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(res) => Poll::Ready(res),
                // A record is never bigger than the space for it
                Poll::Pending => Poll::Ready(Err(embedded_tls::TlsError::InternalError)),
            }
        })
        .await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        poll_fn(|cx| self.link.poll_drain(cx))
            .await
            .map_err(embedded_tls::TlsError::Io)
    }
}

fn not_connected() -> embedded_tls::TlsError {
    embedded_tls::TlsError::Io(ErrorKind::NotConnected)
}

/// Records received and to send.
struct Records<const RX: usize, const TX: usize> {
    rx: RxRecord<RX>,
    tx: TxRecord<TX>,
}

impl<const RX: usize, const TX: usize> Records<RX, TX> {
    /// Discards the bytes of the previous connection.
    fn reset(&mut self) {
        self.rx.pos = 0;
        self.rx.record = 0;
        self.rx.filled = 0;
        self.tx.written = 0;
        self.tx.len = 0;
    }
}

/// Bytes received from the socket.
struct RxRecord<const RX: usize> {
    buf: [u8; RX],
    /// Start of the bytes not read yet.
    pos: usize,
    /// Bytes left of the current record, it's `0` if it's not complete.
    record: usize,
    /// End of the bytes received.
    filled: usize,
}

impl<const RX: usize> RxRecord<RX> {
    /// Moves to the next record, returning whether it's complete.
    ///
    /// Otherwise there is always space to receive more bytes.
    fn next_record(&mut self) -> Result<bool, ErrorKind> {
        if self.record > 0 {
            return Ok(true);
        }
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
struct TxRecord<const TX: usize> {
    buf: [u8; TX],
    written: usize,
    len: usize,
}

impl<const TX: usize> TxRecord<TX> {
    fn has_output(&self) -> bool {
        self.written < self.len
    }
}

/// Socket used by embedded-tls, that is only memory.
///
/// Its waker is never registered: who is polling embedded-tls also polls the real socket.
#[derive(Clone, Copy)]
struct RecordSocket<'b, const RX: usize, const TX: usize>(&'b RefCell<Records<RX, TX>>);

impl<const RX: usize, const TX: usize> ErrorType for RecordSocket<'_, RX, TX> {
    type Error = ErrorKind;
}

impl<const RX: usize, const TX: usize> Read for RecordSocket<'_, RX, TX> {
    /// Reads some bytes of a record, only when it's complete.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|_| {
            let rx = &mut self.0.borrow_mut().rx;

            if !rx.next_record()? {
                return Poll::Pending;
            }

            Poll::Ready(Ok(rx.take(buf)))
        })
        .await
    }
}

impl<const RX: usize, const TX: usize> Write for RecordSocket<'_, RX, TX> {
    /// Stores the bytes to send, it waits only if there are other ones.
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        poll_fn(|_| {
            let tx = &mut self.0.borrow_mut().tx;

            if tx.has_output() {
                return Poll::Pending;
            }

            let len = buf.len().min(TX);
            tx.buf[..len].copy_from_slice(&buf[..len]);
            tx.written = 0;
            tx.len = len;

            Poll::Ready(Ok(len))
        })
        .await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl_debug! {
    [const RX: usize, const TX: usize] "TlsBuffers" TlsBuffers<RX, TX>;
    [P: CryptoProvider<CipherSuite: 'static>, const RX: usize, const TX: usize]
        "TlsReader" TlsReader<'_, '_, P, RX, TX>;
    [P: CryptoProvider<CipherSuite: 'static>, const RX: usize, const TX: usize]
        "TlsWriter" TlsWriter<'_, '_, P, RX, TX>;
}
