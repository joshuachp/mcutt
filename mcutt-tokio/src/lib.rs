//! Async client implementation using the [`tokio`] [`TcpStream`].
//!
//! The [`Connection`] can be used from a single task, or [split](Connection::split) to send and
//! receive from different ones.
//!
//! No task is spawned by the client: the packets are read, and the PINGREQ for the keep alive are
//! sent, only while [`Receiver::recv`] is polled.
//!
//! The runtime must have both the I/O and time drivers enabled.

#![warn(missing_docs, missing_debug_implementations)]

use std::borrow::Borrow;
use std::future::Future;
use std::num::NonZero;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::watch;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tracing::{debug, info, instrument, trace};

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::connect::{Connect, KeepAlive};
use mcutt_packets::v3::disconnect::Disconnect;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::PublishAck;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::subscribe::Subscribe;
use mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::frame::{Frame, FrameBuffer};
use mcutt_session::{State, closed_error, ping_interval};
use mcutt_store::{MemoryStore, Store};

use self::shared::{CloseGuard, Output, Shared};

pub use mcutt_core;
pub use mcutt_packets;
pub use mcutt_session::Options;
pub use mcutt_store;

mod shared;

/// Bytes of the responses waiting to be written over which no other packet is read.
///
/// It limits the responses stored for a Server that sends packets, but doesn't read them. It can be
/// exceeded by the responses to the packets that are already in the read buffer.
const MAX_RESPONSES: usize = 64 * 1024;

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
/// The packets not acknowledged are kept in the [`Store`]. Without a clean session, they are sent
/// again automatically on the next connection created with the same store, see
/// [`Connection::create_with_store`].
///
/// # Acknowledgements
///
/// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
/// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
///
/// # Cancel safety
///
/// If one of the futures is dropped before it completes, the packet could be sent or not. For a
/// PUBLISH with QoS 1 or 2, calling [`Sender::publish`] again with the same packet identifier
/// without the DUP flag sends it only if it was not, otherwise it's an error. It's
/// never sent partially: the bytes left are written by the next packet sent or by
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
    /// [`Sender::reserve_pkid`]. It's still reserved if the packet is invalid. With an I/O error the
    /// packet could have been sent, so it's kept in the [`Store`].
    ///
    /// If there are already [`Options::max_inflight`] PUBLISH with QoS 1 or 2 not acknowledged, the
    /// [`WriterHalf`] waits for the next PUBACK or PUBCOMP, in the order of the calls. If
    /// many can be sent at the same time, the order is guaranteed only for the ones of the same task. They are
    /// received by [`Receiver::recv`], so it must be called from another task, or polled concurrently. It's an error if the
    /// [`ReaderHalf`] is dropped, or if the connection is closed.
    ///
    /// The [`Connection`] can't receive while it's sending, so it doesn't wait and returns an error
    /// with [`ErrorKind::MaxInflight`]. Nothing is sent and the identifier is still reserved: call
    /// [`Receiver::recv`] until the next acknowledgement and try again.
    ///
    /// A packet bigger than [`Options::max_send_size`] is an error with [`ErrorKind::PacketTooBig`].
    ///
    /// A PUBLISH that was not acknowledged can be sent again, with the same identifier and the DUP
    /// flag. It's not needed on a new connection, since the Client already does it.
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
    /// Use [`Publish::ack`](mcutt_packets::v3::publish::Publish::ack) to create the acknowledgement. It's an error if it doesn't match the
    /// PUBLISH waiting for one.
    ///
    /// If the future is dropped, [`Receiver::recv`] returns an error only if the acknowledgement
    /// still has to be sent.
    fn ack(&self, ack: PublishAck) -> impl Future<Output = Result<(), Error>> + Send;

    /// Sends a DISCONNECT packet.
    ///
    /// The Network Connection is closed after the packet is sent, or if the future is dropped
    /// while sending it.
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
    /// On any other error the Network Connection is closed.
    ///
    /// It must be polled for the Client to send the PINGREQ packets for the keep alive.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe. If the future is dropped before it completes, no packet is lost
    /// and the next call continues to read from the same point.
    fn recv(&mut self) -> impl Future<Output = Result<Packet<'_>, Error>> + Send;
}

