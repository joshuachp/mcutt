//! Traits for the Network Connection of a client.
//!
//! There is a version of them for each way of waiting. In all of them the connection can be opened again after
//! it's lost.

/// For the futures of an embedded executor, that don't have to be [`Send`].
///
/// The socket is split before it's connected. The half that reads also opens the connections, and the one that
/// writes is valid for all of them.
#[cfg(feature = "embedded-io-async")]
pub mod local {
    use embedded_io_async::{Read, Write};

    /// Splits a socket that is not connected, to read and write at the same time.
    ///
    /// The two halves share the socket, for example with a [`RefCell`](core::cell::RefCell) that is borrowed only
    /// while they are polled.
    ///
    /// # Cancel safety
    ///
    /// The client often drops the futures of the halves before they complete. A `read`, `write` or `flush`
    /// that is dropped **must have no effect**: no byte is lost or sent twice, and the connection can
    /// still be used. The traits of [`embedded_io_async`] only suggest it.
    pub trait Split {
        /// Half that opens the connections and reads from them.
        type Reader<'a>: Connect
        where
            Self: 'a;

        /// Half that writes.
        ///
        /// It's an error to write without a connection. The `flush` should not wait for the peer to receive the
        /// bytes, it's called after each write.
        type Writer<'a>: Write
        where
            Self: 'a;

        /// Borrows the two halves.
        fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>);
    }

    /// Opens the Network Connection to the broker, and reads from it.
    #[expect(
        async_fn_in_trait,
        reason = "the futures don't have to be Send on an embedded executor"
    )]
    pub trait Connect: Read {
        /// Error of a connection that can't be opened.
        type ConnectError;

        /// Opens a new connection, closing the previous one.
        ///
        /// The future is dropped if it takes too long, it must be possible to call it again.
        async fn connect(&mut self) -> Result<(), Self::ConnectError>;

        /// Closes the connection, it does nothing if there is none.
        ///
        /// The bytes already written should still be sent, since the last ones are the DISCONNECT.
        fn close(&mut self);
    }
}

/// For the futures that can be sent to other threads.
pub mod send {
    use core::future::Future;

    /// Opens the Network Connections to a broker.
    pub trait Connect {
        /// Address of the broker.
        type Address: ?Sized;

        /// Network Connection, with the two halves if they are not the same type.
        type Conn;

        /// Error of a connection that can't be opened.
        type Error;

        /// Opens a new connection, it's closed if the future is dropped.
        fn connect(
            &self,
            address: &Self::Address,
        ) -> impl Future<Output = Result<Self::Conn, Self::Error>> + Send;
    }
}

/// For the threads.
pub mod blocking {
    /// Opens the Network Connections to a broker.
    pub trait Connect {
        /// Address of the broker.
        type Address: ?Sized;

        /// Network Connection, with the two halves if they are not the same type.
        type Conn;

        /// Error of a connection that can't be opened.
        type Error;

        /// Opens a new connection.
        ///
        /// # Errors
        ///
        /// If the broker can't be reached in time.
        fn connect(&self, address: &Self::Address) -> Result<Self::Conn, Self::Error>;
    }
}
