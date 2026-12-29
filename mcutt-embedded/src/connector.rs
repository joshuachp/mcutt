//! Traits to open the Network Connection.

use embedded_io_async::{ErrorType, Read, Write};

/// Opens the Network Connection to the broker.
///
/// The connection borrows the connector, that can own its buffers. It's dropped before connecting
/// again.
#[expect(
    async_fn_in_trait,
    reason = "the futures don't have to be Send on an embedded executor"
)]
pub trait Connector {
    /// Error of a connection that can't be opened.
    type Error;

    /// Network Connection, closed when it's dropped.
    ///
    /// The bytes already written should still be sent, since the last ones are the DISCONNECT.
    type Conn<'a>: Split
    where
        Self: 'a;

    /// Opens a new connection.
    ///
    /// The future is dropped if it takes longer than the
    /// [timeout](crate::ClientBuilder::timeout), it must be possible to call it again.
    async fn connect(&mut self) -> Result<Self::Conn<'_>, Self::Error>;
}

/// Splits a connection, to read and write at the same time.
///
/// # Cancel safety
///
/// The client often drops the futures of the halves before they complete. A `read`, `write` or `flush`
/// that is dropped **must have no effect**: no byte is lost or sent twice, and the connection can
/// still be used. The traits of [`embedded_io_async`] only suggest it.
pub trait Split: ErrorType {
    /// Half that reads.
    type Reader<'a>: Read<Error = Self::Error>
    where
        Self: 'a;

    /// Half that writes.
    ///
    /// The `flush` should not wait for the peer to receive the bytes, it's called after each packet.
    type Writer<'a>: Write<Error = Self::Error>
    where
        Self: 'a;

    /// Borrows the two halves.
    ///
    /// It can be called many times for the same connection.
    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>);
}
