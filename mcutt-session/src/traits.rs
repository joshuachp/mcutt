//! Traits to send and receive the packets, implemented by the clients.
//!
//! The methods are the same for every client, but not how they wait.

/// Asynchronous version, the futures can be sent to other threads.
pub mod send {
    use core::borrow::Borrow;
    use core::future::Future;
    use core::num::NonZero;

    use mcutt_core::bytes::Error;
    #[cfg(doc)]
    use mcutt_core::bytes::ErrorKind;
    use mcutt_packets::v3::packet::Packet;
    use mcutt_packets::v3::publish::PublishAck;
    use mcutt_packets::v3::publish::builder::PublishBuilder;
    use mcutt_packets::v3::subscribe::builder::SubscribeFilter;

    #[cfg(doc)]
    use crate::Options;
    #[cfg(doc)]
    use mcutt_store::Store;

    /// Sends packet to the broker.
    ///
    /// # Sending a PUBLISH
    ///
    /// A PUBLISH with QoS 1 or 2 needs a packet identifier, so the application knows which message it's
    /// for before it's sent:
    ///
    /// 1. Get an identifier with [`Sender::reserve_pkid`], and associate it to the message.
    /// 2. Send the message with [`Sender::publish`].
    /// 3. When [`Receiver::recv`] returns the acknowledgement for the identifier, mark the message as
    ///    sent. It's the PUBACK for QoS 1. For QoS 2 it's the PUBREC, but the identifier is still in use
    ///    until the PUBCOMP.
    ///
    /// The identifier can be reserved again only after the next call to [`Receiver::recv`], so the
    /// application must be done with the acknowledgement before it.
    ///
    /// The packets not acknowledged are kept in the [`Store`]. They are sent again automatically on the
    /// next connection, before any other packet, if the Server still has the session. Otherwise they are
    /// discarded, and the application must publish again the messages without a PUBACK or PUBREC, see
    /// [lost session](mcutt_store#lost-session).
    ///
    /// # Lost connection
    ///
    /// The connection is lost when [`Receiver::recv`] returns an I/O error or a protocol violation, or if a packet
    /// can't be written. It's also lost if the Server stops answering for a whole keep alive, but only while
    /// calling [`Receiver::recv`]. Until the client connects again:
    ///
    /// - A PUBLISH with QoS 1 or 2 waits, and it's sent after the reconnection. It's not stored in the meantime.
    /// - The other packets can't be sent, it's an error with [`ErrorKind::Closed`].
    ///
    /// So the one that connects can't wait for a PUBLISH at the same time, unless it uses a `select!` or a timeout.
    ///
    /// # Acknowledgements
    ///
    /// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
    /// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
    ///
    /// # Cancel safety
    ///
    /// If one of the futures is dropped before it completes, the packet could be sent or not. Usually it
    /// is, so a timeout doesn't discard it. For a PUBLISH with QoS 1 or 2, calling [`Sender::publish`]
    /// again with the same packet identifier without the DUP flag sends it only if it was not, otherwise
    /// it's an error.
    ///
    /// With a store that has to wait, a PUBLISH that is being stored is still sent also if the future is dropped.
    ///
    /// It's never sent partially: the bytes left are written by the next packet sent or by
    /// [`Receiver::recv`]. A `recv` that was already waiting writes them when it's woken up, for example
    /// by the keep alive. Dropping [`Sender::disconnect`] can also close the connection.
    pub trait Sender {
        /// Reserves a packet identifier for a PUBLISH with QoS 1 or 2.
        ///
        /// It's in use until the PUBLISH is acknowledged, or [`Sender::release_pkid`] is called. It can
        /// be reserved before connecting.
        fn reserve_pkid(&self) -> Result<NonZero<u16>, Error>;

        /// Releases a packet identifier that will not be used.
        ///
        /// It's an error if it's not reserved, or if the PUBLISH was already sent.
        fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error>;