/// The MQTT connection, for both reading and writing.
///
/// The Network Connection is closed when it's dropped.
///
/// The [`Store`] keeps the packets sent until they are acknowledged.
#[derive(Debug)]
pub struct Connection<T = MemoryStore> {
    reader: ReaderHalf<T>,
    writer: WriterHalf<T>,
}

impl Connection {
    /// Creates a new connection from a socket, with an empty [`MemoryStore`].
    ///
    /// It uses the default [`Options`]: at most 64 PUBLISH with QoS 1 or 2 in flight, and 256 KiB for
    /// each packet sent or received. Use [`Connection::create_with_options`] to change them.
    ///
    /// The timeout is for each one of the addresses, they are tried in order until one succeeds.
    pub async fn create(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self, Error> {
        Self::create_with_store(addr, timeout, MemoryStore::new()).await
    }
}

impl<T> Connection<T>
where
    T: Store + Send,
{
    /// Creates a new connection from a socket, with the packets sent on the previous ones.
    ///
    /// The PUBLISH and PUBREL packets not acknowledged are sent again after [`Connection::connect`],
    /// with the same identifiers and before any other packet [MQTT-4.4.0-1]. Their acknowledgements
    /// are returned by [`Receiver::recv`]. Use [`Store::unacked`] and [`Store::get`] before this
    /// call to know which ones they are, for example after the application restarts.
    ///
    /// The packets are discarded when connecting with a clean session, or if the previous
    /// connection had one [MQTT-3.1.2-6]. The client id must be the same of the previous connection.
    ///
    /// It uses the default [`Options`], see [`Connection::create`].
    ///
    /// The timeout is for each one of the addresses, they are tried in order until one succeeds.
    pub async fn create_with_store(
        addr: impl ToSocketAddrs,
        timeout: Duration,
        store: T,
    ) -> Result<Self, Error> {
        Self::create_with_options(addr, timeout, store, Options::new()).await
    }

    /// Creates a new connection from a socket, with the packets sent on the previous ones and the
    /// limits for the packets.
    ///
    /// See [`Connection::create_with_store`]. It's an error if [`Options::max_receive_size`] is too
    /// small for the header of a packet.
    pub async fn create_with_options(
        addr: impl ToSocketAddrs,
        timeout: Duration,
        store: T,
        options: Options,
    ) -> Result<Self, Error> {
        let buf = FrameBuffer::with_capacity(options.get_max_receive_size())
            .ok_or(Error::new(ErrorKind::Invalid, "max receive size"))?;

        let addrs = tokio::net::lookup_host(addr)
            .await
            .map_err(|error| Error::from_io(&error, "while resolving the address"))?;

        let mut last_error = Error::new(ErrorKind::Invalid, "socket addrs");

        for addr in addrs {
            let res = match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
                Ok(res) => res,
                Err(elapsed) => Err(elapsed.into()),
            };

            match res.and_then(|stream| stream.set_nodelay(true).map(|()| stream)) {
                Ok(stream) => return Ok(Self::new(stream, buf, store, options)),
                Err(error) => {
                    debug!(%addr, %error, "couldn't connect to the address");

                    last_error = Error::from_io(&error, "while opening socket");
                }
            }
        }

        Err(last_error)
    }

    fn new(stream: TcpStream, buf: FrameBuffer, store: T, options: Options) -> Self {
        let (alive, rx) = watch::channel(());
        let shared = Arc::new(Shared::new(stream, store, options, rx));

        Self {
            reader: ReaderHalf {
                buf,
                keep_alive: None,
                over_limit: 0,
                _alive: alive,
                shared: Arc::clone(&shared),
            },
            writer: WriterHalf { shared },
        }
    }

