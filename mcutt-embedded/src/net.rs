//! Connector for the TCP sockets of embassy-net.

use core::fmt::{Debug, Display};

use embassy_net::tcp::{self, State, TcpSocket};
use embassy_net::{IpAddress, Stack, dns};
use embassy_time::Duration;
use embedded_io_async::{ErrorType, Write};
use mcutt_core::logging::debug;

use crate::macros::impl_debug;
use crate::shared::with_timeout;
use crate::{Connector, Split};

pub use embassy_net::tcp::TcpReader;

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
    pub(crate) socket: TcpSocket<'b>,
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
            socket,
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
    /// dropped.
    ///
    /// Call it after a [`disconnect`](crate::Sender::disconnect) before dropping the connector,
    /// otherwise the DISCONNECT could be lost with the socket.
    ///
    /// # Errors
    ///
    /// If the connection was reset.
    pub async fn flush(&mut self) -> Result<(), tcp::Error> {
        self.socket.flush().await
    }

    /// Opens the socket, trying the addresses in order.
    pub(crate) async fn open(&mut self) -> Result<(), TcpError> {
        // Still closing, or the future of the last call was dropped
        if self.socket.state() != State::Closed {
            self.socket.abort();
            // Otherwise the broker could never know that it's closed
            let _ = with_timeout(ABORT_TIMEOUT, self.socket.flush()).await;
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
        &mut self,
        addr: IpAddress,
        timeout: Duration,
    ) -> Result<(), tcp::ConnectError> {
        let connect = self.socket.connect((addr, self.port));

        with_timeout(timeout, connect).await.unwrap_or_else(|_| {
            // It's still connecting
            self.socket.abort();

            Err(tcp::ConnectError::TimedOut)
        })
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

impl<'b> Connector for TcpConnector<'b> {
    type Error = TcpError;

    type Conn<'a>
        = TcpConnection<'a, 'b>
    where
        Self: 'a;

    async fn connect(&mut self) -> Result<Self::Conn<'_>, Self::Error> {
        self.open().await?;

        Ok(TcpConnection {
            socket: &mut self.socket,
        })
    }
}

/// TCP connection opened by the [`TcpConnector`].
///
/// It's closed when it's dropped, the bytes already written are still sent.
pub struct TcpConnection<'a, 'b> {
    socket: &'a mut TcpSocket<'b>,
}

impl Drop for TcpConnection<'_, '_> {
    fn drop(&mut self) {
        self.socket.close();
    }
}

impl ErrorType for TcpConnection<'_, '_> {
    type Error = tcp::Error;
}

impl Split for TcpConnection<'_, '_> {
    type Reader<'s>
        = TcpReader<'s>
    where
        Self: 's;

    type Writer<'s>
        = TcpWriter<'s>
    where
        Self: 's;

    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>) {
        let (reader, writer) = self.socket.split();

        (reader, TcpWriter(writer))
    }
}

/// Writer half of a [`TcpConnection`].
///
/// The bytes are always sent as soon as possible, so `flush` does nothing. The one of embassy-net waits
/// until the peer received them.
pub struct TcpWriter<'s>(tcp::TcpWriter<'s>);

impl ErrorType for TcpWriter<'_> {
    type Error = tcp::Error;
}

impl Write for TcpWriter<'_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.0.write(buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl_debug! {
    [] "TcpConnection" TcpConnection<'_, '_>;
    [] "TcpWriter" TcpWriter<'_>;
}