        /// Sends a PUBLISH packet.
        ///
        /// The packet identifier of a PUBLISH with QoS 1 or 2 must be reserved with
        /// [`Sender::reserve_pkid`]. On success the packet is in the [`Store`] until the application
        /// [handled](mcutt_store#states) its acknowledgement, or the session is lost. But it could still have to be
        /// sent if the connection is lost. On error it was not accepted,
        /// and the identifier is still reserved.
        ///
        /// It waits:
        ///
        /// - For a connection, also before the first one.
        /// - For the next PUBACK or PUBCOMP, if there are already [`Options::max_inflight`] PUBLISH with QoS 1 or 2
        ///   not acknowledged.
        /// - For space in the buffer, see [`Options::send_buffer`].
        ///
        /// The first two are only for QoS 1 and 2, and they need the reader: it must be used from another task, or
        /// polled concurrently. It's an error if it was dropped, or if the connection is closed by the application.
        ///
        /// A client that is not split can't receive while it's sending. So it doesn't wait for them and it returns
        /// an error with [`ErrorKind::Closed`] or [`ErrorKind::MaxInflight`]. Nothing is sent and the identifier is
        /// still reserved: connect again, or call [`Receiver::recv`] until the next acknowledgement, and try again.
        ///
        /// The messages are sent in order only if each call completes before the next one.
        ///
        /// A packet bigger than [`Options::max_send_size`] is an error with [`ErrorKind::PacketTooBig`].
        ///
        /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
        /// flag. It's not needed on a new connection: the Client already does it if the Server has the session, and
        /// otherwise it must be a new message.
        fn publish(
            &self,
            publish: PublishBuilder<'_>,
        ) -> impl Future<Output = Result<(), Error>> + Send;

        /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
        fn subscribe(
            &self,
            filters: &[SubscribeFilter<'_>],
        ) -> impl Future<Output = Result<NonZero<u16>, Error>> + Send;

        /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
        fn unsubscribe<F, S>(
            &self,
            filters: F,
        ) -> impl Future<Output = Result<NonZero<u16>, Error>> + Send
        where
            for<'f> &'f F: IntoIterator<Item = &'f S>,
            F: Send,
            S: Borrow<str>;

        /// Acknowledges the last PUBLISH with QoS 1 or 2 returned by [`Receiver::recv`].
        ///
        /// The Client MUST acknowledge every PUBLISH it receives, even if it doesn't process it
        /// [MQTT-4.5.0-2]. A PUBLISH must be acknowledged before receiving the next packet, so the
        /// acknowledgements are sent in the order the PUBLISH packets were received [MQTT-4.6.0-2]
        /// [MQTT-4.6.0-3].
        ///
        /// Use [`Publish::ack`](mcutt_packets::v3::publish::Publish::ack) to create the acknowledgement.
        /// It's an error if it doesn't match the PUBLISH waiting for one.
        ///
        /// If the future is dropped, [`Receiver::recv`] returns an error only if the acknowledgement
        /// still has to be sent.
        fn ack(&self, ack: PublishAck) -> impl Future<Output = Result<(), Error>> + Send;

        /// Sends a DISCONNECT packet.
        ///
        /// The Network Connection is closed after the packet is sent, or if the future is dropped
        /// while sending it. The client can't reconnect after it.
        ///
        /// If the socket is full, the packets that other tasks are still waiting to send can fail with
        /// [`ErrorKind::Closed`].
        ///
        /// If the connection is lost nothing is sent, but to connect again fails with [`ErrorKind::Closed`].
        fn disconnect(&self) -> impl Future<Output = Result<(), Error>> + Send;
    }

    /// Receives packet from the broker.
    pub trait Receiver {
        /// Receives and parses a packet.
        ///
        /// A PUBLISH with QoS 1 or 2 must be acknowledged with [`Sender::ack`] before the next call,
        /// otherwise an error is returned. A duplicate PUBLISH with QoS 2 is acknowledged by the Client
        /// and not returned [MQTT-4.3.3-2]. Neither is an acknowledgement that doesn't match a packet
        /// sent.
        ///
        /// A message is delivered when its PUBACK or PUBREC is returned. The next call confirms that the
        /// application handled it: only then the message is removed from the [`Store`], and the PUBREL is sent
        /// for a PUBREC. See the [states](mcutt_store#states).
        ///
        /// On any other error the Network Connection is closed, and the client can connect again.
        ///
        /// If nothing is received for a whole keep alive after a PINGREQ,
        /// the connection is dead and the error is a [`TimedOut`](std::io::ErrorKind::TimedOut) one.
        ///
        /// It must be polled for the Client to send the PINGREQ packets for the keep alive.
        ///
        /// # Cancel safety
        ///
        /// This method is cancel safe. If the future is dropped before it completes, no packet is lost
        /// and the next call continues to read from the same point.
        fn recv(&mut self) -> impl Future<Output = Result<Packet<'_>, Error>> + Send;
    }
}

/// For the futures of an embedded executor, that don't have to be [`Send`].
pub mod local {
    use core::borrow::Borrow;
    use core::num::NonZero;

