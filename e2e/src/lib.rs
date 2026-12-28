//! Shared setup for the end-to-end tests against a real MQTT broker.
//!
//! The broker is started by `scripts/ci/e2e-test.sh`. The address can be changed with the
//! `MCUTT_E2E_BROKER` environment variable.

#![warn(missing_docs, missing_debug_implementations)]

use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eyre::{OptionExt, WrapErr, bail, ensure};
use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt_sync::mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_sync::mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_sync::{Connection, Receiver, Sender};

const DEFAULT_BROKER: &str = "127.0.0.1:1883";
/// Timeout to open the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for a whole test, a `recv` blocks until a packet is received.
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_KEEP_ALIVE: u16 = 30;

/// Connection type of the sync client.
pub type SyncConnection = Connection<mio::net::TcpStream>;

/// Runs a test in a separate thread, failing if it takes more than 30 seconds.
pub fn timed<F>(f: F) -> eyre::Result<()>
where
    F: FnOnce() -> eyre::Result<()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();

    let handle = std::thread::spawn(move || {
        // The receiver is dropped only after a timeout
        let _ = tx.send(f());
    });

    match rx.recv_timeout(TEST_TIMEOUT) {
        Ok(res) => res,
        Err(RecvTimeoutError::Timeout) => bail!("test timed out after {TEST_TIMEOUT:?}"),
        Err(RecvTimeoutError::Disconnected) => match handle.join() {
            Ok(()) => bail!("the test didn't return a result"),
            Err(payload) => std::panic::resume_unwind(payload),
        },
    }
}

/// Returns a name that is never reused.
///
/// The broker keeps its state between the runs, and the tests can be run in parallel or retried.
fn unique(name: &str) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the system time should be after the unix epoch")
        .as_nanos();
    let pid = std::process::id();
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);

    format!("{name}-{nanos:x}-{pid:x}-{count}")
}

/// Returns a topic used only by the caller.
#[must_use]
pub fn unique_topic(name: &str) -> String {
    format!("mcutt/e2e/{}", unique(name))
}

/// Message received from the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Topic the message was published to.
    pub topic: String,
    /// Content of the message.
    pub payload: Vec<u8>,
    /// QoS the message was delivered with.
    pub qos: Qos,
}

impl Message {
    /// Creates the message expected by a test.
    pub fn new(topic: impl Into<String>, payload: impl Into<Vec<u8>>, qos: Qos) -> Self {
        Self {
            topic: topic.into(),
            payload: payload.into(),
            qos,
        }
    }
}

/// Packet received from the broker, without borrowing from the connection.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// PUBLISH, already acknowledged.
    Message(Message),
    /// PUBACK for a packet identifier.
    PubAck(NonZero<u16>),
    /// PUBREC for a packet identifier, the client responds with the PUBREL.
    PubRec(NonZero<u16>),
    /// PUBREL for a packet identifier, the client responds with the PUBCOMP.
    PubRel(NonZero<u16>),
    /// PUBCOMP for a packet identifier.
    PubComp(NonZero<u16>),
    /// SUBACK with the return code of each filter.
    SubAck(NonZero<u16>, Vec<SubAckCode>),
    /// UNSUBACK for a packet identifier.
    UnsubAck(NonZero<u16>),
    /// PINGRESP.
    PingResp,
}

/// Will of a client.
#[derive(Debug, Clone)]
struct Will {
    topic: String,
    payload: Vec<u8>,
    qos: Qos,
}

/// Options to connect a [`TestClient`].
#[derive(Debug, Clone)]
pub struct TestClientBuilder {
    client_id: String,
    clean_session: bool,
    keep_alive: u16,
    will: Option<Will>,
}

impl TestClientBuilder {
    /// Keeps the session after the client disconnects.
    #[must_use]
    pub fn persistent_session(mut self) -> Self {
        self.clean_session = false;
        self
    }

