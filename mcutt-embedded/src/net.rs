//! Connector for the TCP sockets of embassy-net.

use core::cell::RefCell;
use core::fmt::{Debug, Display};
use core::future::poll_fn;
use core::pin::pin;
use core::task::{Context, Poll};

use embassy_net::tcp::{self, State, TcpSocket};
use embassy_net::{IpAddress, Stack, dns};
use embassy_time::Duration;
use embedded_io_async::{ErrorType, Read, Write};
use mcutt_core::logging::debug;

use crate::macros::impl_debug;
use crate::shared::with_timeout;
use crate::{Connect, Split};

/// How long to wait for the previous connection to be reset.
const ABORT_TIMEOUT: Duration = Duration::from_millis(100);

/// The TCP connection can't be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum TcpError {
    /// The host couldn't be resolved.
    Dns(dns::Error),
    /// The host has no address.
    NoAddress,
    /// None of the addresses could be reached, it's the error of the last one.
    Connect(tcp::ConnectError),
}

impl Display for TcpError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            TcpError::Dns(error) => write!(f, "couldn't resolve the host: {error:?}"),
            TcpError::NoAddress => write!(f, "the host has no address"),
            TcpError::Connect(error) => write!(f, "couldn't connect: {error:?}"),
        }
    }
}

impl core::error::Error for TcpError {}

/// Opens TCP connections using embassy-net, without encryption.
///
/// It has one socket, used for all the connections. The stack must have a free socket for it, and one
/// for the DNS if the host is not an IP address. Only IPv4 is supported.
///
/// The network must be configured before connecting, otherwise it fails or waits until the
/// [timeout](crate::ClientBuilder::timeout). See [`Stack::wait_config_up`].
pub struct TcpConnector<'b> {
    stack: Stack<'b>,
    host: &'b str,
    port: u16,
    /// Shared by the two halves, it's borrowed only while they are polled.
    socket: RefCell<TcpSocket<'b>>,
    address_timeout: Duration,
}

impl<'b> TcpConnector<'b> {
    /// Default for [`TcpConnector::address_timeout`].
    pub const DEFAULT_ADDRESS_TIMEOUT: Duration = Duration::from_secs(3);

    /// Creates the connector for a broker, with the buffers of the socket.
    ///
    /// The host is a name, or an IP address.
    pub fn new(
        stack: Stack<'b>,
        (host, port): (&'b str, u16),
        rx_buffer: &'b mut [u8],
        tx_buffer: &'b mut [u8],
    ) -> Self {
        let mut socket = TcpSocket::new(stack, rx_buffer, tx_buffer);
        // The packets are already written all together, so waiting only delays them
        socket.set_nagle_enabled(false);

        Self {
            stack,
            host,
            port,
            socket: RefCell::new(socket),
            address_timeout: Self::DEFAULT_ADDRESS_TIMEOUT,
        }
    }

    /// Sets how long to wait for an address before trying the next one, the default is
    /// [3 seconds](TcpConnector::DEFAULT_ADDRESS_TIMEOUT).
    ///
    /// It's used only if the name of the broker has more than one address, and not for the last one. It
    /// must be shorter than the [timeout](crate::ClientBuilder::timeout) of the client, that is for all
    /// of them.
    ///
    /// The network stack returns only one address by default, see `DNS_MAX_RESULT_COUNT` of smoltcp.
    #[must_use]
    pub fn address_timeout(mut self, timeout: Duration) -> Self {
        self.address_timeout = timeout;
        self
    }

    /// Waits until the broker received everything that was sent, also by a connection that was
    /// closed.
    ///
    /// Call it after a [`disconnect`](crate::Sender::disconnect) before dropping the connector,
    /// otherwise the DISCONNECT could be lost with the socket.
    ///
    /// # Errors
    ///
    /// If the connection was reset.
    pub async fn flush(&mut self) -> Result<(), tcp::Error> {
        self.socket.get_mut().flush().await
    }

    /// Opens the socket, trying the addresses in order.
    pub(crate) async fn open(&self) -> Result<(), TcpError> {
        // Still closing, or the future of the last call was dropped
        if self.socket.borrow().state() != State::Closed {
            self.socket.borrow_mut().abort();
            // Otherwise the broker could never know that it's closed
            let flush = poll_fn(|cx| self.poll_socket(cx, async |socket| socket.flush().await));
            let _ = with_timeout(ABORT_TIMEOUT, flush).await;
        }

        let addrs = self
            .stack
            .dns_query(self.host, dns::DnsQueryType::A)
            .await
            .map_err(TcpError::Dns)?;

        let mut last_error = TcpError::NoAddress;

        let mut addrs = addrs.into_iter().peekable();
        while let Some(addr) = addrs.next() {
            // The last one can use all the time left
            let timeout = if addrs.peek().is_some() {
                self.address_timeout
            } else {
                Duration::MAX
            };

            match self.connect_addr(addr, timeout).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    debug!("couldn't connect to {}: {:?}", addr, error);

                    last_error = TcpError::Connect(error);
                }
            }
        }