    #[cfg(doc)]
    use mcutt_core::bytes::ErrorKind;
    use mcutt_packets::v3::packet::Packet;
    use mcutt_packets::v3::publish::PublishAck;
    use mcutt_packets::v3::publish::builder::PublishBuilder;
    use mcutt_packets::v3::subscribe::builder::SubscribeFilter;

    #[cfg(doc)]
    use crate::Options;
    #[cfg(doc)]
    use mcutt_store::Store;

    /// Sends packet to the broker.
    ///
    /// # Sending a PUBLISH
    ///
    /// A PUBLISH with QoS 1 or 2 needs a packet identifier, so the application knows which message it's
    /// for before it's sent:
    ///
    /// 1. Get an identifier with [`Sender::reserve_pkid`], and associate it to the message.
    /// 2. Send the message with [`Sender::publish`].
    /// 3. When [`Receiver::recv`] returns the acknowledgement for the identifier, mark the message as
    ///    sent. It's the PUBACK for QoS 1. For QoS 2 it's the PUBREC, but the identifier is still in use
    ///    until the PUBCOMP.
    ///
    /// The identifier can be reserved again only after the next call to [`Receiver::recv`], so the
    /// application must be done with the acknowledgement before it.
    ///
    /// The packets not acknowledged are kept in the [`Store`]. They are sent again automatically on the
    /// next connection, before any other packet, if the Server still has the session. Otherwise they are
    /// discarded, and the application must publish again the messages without a PUBACK or PUBREC, see
    /// [lost session](mcutt_store#lost-session).
    ///
    /// # Lost connection
    ///
    /// The connection is lost when [`Receiver::recv`] returns an I/O error or a protocol violation, or if a packet
    /// can't be written. It's also lost if the Server stops answering for a whole keep alive, but only while
    /// calling [`Receiver::recv`]. Until the client connects again:
    ///
    /// - A PUBLISH with QoS 1 or 2 waits, and it's sent after the reconnection. It's not stored in the meantime.
    /// - The other packets can't be sent, it's an error with [`ErrorKind::Closed`].
    ///
    /// So the one that connects can't wait for a PUBLISH at the same time, unless it uses a `select` or a timeout.
    ///
    /// A future that is sending must be polled or dropped, otherwise the client can't connect again.
    ///
    /// # Acknowledgements
    ///
    /// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
    /// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
    ///
    /// # Cancel safety
    ///
    /// If one of the futures is dropped before it completes, the packet could be sent or not. Usually it
    /// is, so a timeout doesn't discard it. For a PUBLISH with QoS 1 or 2, calling [`Sender::publish`]
    /// again with the same packet identifier without the DUP flag sends it only if it was not, otherwise
    /// it's an error.
    ///
    /// It's never sent partially: the bytes left are written by the next packet sent or by
    /// [`Receiver::recv`]. A `recv` that was already waiting writes them too.
    ///
    /// With a store that has to wait, a PUBLISH that is being stored is not sent if the future is dropped. Dropping
    /// [`Sender::disconnect`] can also close the connection.
    #[expect(
        async_fn_in_trait,
        reason = "the futures don't have to be Send on an embedded executor"
    )]
    pub trait Sender {
        /// Error of the operations.
        type Error: core::error::Error + From<mcutt_core::bytes::Error>;

        /// Reserves a packet identifier for a PUBLISH with QoS 1 or 2.
        ///
        /// It's in use until the PUBLISH is acknowledged, or [`Sender::release_pkid`] is called. It can
        /// be reserved before connecting. It's an error if the store is full.
        fn reserve_pkid(&self) -> Result<NonZero<u16>, Self::Error>;

        /// Reserves a packet identifier like [`Sender::reserve_pkid`], waiting for a free one if the store is
        /// full.
        ///
        /// The identifiers in use are released by [`Receiver::recv`], so it must be polled at the same time. A
        /// client that is not split can't receive while it's waiting, so it returns the error immediately. It's
        /// the same without a connection.
        ///
        /// No identifier is reserved if the future is dropped before it completes.
        async fn wait_pkid(&self) -> Result<NonZero<u16>, Self::Error>;

        /// Releases a packet identifier that will not be used.
        ///
        /// It's an error if it's not reserved, or if the PUBLISH was already sent.
        fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Self::Error>;

        /// Sends a PUBLISH packet.
        ///
        /// The packet identifier of a PUBLISH with QoS 1 or 2 must be reserved with
        /// [`Sender::reserve_pkid`]. On success the packet is in the [`Store`] until the application
        /// [handled](mcutt_store#states) its acknowledgement, or the session is lost. But it could still have to be
        /// sent if the connection is lost. On error it was not accepted,
        /// and the identifier is still reserved.
        ///
        /// It waits:
        ///
        /// - For a connection, also before the first one.
        /// - For the next PUBACK or PUBCOMP, if there are already [`Options::max_inflight`] PUBLISH with QoS 1 or 2
        ///   not acknowledged.
        /// - For space in the send buffer.
        ///
        /// The first two are only for QoS 1 and 2, and they need the reader: it must be used from another task, or
        /// polled concurrently. It's an error if it was dropped, or if the connection is closed by the application.
        ///
        /// A client that is not split can't receive while it's sending. So it doesn't wait for them and it returns
        /// an error with [`ErrorKind::Closed`] or [`ErrorKind::MaxInflight`]. Nothing is sent and the identifier is
        /// still reserved: connect again, or call [`Receiver::recv`] until the next acknowledgement, and try again.
        ///
        /// The messages are sent in order only if each call completes before the next one.
        ///
        /// A packet bigger than [`Options::max_send_size`] is an error with [`ErrorKind::PacketTooBig`].
        ///
        /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
        /// flag. It's not needed on a new connection: the Client already does it if the Server has the session, and
        /// otherwise it must be a new message.
        async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Self::Error>;

        /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
        async fn subscribe(
            &self,
            filters: &[SubscribeFilter<'_>],
        ) -> Result<NonZero<u16>, Self::Error>;

        /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
        async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Self::Error>
        where
            for<'f> &'f F: IntoIterator<Item = &'f S>,
            S: Borrow<str>;

        /// Acknowledges the last PUBLISH with QoS 1 or 2 returned by [`Receiver::recv`].
        ///
        /// The Client MUST acknowledge every PUBLISH it receives, even if it doesn't process it
        /// [MQTT-4.5.0-2]. A PUBLISH must be acknowledged before receiving the next packet, so the
        /// acknowledgements are sent in the order the PUBLISH packets were received [MQTT-4.6.0-2]
        /// [MQTT-4.6.0-3].
        ///
        /// Use [`Publish::ack`](mcutt_packets::v3::publish::Publish::ack) to create the acknowledgement.
        /// It's an error if it doesn't match the PUBLISH waiting for one. The connection is lost if the store has no
        /// space for another QoS 2 identifier.
        ///
        /// If the future is dropped, [`Receiver::recv`] returns an error only if the acknowledgement
        /// still has to be sent.
        async fn ack(&self, ack: PublishAck) -> Result<(), Self::Error>;

        /// Sends a DISCONNECT packet.
        ///
        /// No other packet can be sent or received after it, or if the future is dropped while sending it. The
        /// client can't connect again. The Network Connection is closed by the next [`Receiver::recv`], or when
        /// the client is dropped [MQTT-3.14.4-1].
        ///
        /// If the socket is full, the packets that other tasks are still waiting to send can fail with
        /// [`ErrorKind::Closed`].
        ///
        /// If the connection is lost nothing is sent, but to connect again fails with [`ErrorKind::Closed`].
        async fn disconnect(&self) -> Result<(), Self::Error>;
    }

    /// Receives packet from the broker.
    #[expect(
        async_fn_in_trait,
        reason = "the futures don't have to be Send on an embedded executor"
    )]
    pub trait Receiver {
        /// Error of the operations.
        type Error: core::error::Error + From<mcutt_core::bytes::Error>;

        /// Receives and parses a packet.
        ///
        /// A PUBLISH with QoS 1 or 2 must be acknowledged with [`Sender::ack`] before the next call,
        /// otherwise an error is returned. A duplicate PUBLISH with QoS 2 is acknowledged by the Client
        /// and not returned [MQTT-4.3.3-2]. Neither is an acknowledgement that doesn't match a packet
        /// sent.
        ///
        /// A message is delivered when its PUBACK or PUBREC is returned. The next call confirms that the
        /// application handled it: only then the message is removed from the [`Store`], and the PUBREL is sent
        /// for a PUBREC. See the [states](mcutt_store#states).
        ///
        /// On any other error the Network Connection is closed, and the client can connect again.
        ///
        /// If nothing is received for a whole keep alive after a PINGREQ, the connection is lost.
        ///
        /// It must be polled for the Client to send the PINGREQ packets for the keep alive.
        ///
        /// # Cancel safety
        ///
        /// This method is cancel safe. If the future is dropped before it completes, no packet is lost
        /// and the next call continues to read from the same point.
        ///
        /// It could also be using the store. That operation is then done again from the start by the next call, so
        /// with a flash avoid dropping it often.
        async fn recv(&mut self) -> Result<Packet<'_>, Self::Error>;
    }
}