    /// Sets the keep alive in seconds.
    #[must_use]
    pub fn keep_alive(mut self, seconds: u16) -> Self {
        self.keep_alive = seconds;
        self
    }

    /// Uses an empty client id, so the broker will assign one.
    #[must_use]
    pub fn empty_client_id(mut self) -> Self {
        self.client_id.clear();
        self
    }

    /// Sets the message the broker sends if the client doesn't disconnect cleanly.
    #[must_use]
    pub fn will(mut self, topic: &str, payload: &[u8], qos: Qos) -> Self {
        self.will = Some(Will {
            topic: topic.to_string(),
            payload: payload.to_vec(),
            qos,
        });
        self
    }

    /// Connects to the broker, it can be called many times to reconnect with the same client id.
    pub fn connect(&self) -> eyre::Result<TestClient> {
        let addr = std::env::var("MCUTT_E2E_BROKER").unwrap_or_else(|_| DEFAULT_BROKER.to_string());

        let mut connection = Connection::create(addr.as_str(), CONNECT_TIMEOUT)
            .wrap_err_with(|| format!("couldn't open a connection to the broker {addr}"))?;

        let mut connect = if self.client_id.is_empty() {
            ConnectBuilder::with_empty_client_id()
        } else {
            ConnectBuilder::create(&self.client_id)?
        }
        .keepalive(KeepAlive::from(self.keep_alive));

        if self.clean_session {
            connect = connect.clean_session();
        }

        if let Some(will) = &self.will {
            connect.will(&will.topic, &will.payload, will.qos, false);
        }

        let connack = connection.connect(connect)?.error_for_code()?;

        Ok(TestClient {
            connection,
            session_present: connack.session_present(),
            messages: VecDeque::new(),
        })
    }
}

/// Client connected to the broker.
#[derive(Debug)]
pub struct TestClient {
    connection: SyncConnection,
    session_present: bool,
    /// Messages received while waiting for another packet.
    messages: VecDeque<Message>,
}

impl TestClient {
    /// Returns the options for a client with a unique client id and a clean session.
    #[must_use]
    pub fn builder(name: &str) -> TestClientBuilder {
        TestClientBuilder {
            client_id: unique(name),
            clean_session: true,
            keep_alive: DEFAULT_KEEP_ALIVE,
            will: None,
        }
    }

    /// Connects a client with the default options.
    pub fn connect(name: &str) -> eyre::Result<Self> {
        Self::builder(name).connect()
    }

    /// Returns whether the broker had a session for the client.
    #[must_use]
    pub fn session_present(&self) -> bool {
        self.session_present
    }

    /// Returns the underlying connection, to send a packet without waiting for the response.
    pub fn connection(&mut self) -> &mut SyncConnection {
        &mut self.connection
    }

    /// Receives the next packet, acknowledging it if it's a PUBLISH.
    pub fn recv_event(&mut self) -> eyre::Result<Event> {
        let (event, ack) = match self.connection.recv()? {
            Packet::Publish(publish) => {
                let message = Message::new(publish.topic(), publish.payload(), publish.qos());

                (Event::Message(message), publish.ack())
            }
            Packet::PubAck(ack) => (Event::PubAck(ack.pkid().read()), None),
            Packet::PubRec(rec) => (Event::PubRec(rec.pkid().read()), None),
            Packet::PubRel(rel) => (Event::PubRel(rel.pkid().read()), None),
            Packet::PubComp(comp) => (Event::PubComp(comp.pkid().read()), None),
            Packet::SubAck(ack) => {
                let event = Event::SubAck(ack.pkid().read(), ack.return_codes().to_vec());

                (event, None)
            }
            Packet::UnsubAck(ack) => (Event::UnsubAck(ack.pkid().read()), None),
            Packet::PingResp(_) => (Event::PingResp, None),
            Packet::ConnAck(_) => bail!("CONNACK received on a connected client"),
        };

        if let Some(ack) = ack {
            self.connection.ack(ack)?;
        }

        Ok(event)
    }

