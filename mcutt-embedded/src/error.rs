//! Errors of the client.

use core::fmt::Display;

use embedded_io_async::ErrorKind as IoErrorKind;
use mcutt_core::bytes::ErrorKind;
use mcutt_packets::v3::connect::ack::ReturnCode;

/// Error of an operation of the client.
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum Error {
    /// The socket failed.
    Io(IoErrorKind),
    /// The Server closed the connection.
    Eof,
    /// The Server didn't answer in time.
    TimedOut,
    /// The operation or a packet received is not valid, or the store failed.
    Mqtt(mcutt_core::bytes::Error),
}

impl Error {
    pub(crate) fn io(error: &impl embedded_io_async::Error) -> Self {
        Self::Io(error.kind())
    }

    /// Returns the kind of an [`Error::Mqtt`].
    ///
    /// For example with [`ErrorKind::Closed`] the connection was already lost, and with
    /// [`ErrorKind::MaxInflight`] there are too many PUBLISH not acknowledged.
    #[must_use]
    pub fn mqtt_kind(&self) -> Option<ErrorKind> {
        match self {
            Error::Mqtt(error) => Some(error.kind()),
            Error::Io(_) | Error::Eof | Error::TimedOut => None,
        }
    }
}

impl From<mcutt_core::bytes::Error> for Error {
    fn from(error: mcutt_core::bytes::Error) -> Self {
        Self::Mqtt(error)
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Io(kind) => write!(f, "I/O error: {kind:?}"),
            Error::Eof => write!(f, "the server closed the connection"),
            Error::TimedOut => write!(f, "the server didn't answer in time"),
            Error::Mqtt(error) => write!(f, "{error}"),
        }
    }
}

impl core::error::Error for Error {}

/// Error returned by [`ReaderHalf::connect`](crate::ReaderHalf::connect).
///
/// The type parameter is the [error](crate::Connect::ConnectError) of the socket.
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum ConnectError<E> {
    /// The socket couldn't open the connection.
    Connector(E),
    /// The Server refused the connection.
    Refused(ReturnCode),
    /// The connection failed before the CONNACK, or the client can't connect.
    Connection(Error),
}

impl<E> From<Error> for ConnectError<E> {
    fn from(error: Error) -> Self {
        Self::Connection(error)
    }
}

impl<E> From<mcutt_core::bytes::Error> for ConnectError<E> {
    fn from(error: mcutt_core::bytes::Error) -> Self {
        Self::Connection(error.into())
    }
}

impl<E> Display for ConnectError<E>
where
    E: Display,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ConnectError::Connector(error) => write!(f, "couldn't open the connection: {error}"),
            ConnectError::Refused(code) => {
                write!(f, "the server refused the connection: {code:?}")
            }
            ConnectError::Connection(error) => write!(f, "couldn't connect: {error}"),
        }
    }
}

impl<E> core::error::Error for ConnectError<E> where E: core::fmt::Debug + Display {}