/// Blocking version, for the threads.
pub mod blocking {
    use core::borrow::Borrow;
    use core::num::NonZero;
    use core::time::Duration;

    use mcutt_core::bytes::Error;
    #[cfg(doc)]
    use mcutt_core::bytes::ErrorKind;
    use mcutt_packets::v3::packet::Packet;
    use mcutt_packets::v3::publish::PublishAck;
    use mcutt_packets::v3::publish::builder::PublishBuilder;
    use mcutt_packets::v3::subscribe::builder::SubscribeFilter;

    #[cfg(doc)]
    use crate::Options;
    #[cfg(doc)]
    use mcutt_store::Store;

    /// Sends packet to the broker.
    ///
    /// # Sending a PUBLISH
    ///
    /// A PUBLISH with QoS 1 or 2 needs a packet identifier, so the application knows which message it's
    /// for before it's sent:
    ///
    /// 1. Get an identifier with [`Sender::reserve_pkid`], and associate it to the message.
    /// 2. Send the message with [`Sender::publish`].
    /// 3. When [`Receiver::recv`] returns the acknowledgement for the identifier, mark the message as
    ///    sent. It's the PUBACK for QoS 1. For QoS 2 it's the PUBREC, but the identifier is still in use
    ///    until the PUBCOMP.
    ///
    /// The identifier can be reserved again only after the next call to [`Receiver::recv`], so the
    /// application must be done with the acknowledgement before it.
    ///
    /// The packets not acknowledged are kept in the [`Store`]. They are sent again automatically on the
    /// next connection, before any other packet, if the Server still has the session. Otherwise they are
    /// discarded, and the application must publish again the messages without a PUBACK or PUBREC, see
    /// [lost session](mcutt_store#lost-session).
    ///
    /// # Lost connection
    ///
    /// The connection is lost when [`Receiver::recv`] returns an I/O error or a protocol violation, or if a packet
    /// can't be written. It's also lost if the Server stops answering for a whole keep alive, but only while
    /// calling [`Receiver::recv`]. Until the client connects again:
    ///
    /// - A PUBLISH with QoS 1 or 2 waits, and it's sent after the reconnection. It's not stored in the meantime.
    /// - The other packets can't be sent, it's an error with [`ErrorKind::Closed`].
    ///
    /// So the one that connects can't wait for a PUBLISH at the same time, unless it uses a timeout.
    ///
    /// # Acknowledgements
    ///
    /// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
    /// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
    pub trait Sender {
        /// Reserves a packet identifier for a PUBLISH with QoS 1 or 2.
        ///
        /// It's in use until the PUBLISH is acknowledged, or [`Sender::release_pkid`] is called. It can
        /// be reserved before connecting.
        fn reserve_pkid(&self) -> Result<NonZero<u16>, Error>;

