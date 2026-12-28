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
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tracing::{debug, info, instrument, trace};

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::connect::{Connect, KeepAlive};
use mcutt_packets::v3::disconnect::Disconnect;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::publish::{Publish, PublishAck};
use mcutt_packets::v3::subscribe::Subscribe;
use mcutt_packets::v3::subscribe::builder::SubscribeBuilder;
use mcutt_packets::v3::unsubscribe::Unsubscribe;
use mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_session::frame::FrameBuffer;
use mcutt_session::{Inflight, State, closed_error, ping_interval};

use self::shared::{CloseGuard, Shared};

pub use mcutt_core;
pub use mcutt_packets;

mod shared;

/// Bytes of the responses waiting to be written over which no other packet is read.
///
/// It limits the responses stored for a Server that sends packets, but doesn't read them. It can be
/// exceeded by the responses to the packets that are already in the read buffer.
const MAX_RESPONSES: usize = 64 * 1024;

/// Sends packet to the broker.
///
/// The packet identifiers of PUBLISH with QoS 1 and 2, SUBSCRIBE and UNSUBSCRIBE are assigned
/// when the packet is sent, and stay in use until the Server acknowledges the packet.
///
/// The Client sends the PUBREL for a PUBREC it receives, and the PUBCOMP for a PUBREL. Only a
/// PUBLISH received from the Server is acknowledged by the application, with [`Sender::ack`].
///
/// # Cancel safety
///
/// If one of the futures is dropped before it completes, the packet could be sent or not. It's
/// never sent partially: the bytes left are written by the next packet sent or by
/// [`Receiver::recv`]. A `recv` that was already waiting writes them when it's woken up, for example
/// by the keep alive. Dropping [`Sender::disconnect`] can also close the connection.
pub trait Sender {
    /// Sends a PUBLISH packet.
    ///
    /// Returns the packet identifier assigned to a PUBLISH with QoS 1 or 2. It replaces any
    /// identifier set on the builder.
    fn publish(
        &self,
        publish: PublishBuilder<'_>,
    ) -> impl Future<Output = Result<Option<NonZero<u16>>, Error>> + Send;

    /// Sends a SUBSCRIBE packet, returning the packet identifier assigned to it.
    ///
    /// It replaces any identifier set on the builder.
    fn subscribe(
        &self,
        subscribe: SubscribeBuilder<'_>,
    ) -> impl Future<Output = Result<NonZero<u16>, Error>> + Send;

    /// Sends an UNSUBSCRIBE packet, returning the packet identifier assigned to it.
    ///
    /// It replaces any identifier set on the builder.
    fn unsubscribe<T, S>(
        &self,
        unsubscribe: UnsubscribeBuilder<T>,
    ) -> impl Future<Output = Result<NonZero<u16>, Error>> + Send
    where
        for<'t> &'t T: IntoIterator<Item = &'t S>,
        T: Send,
        S: Borrow<str>;

    /// Acknowledges the last PUBLISH with QoS 1 or 2 returned by [`Receiver::recv`].
    ///
    /// The Client MUST acknowledge every PUBLISH it receives, even if it doesn't process it
    /// [MQTT-4.5.0-2]. A PUBLISH must be acknowledged before receiving the next packet, so the
    /// acknowledgements are sent in the order the PUBLISH packets were received [MQTT-4.6.0-2]
    /// [MQTT-4.6.0-3].
    ///
    /// Use [`Publish::ack`] to create the acknowledgement. It's an error if it doesn't match the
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
    /// and not returned [MQTT-4.3.3-2].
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
#[derive(Debug)]
pub struct Connection {
    reader: ReaderHalf,
    writer: WriterHalf,
}

impl Connection {
    /// Creates a new connection from a socket.
    ///
    /// The timeout is for each one of the addresses, they are tried in order until one succeeds.
    pub async fn create(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self, Error> {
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
                Ok(stream) => return Ok(Self::new(stream)),
                Err(error) => {
                    debug!(%addr, %error, "couldn't connect to the address");

                    last_error = Error::from_io(&error, "while opening socket");
                }
            }
        }

        Err(last_error)
    }

    fn new(stream: TcpStream) -> Self {
        let shared = Arc::new(Shared::new(stream));

        Self {
            reader: ReaderHalf::new(Arc::clone(&shared)),
            writer: WriterHalf { shared },
        }
    }

    /// Sends a [`Connect`] packet and waits for the Server's [`ConnAck`].
    ///
    /// The connection is closed if the CONNACK is invalid or the Server refused the connection.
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

        shared.output()?.queue.push::<Connect, _>(&connect)?;

        // Closes the connection for every return, except when it's accepted
        let guard = CloseGuard::new(shared);

        shared.drain().await?;

        trace!("waiting for CONNACK packet");

        self.reader.read_frame().await?;

        let connack = *ConnAck::consume(self.reader.buf.frame())?;

        trace!("CONNACK received");

        if !connack.return_code().is_accepted() {
            // The Server will close the connection [MQTT-3.2.2-5]
            return Ok(connack);
        }

        // Send the PINGREQ in time for the keep alive [MQTT-3.1.2-23]
        self.reader.set_keep_alive(connect.get_keepalive());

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
    pub fn split(self) -> (ReaderHalf, WriterHalf) {
        (self.reader, self.writer)
    }
}