    /// Sends a [`Connect`] packet and waits for the Server's [`ConnAck`].
    ///
    /// The connection is closed if the CONNACK is invalid or the Server refused the connection.
    ///
    /// The packets sent again from the [`Store`] are written by the next calls to
    /// [`Receiver::recv`], or before the next packet sent.
    ///
    /// # Cancel safety
    ///
    /// This method is not cancel safe, the connection is closed if the future is dropped before it
    /// completes.
    #[instrument(skip_all)]
    pub async fn connect(&mut self, connect: ConnectBuilder<'_>) -> Result<ConnAck, Error> {
        let shared = &self.writer.shared;

        if shared.state() != State::Init {
            return Err(Error::new(ErrorKind::Invalid, "CONNECT already sent"));
        }

        trace!("sending CONNECT packet");

        {
            let mut output = shared.output()?;

            output.session.check_session(&connect)?;
            shared.options.check_send_size::<Connect, _>(&connect)?;
            output.queue.push::<Connect, _>(&connect)?;
        }

        // Closes the connection for every return, except when it's accepted
        let guard = CloseGuard::new(shared);

        shared.drain().await?;

        trace!("waiting for CONNACK packet");

        self.reader.read_frame().await?;

        let connack = *ConnAck::consume(self.reader.buf.packet()?)?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            return Ok(connack);
        }

        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        self.reader.set_keep_alive(connect.get_keepalive());

        // Starts to send again the packets of the previous connection, without waiting for all of them
        let inflight = shared.push(|output| output.session.connected(&connect, &connack))?;
        self.reader.over_limit = inflight - shared.inflight.forget_permits(inflight);

        guard.disarm();
        shared.set_connected();

        Ok(connack)
    }

    /// Splits the connection to send and receive from different tasks.
    ///
    /// The [`WriterHalf`] can be cloned. The Network Connection is closed when all the halves are
    /// dropped, or by [`Sender::disconnect`].
    ///
    /// It should be called after [`Connection::connect`], since no packet can be sent before it.
    #[must_use]
    pub fn split(self) -> (ReaderHalf<T>, WriterHalf<T>) {
        (self.reader, self.writer)
    }

    /// Closes the connection, returning the store with the packets not acknowledged.
    ///
    /// Pass it to [`Connection::create_with_store`] to continue the session on a new connection.
    ///
    /// The DISCONNECT is not sent, call [`Sender::disconnect`] before it if needed.
    #[must_use]
    pub fn into_store(self) -> T {
        let Self { reader, writer } = self;
        drop(reader);

        writer
            .into_store()
            .expect("the state is shared only between the two halves")
    }
}

impl<T> Sender for Connection<T>
where
    T: Store + Send,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.writer.reserve_pkid()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.writer.release_pkid(pkid)
    }

    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        // The reader is borrowed too, so no acknowledgement can be received while waiting
        self.writer.shared.publish(&publish).await
    }

    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        self.writer.subscribe(filters).await
    }

    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        F: Send,
        S: Borrow<str>,
    {
        self.writer.unsubscribe(filters).await
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.writer.ack(ack).await
    }

    async fn disconnect(&self) -> Result<(), Error> {
        self.writer.disconnect().await
    }
}

impl<T> Receiver for Connection<T>
where
    T: Store + Send,
{
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader.recv().await
    }
}

/// Writer half of an MQTT connection.
///
/// It can be cloned to send packets from many tasks.
#[derive(Debug)]
pub struct WriterHalf<T = MemoryStore> {
    shared: Arc<Shared<T>>,
}