        /// Releases a packet identifier that will not be used.
        ///
        /// It's an error if it's not reserved, or if the PUBLISH was already sent.
        fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error>;

        /// Sends a PUBLISH packet.
        ///
        /// The packet identifier of a PUBLISH with QoS 1 or 2 must be reserved with
        /// [`Sender::reserve_pkid`]. On success the packet is in the [`Store`] until the application
        /// [handled](mcutt_store#states) its acknowledgement, or the session is lost. But it could still have to be
        /// sent if the connection is lost. On error it was not accepted,
        /// and the identifier is still reserved.
        ///
        /// It waits:
        ///
        /// - For a connection, also before the first one.
        /// - For the next PUBACK or PUBCOMP, if there are already [`Options::max_inflight`] PUBLISH with QoS 1 or 2
        ///   not acknowledged.
        /// - For space in the buffer, see [`Options::send_buffer`].
        ///
        /// The first two are only for QoS 1 and 2, and they need the reader: it must be used from another thread. It's
        /// an error if it was dropped, or if the connection is closed by the application.
        ///
        /// A client that is not split can't receive while it's sending. So it doesn't wait for them and it returns
        /// an error with [`ErrorKind::Closed`] or [`ErrorKind::MaxInflight`]. Nothing is sent and the identifier is
        /// still reserved: connect again, or call [`Receiver::recv`] until the next acknowledgement, and try again.
        ///
        /// The messages are sent in order only if each call completes before the next one.
        ///
        /// A packet bigger than [`Options::max_send_size`] is an error with [`ErrorKind::PacketTooBig`].
        ///
        /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
        /// flag. It's not needed on a new connection: the Client already does it if the Server has the session, and
        /// otherwise it must be a new message.
        fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error>;