        Err(last_error)
    }

    async fn connect_addr(
        &self,
        addr: IpAddress,
        timeout: Duration,
    ) -> Result<(), tcp::ConnectError> {
        // Only the first poll starts to connect, then it waits for the state to change
        let mut started = false;
        let connect = poll_fn(|cx| {
            if !started {
                started = true;

                return self
                    .poll_socket(cx, async |socket| socket.connect((addr, self.port)).await);
            }

            // To be woken up when the state changes
            let _ = self.poll_socket(cx, async |socket| socket.wait_write_ready().await);

            match self.socket.borrow().state() {
                State::Closed | State::TimeWait => {
                    Poll::Ready(Err(tcp::ConnectError::ConnectionReset))
                }
                State::SynSent | State::SynReceived => Poll::Pending,
                _ => Poll::Ready(Ok(())),
            }
        });

        with_timeout(timeout, connect).await.unwrap_or_else(|_| {
            // It's still connecting
            self.socket.borrow_mut().abort();

            Err(tcp::ConnectError::TimedOut)
        })
    }

    /// Polls an operation of the socket only once.
    ///
    /// Its future has no state, so it can be dropped. The socket stores the waker.
    fn poll_socket<R>(
        &self,
        cx: &mut Context<'_>,
        operation: impl AsyncFnOnce(&mut TcpSocket<'b>) -> R,
    ) -> Poll<R> {
        let mut socket = self.socket.borrow_mut();

        pin!(operation(&mut socket)).poll(cx)
    }

    pub(crate) fn poll_read(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize, tcp::Error>> {
        self.poll_socket(cx, async |socket| socket.read(buf).await)
    }

    pub(crate) fn poll_write(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, tcp::Error>> {
        self.poll_socket(cx, async |socket| socket.write(buf).await)
    }

    /// Closes the connection, the bytes already written are still sent.
    pub(crate) fn close(&self) {
        self.socket.borrow_mut().close();
    }
}

impl Debug for TcpConnector<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TcpConnector")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl<'b> Split for TcpConnector<'b> {
    type Reader<'a>
        = TcpReader<'a, 'b>
    where
        Self: 'a;

    type Writer<'a>
        = TcpWriter<'a, 'b>
    where
        Self: 'a;

    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>) {
        (TcpReader(self), TcpWriter(self))
    }
}

/// Reader half of a [`TcpConnector`], that also connects it.
pub struct TcpReader<'a, 'b>(&'a TcpConnector<'b>);

impl ErrorType for TcpReader<'_, '_> {
    type Error = tcp::Error;
}

impl Read for TcpReader<'_, '_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| self.0.poll_read(cx, buf)).await
    }
}

impl Connect for TcpReader<'_, '_> {
    type ConnectError = TcpError;

    async fn connect(&mut self) -> Result<(), Self::ConnectError> {
        self.0.open().await
    }

    fn close(&mut self) {
        self.0.close();
    }
}

/// Writer half of a [`TcpConnector`].
///
/// The bytes are always sent as soon as possible, so `flush` does nothing. The one of embassy-net waits
/// until the peer received them.
pub struct TcpWriter<'a, 'b>(&'a TcpConnector<'b>);

impl ErrorType for TcpWriter<'_, '_> {
    type Error = tcp::Error;
}

impl Write for TcpWriter<'_, '_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| self.0.poll_write(cx, buf)).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl_debug! {
    [] "TcpReader" TcpReader<'_, '_>;
    [] "TcpWriter" TcpWriter<'_, '_>;
}