impl<T> WriterHalf<T>
where
    T: Store,
{
    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Connection::into_store`].
    #[must_use]
    pub fn into_store(self) -> Option<T> {
        Arc::into_inner(self.shared).map(Shared::into_store)
    }
}

impl<T> Clone for WriterHalf<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Sender for WriterHalf<T>
where
    T: Store + Send,
{
    fn reserve_pkid(&self) -> Result<NonZero<u16>, Error> {
        self.shared.output()?.session.reserve()
    }

    fn release_pkid(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.shared.output()?.session.release(pkid)
    }

    /// Sends a PUBLISH packet
    #[instrument(skip_all, fields(payload_bytes = publish.payload_len()))]
    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<(), Error> {
        self.shared.publish_wait(&publish).await
    }

    /// Subscribes to one or more topic
    #[instrument(skip(self))]
    async fn subscribe(&self, filters: &[SubscribeFilter<'_>]) -> Result<NonZero<u16>, Error> {
        let pkid = self
            .shared
            .send(|Output { queue, session, .. }| {
                session.subscribe(|pkid| {
                    let packet = SubscribeBuilder::new(pkid, filters);
                    self.shared
                        .options
                        .check_send_size::<Subscribe, _>(&packet)?;

                    queue.push::<Subscribe, _>(&packet)
                })
            })
            .await?;

        debug!(pkid, "SUBSCRIBE packet sent");

        Ok(pkid)
    }

    /// Unsubscribe to one or more topics
    #[instrument(skip_all)]
    async fn unsubscribe<F, S>(&self, filters: F) -> Result<NonZero<u16>, Error>
    where
        for<'f> &'f F: IntoIterator<Item = &'f S>,
        F: Send,
        S: Borrow<str>,
    {
        let pkid = self
            .shared
            .send(|Output { queue, session, .. }| {
                session.unsubscribe(|pkid| {
                    let packet = UnsubscribeBuilder::new(pkid, filters);
                    self.shared
                        .options
                        .check_send_size::<Unsubscribe, _>(&packet)?;

                    queue.push::<Unsubscribe, _>(&packet)
                })
            })
            .await?;

        debug!(pkid, "UNSUBSCRIBE packet sent");

        Ok(pkid)
    }

    /// Acknowledges the last PUBLISH received.
    #[instrument(skip(self))]
    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.shared
            .send(|output| {
                let queue = &mut output.queue;

                output
                    .session
                    .ack(ack, || queue.push::<PublishAck, _>(&ack))
            })
            .await?;

        debug!(%ack, "PUBLISH acknowledged");

        Ok(())
    }

    /// Sends the DISCONNECT and closes the Network Connection [MQTT-3.14.4-1].
    #[instrument(skip_all)]
    async fn disconnect(&self) -> Result<(), Error> {
        let _sending = self.shared.start_send().await?;

        self.shared.commit(|output| {
            output.queue.push::<Disconnect, _>(&())?;
            // No other packet can be sent after a DISCONNECT [MQTT-3.14.4-2]
            output.queue.finish();

            Ok(())
        })?;

        let _guard = CloseGuard::new(&self.shared);

        self.shared.drain().await
    }
}

/// Reader half of an MQTT connection.
#[derive(Debug)]
pub struct ReaderHalf<T = MemoryStore> {
    buf: FrameBuffer,
    /// Timer for the PINGREQ, see [`ping_interval`].
    keep_alive: Option<Interval>,
    /// PUBLISH in flight over [`Options::max_inflight`], they were sent again after connecting.
    over_limit: usize,
    /// Dropped with the reader, to stop the PUBLISH waiting for an acknowledgement.
    _alive: watch::Sender<()>,
    shared: Arc<Shared<T>>,
}

/// Reason the reader was woken up.
enum Event {
    Tick,
    Writable(std::io::Result<()>),
    Readable(std::io::Result<()>),
}

impl<T> ReaderHalf<T>
where
    T: Store,
{
    /// Returns the store with the packets not acknowledged, if it's the last half.
    ///
    /// Otherwise the half is dropped and it returns [`None`]. See [`Connection::into_store`].
    #[must_use]
    pub fn into_store(self) -> Option<T> {
        Arc::into_inner(self.shared).map(Shared::into_store)
    }

    /// Starts the keep alive timer.
    fn set_keep_alive(&mut self, keep_alive: KeepAlive) {
        self.keep_alive = ping_interval(keep_alive).map(|period| {
            let mut interval = tokio::time::interval_at(Instant::now() + period, period);
            // Only one PINGREQ is needed if the application didn't call `recv` for a while
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

            interval
        });
    }

    /// Reads until the packet in the buffer is complete.
    ///
    /// It's cancel safe, there is no await between reading some bytes and storing them, or after the
    /// packet is complete. It never
    /// waits only for the socket to be writable, since the Server could be waiting for the Client to
    /// read.
    async fn read_frame(&mut self) -> Result<(), Error> {
        // The next packet could already be in the buffer, and the loop would never check the timer
        if ticked(&mut self.keep_alive).await {
            self.shared.push(|output| output.ping())?;
        }

        while self.buf.unfilled()?.is_some() {
            let (unwritten, responses) = {
                let output = self.shared.output()?;

                (output.queue.unwritten(), output.queue.responses())
            };

            // The timer is checked before the socket, so the ping is sent even if there is always
            // data to read
            let event = tokio::select! {
                biased;

                () = self.shared.closed() => return Err(closed_error()),
                () = tick(&mut self.keep_alive) => Event::Tick,
                res = self.shared.stream().writable(), if unwritten > 0 => Event::Writable(res),
                res = self.shared.stream().readable(), if responses < MAX_RESPONSES => {
                    Event::Readable(res)
                }
            };

            match event {
                Event::Tick => self.shared.push(|output| output.ping())?,
                Event::Writable(res) => {
                    res.map_err(|error| Error::from_io(&error, "while waiting to write"))?;

                    self.shared.try_write()?;
                }
                Event::Readable(res) => {
                    res.map_err(|error| Error::from_io(&error, "while waiting to read"))?;

                    self.try_read()?;
                }
            }
        }

        Ok(())
    }

    /// Reads the bytes available for the current packet, without waiting.
    fn try_read(&mut self) -> Result<(), Error> {
        while let Some(space) = self.buf.unfilled()? {
            match self.shared.stream().try_read(space) {
                Ok(0) => {
                    return Err(Error::new(
                        ErrorKind::StdIo(std::io::ErrorKind::UnexpectedEof),
                        "while reading",
                    ));
                }
                Ok(read) => self.buf.advance(read),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::from_io(&error, "while reading")),
            }
        }

        Ok(())
    }

    /// Reads the next packet to deliver, handling the ones that are not.
    ///
    /// The packet is left in the read buffer.
    async fn read_next(&mut self) -> Result<(), Error> {
        loop {
            // The one delivered by the last call, it does nothing if the call was dropped while reading
            self.buf.consume();

            self.read_frame().await?;

            // Nothing is awaited while the packet is complete, so it's handled only once
            let bytes = match self.buf.frame() {
                Frame::Packet(bytes) => bytes,
                Frame::Skipped(publish) => {
                    self.shared.push(|output| {
                        let response = output.session.skip(&publish)?;

                        output.respond(response)
                    })?;

                    continue;
                }
            };

            let packet = Packet::consume(bytes)?;

            let handled = self.shared.push(|output| {
                let handled = output.session.handle(&packet)?;

                output.respond(handled.response).map(|()| handled)
            })?;

            if handled.freed {
                if self.over_limit > 0 {
                    self.over_limit -= 1;
                } else {
                    self.shared.inflight.add_permits(1);
                }
            }

            if handled.deliver {
                return Ok(());
            }
        }
    }
}

/// Returns whether the timer ticked, it never waits.
async fn ticked(interval: &mut Option<Interval>) -> bool {
    std::future::poll_fn(|cx| {
        Poll::Ready(
            interval
                .as_mut()
                .is_some_and(|interval| interval.poll_tick(cx).is_ready()),
        )
    })
    .await
}

/// Waits for the next tick, forever if the keep alive is disabled.
async fn tick(interval: &mut Option<Interval>) {
    match interval {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending().await,
    }
}

impl<T> Receiver for ReaderHalf<T>
where
    T: Store + Send,
{
    /// Receives from the socket.
    #[instrument(skip(self))]
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.shared.state().ensure_connected()?;
        self.shared.output()?.session.start_recv()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next().await;
        self.shared.close_on_err(res)?;

        let pkt = Packet::consume(self.buf.packet()?)?;

        info!(%pkt, "packet received");

        Ok(pkt)
    }
}