impl Sender for Connection {
    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<Option<NonZero<u16>>, Error> {
        self.writer.publish(publish).await
    }

    async fn subscribe(&self, subscribe: SubscribeBuilder<'_>) -> Result<NonZero<u16>, Error> {
        self.writer.subscribe(subscribe).await
    }

    async fn unsubscribe<T, S>(
        &self,
        unsubscribe: UnsubscribeBuilder<T>,
    ) -> Result<NonZero<u16>, Error>
    where
        for<'t> &'t T: IntoIterator<Item = &'t S>,
        T: Send,
        S: Borrow<str>,
    {
        self.writer.unsubscribe(unsubscribe).await
    }

    async fn ack(&self, ack: PublishAck) -> Result<(), Error> {
        self.writer.ack(ack).await
    }

    async fn disconnect(&self) -> Result<(), Error> {
        self.writer.disconnect().await
    }
}

impl Receiver for Connection {
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.reader.recv().await
    }
}

/// Writer half of an MQTT connection.
///
/// It can be cloned to send packets from many tasks.
#[derive(Debug, Clone)]
pub struct WriterHalf {
    shared: Arc<Shared>,
}

impl Sender for WriterHalf {
    /// Sends a PUBLISH packet
    #[instrument(skip_all, fields(payload_bytes = publish.payload_len()))]
    async fn publish(&self, publish: PublishBuilder<'_>) -> Result<Option<NonZero<u16>>, Error> {
        let inflight = Inflight::for_publish(publish.qos_level());

        let pkid = self
            .shared
            .send(|output| {
                let Some(inflight) = inflight else {
                    return output.queue.push::<Publish, _>(&publish).map(|()| None);
                };

                output
                    .push_inflight(inflight, |queue, pkid| {
                        queue.push::<Publish, _>(&publish.pkid(pkid))
                    })
                    .map(Some)
            })
            .await?;

        debug!(pkid, "PUBLISH packet sent");

        Ok(pkid)
    }

    /// Subscribes to one or more topic
    #[instrument(skip(self))]
    async fn subscribe(&self, subscribe: SubscribeBuilder<'_>) -> Result<NonZero<u16>, Error> {
        let pkid = self
            .shared
            .send(|output| {
                output.push_inflight(Inflight::SubAck, |queue, pkid| {
                    queue.push::<Subscribe, _>(&subscribe.pkid(pkid))
                })
            })
            .await?;

        debug!(pkid, "SUBSCRIBE packet sent");

        Ok(pkid)
    }

    /// Unsubscribe to one or more topics
    #[instrument(skip_all)]
    async fn unsubscribe<T, S>(
        &self,
        unsubscribe: UnsubscribeBuilder<T>,
    ) -> Result<NonZero<u16>, Error>
    where
        for<'t> &'t T: IntoIterator<Item = &'t S>,
        T: Send,
        S: Borrow<str>,
    {
        let pkid = self
            .shared
            .send(|output| {
                output.push_inflight(Inflight::UnsubAck, |queue, pkid| {
                    queue.push::<Unsubscribe, _>(&unsubscribe.pkid(pkid))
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
pub struct ReaderHalf {
    buf: FrameBuffer,
    /// Timer for the PINGREQ, see [`ping_interval`].
    keep_alive: Option<Interval>,
    shared: Arc<Shared>,
}

/// Reason the reader was woken up.
enum Event {
    Tick,
    Writable(std::io::Result<()>),
    Readable(std::io::Result<()>),
}

impl ReaderHalf {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            buf: FrameBuffer::default(),
            keep_alive: None,
            shared,
        }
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

    /// Reads the next packet to deliver, skipping duplicate PUBLISH packets with QoS 2.
    ///
    /// The packet is left in the read buffer.
    async fn read_next(&mut self) -> Result<(), Error> {
        loop {
            // The one delivered by the last call, it does nothing if the call was dropped while reading
            self.buf.consume();

            self.read_frame().await?;

            // Nothing is awaited while the packet is complete, so it's handled only once
            let frame = self.buf.frame();

            let duplicate = self.shared.push(|output| {
                let response = output.session.duplicate(frame)?;

                output.respond(response).map(|()| response.is_some())
            })?;

            if !duplicate {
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

impl Receiver for ReaderHalf {
    /// Receives from the socket.
    #[instrument(skip(self))]
    async fn recv(&mut self) -> Result<Packet<'_>, Error> {
        self.shared.state().ensure_connected()?;
        self.shared.output()?.session.ensure_acked()?;

        // Malformed packets, protocol violations and transient errors MUST close the Network
        // Connection [MQTT-4.8.0-1] [MQTT-4.8.0-2]
        let res = self.read_next().await;
        self.shared.close_on_err(res)?;

        let res = Packet::consume(self.buf.frame()).and_then(|pkt| {
            self.shared
                .push(|output| {
                    let response = output.session.handle(&pkt)?;

                    output.respond(response)
                })
                .map(|()| pkt)
        });
        let pkt = self.shared.close_on_err(res)?;

        info!(%pkt, "packet received");

        Ok(pkt)
    }
}