    /// Receives the next response, storing the messages for [`TestClient::recv_message`].
    fn recv_response(&mut self) -> eyre::Result<Event> {
        loop {
            match self.recv_event()? {
                Event::Message(message) => self.messages.push_back(message),
                // For a message received before
                Event::PubRel(_) | Event::PingResp => {}
                event => return Ok(event),
            }
        }
    }

    /// Receives the next message.
    pub fn recv_message(&mut self) -> eyre::Result<Message> {
        if let Some(message) = self.messages.pop_front() {
            return Ok(message);
        }

        loop {
            match self.recv_event()? {
                Event::Message(message) => return Ok(message),
                Event::PubRel(_) | Event::PingResp => {}
                event => bail!("expected a message, received {event:?}"),
            }
        }
    }

    /// Subscribes to the filters, returning the codes of the SUBACK.
    pub fn subscribe(&mut self, filters: &[(&str, RequestedQos)]) -> eyre::Result<Vec<SubAckCode>> {
        let filters: Vec<_> = filters
            .iter()
            .map(|&(topic, qos)| SubscribeFilter { topic, qos })
            .collect();

        let pkid = self.connection.subscribe(SubscribeBuilder::new(&filters))?;

        match self.recv_response()? {
            Event::SubAck(id, codes) if id == pkid => Ok(codes),
            event => bail!("expected the SUBACK for {pkid}, received {event:?}"),
        }
    }

    /// Unsubscribes from a filter, waiting for the UNSUBACK.
    pub fn unsubscribe(&mut self, topic: &str) -> eyre::Result<()> {
        let pkid = self
            .connection
            .unsubscribe(UnsubscribeBuilder::with_topic(topic))?;

        let event = self.recv_response()?;
        ensure!(
            event == Event::UnsubAck(pkid),
            "expected the UNSUBACK for {pkid}, received {event:?}"
        );

        Ok(())
    }

    /// Publishes a message, waiting for all the acknowledgements of the QoS.
    pub fn publish(&mut self, topic: &str, payload: &[u8], qos: Qos) -> eyre::Result<()> {
        self.publish_packet(PublishBuilder::new(topic, payload), qos)
    }

    /// Publishes a retained message, an empty payload removes it from the broker.
    pub fn publish_retained(&mut self, topic: &str, payload: &[u8], qos: Qos) -> eyre::Result<()> {
        self.publish_packet(PublishBuilder::new(topic, payload).retain(), qos)
    }

    fn publish_packet(&mut self, publish: PublishBuilder<'_>, qos: Qos) -> eyre::Result<()> {
        let publish_qos = match qos {
            Qos::AtMostOnce => PublishQos::AtMostOnce,
            Qos::AtLeastOnce => PublishQos::AtLeastOnce { dup: false },
            Qos::ExactlyOnce => PublishQos::ExactlyOnce { dup: false },
        };

        let pkid = self.connection.publish(publish.qos(publish_qos))?;

        if qos == Qos::AtMostOnce {
            ensure!(pkid.is_none(), "packet identifier for a QoS 0 PUBLISH");

            return Ok(());
        }

        let pkid = pkid.ok_or_eyre("missing packet identifier for the PUBLISH")?;

        let expected: &[Event] = if qos == Qos::AtLeastOnce {
            &[Event::PubAck(pkid)]
        } else {
            &[Event::PubRec(pkid), Event::PubComp(pkid)]
        };

        for exp in expected {
            let event = self.recv_response()?;
            ensure!(event == *exp, "expected {exp:?}, received {event:?}");
        }

        Ok(())
    }

    /// Sends the DISCONNECT and closes the connection.
    pub fn disconnect(self) -> eyre::Result<()> {
        self.connection.disconnect()?;

        Ok(())
    }

    /// Closes the connection without sending the DISCONNECT.
    pub fn abort(self) {
        drop(self);
    }
}