        /// Sends a PUBLISH packet, limiting how long it waits before it's added to the buffer.
        ///
        /// After the timeout nothing is sent and the identifier is still reserved. The error is:
        ///
        /// - [`ErrorKind::Closed`] without a connection, or [`ErrorKind::Invalid`] before the first one.
        /// - [`ErrorKind::MaxInflight`] if there are too many in flight.
        /// - A [`TimedOut`](std::io::ErrorKind::TimedOut) one if there is no space.
        ///
        /// With [`Duration::ZERO`] it never waits for them. The timeout is not for writing the packet, that uses
        /// the one of the connection. Otherwise see [`Sender::publish`], a client that is not split never waits
        /// for a connection or an acknowledgement.
        fn publish_timeout(
            &self,
            publish: PublishBuilder<'_>,
            timeout: Duration,
        ) -> Result<(), Error>;

        /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
        fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error>;

        /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
        fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
        where
            for<'f> &'f F: IntoIterator<Item = &'f S>,
            S: Borrow<str>;

        /// Acknowledges the last PUBLISH with QoS 1 or 2 returned by [`Receiver::recv`].
        ///
        /// The Client MUST acknowledge every PUBLISH it receives, even if it doesn't process it
        /// [MQTT-4.5.0-2]. A PUBLISH must be acknowledged before receiving the next packet, so the
        /// acknowledgements are sent in the order the PUBLISH packets were received [MQTT-4.6.0-2]
        /// [MQTT-4.6.0-3].
        ///
        /// Use [`Publish::ack`](mcutt_packets::v3::publish::Publish::ack) to create the acknowledgement.
        /// It's an error if it doesn't match the PUBLISH waiting for one.
        fn ack(&self, ack: PublishAck) -> Result<(), Error>;

        /// Sends a DISCONNECT packet.
        ///
        /// The Network Connection is closed after the packet is sent, and the client can't reconnect.
        ///
        /// If the socket is full, the packets that other threads are still waiting to send can fail with
        /// [`ErrorKind::Closed`].
        ///
        /// If the connection is lost nothing is sent, but to connect again fails with [`ErrorKind::Closed`].
        fn disconnect(&self) -> Result<(), Error>;
    }

    /// Receives packet from the broker.
    pub trait Receiver {
        /// Receives and parses a packet.
        ///
        /// A PUBLISH with QoS 1 or 2 must be acknowledged with [`Sender::ack`] before the next call,
        /// otherwise an error is returned. A duplicate PUBLISH with QoS 2 is acknowledged by the Client
        /// and not returned [MQTT-4.3.3-2]. Neither is an acknowledgement that doesn't match a packet
        /// sent.
        ///
        /// A message is delivered when its PUBACK or PUBREC is returned. The next call confirms that the
        /// application handled it: only then the message is removed from the [`Store`], and the PUBREL is sent
        /// for a PUBREC. See the [states](mcutt_store#states).
        ///
        /// On any other error the Network Connection is closed, and the client can connect again.
        ///
        /// If nothing is received for a whole keep alive after a PINGREQ,
        /// the connection is dead and the error is a [`TimedOut`](std::io::ErrorKind::TimedOut) one.
        ///
        /// It must be called for the Client to send the PINGREQ packets for the keep alive.
        fn recv(&mut self) -> Result<Packet<'_>, Error>;
    }
}
