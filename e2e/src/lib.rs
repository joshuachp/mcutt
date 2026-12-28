//! Shared setup for the end-to-end tests against a real MQTT broker.
//!
//! The broker is started by `scripts/ci/e2e-test.sh`. The address can be changed with the
//! `MCUTT_E2E_BROKER` environment variable, and `MCUTT_E2E_BROKER_TLS` for the one using TLS. Its
//! certificate must be valid for `localhost`, and signed by the authority in the PEM file
//! `MCUTT_E2E_CA`.

#![warn(missing_docs, missing_debug_implementations)]

use std::num::NonZero;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eyre::bail;
use mcutt_packets::mcutt_core::bytes::Error;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::KeepAlive;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::PublishAck;
use mcutt_packets::v3::publish::builder::PublishQos;
use mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::{Options, Tls};

mod proxy;
pub mod sync;
mod tls;
pub mod tokio;

pub use self::proxy::Proxy;
pub use self::tls::{tls, untrusted_tls};

const DEFAULT_BROKER: &str = "127.0.0.1:1883";
const DEFAULT_BROKER_TLS: &str = "127.0.0.1:8883";
/// Timeout to open the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for a whole test, a `recv` blocks until a packet is received.
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_KEEP_ALIVE: u16 = 30;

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

/// Options to connect a test client.
#[derive(Debug, Clone)]
pub struct TestClientBuilder {
    /// Address to connect to, instead of the one of the broker.
    addr: Option<String>,
    tls: Option<Tls>,
    limits: Options,
    client_id: String,
    clean_session: bool,
    keep_alive: u16,
    will: Option<Will>,
}

impl TestClientBuilder {
    /// Returns the options for a client with a unique client id and a clean session.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            addr: None,
            tls: None,
            limits: Options::new(),
            client_id: unique(name),
            clean_session: true,
            keep_alive: DEFAULT_KEEP_ALIVE,
            will: None,
        }
    }

    /// Connects through a proxy.
    #[must_use]
    pub fn proxy(mut self, proxy: &Proxy) -> Self {
        self.addr = Some(proxy.addr());
        self
    }

    /// Returns the address to connect to.
    fn addr(&self) -> String {
        self.addr.clone().unwrap_or_else(|| {
            if self.tls.is_some() {
                broker_tls_addr()
            } else {
                broker_addr()
            }
        })
    }

    /// Uses TLS, see [`tls`].
    #[must_use]
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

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

    /// Sets the limits for the packets.
    #[must_use]
    pub fn limits(mut self, limits: Options) -> Self {
        self.limits = limits;
        self
    }

    /// Returns the CONNECT with the options.
    fn packet(&self) -> eyre::Result<ConnectBuilder<'_>> {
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

        Ok(connect)
    }
}

impl Event {
    /// Returns whether it can be received at any time, and not only as a response to the client.
    fn is_unsolicited(&self) -> bool {
        matches!(self, Event::PubRel(_) | Event::PingResp)
    }

    /// Copies a packet, returning the acknowledgement to send if it's a PUBLISH.
    fn from_packet(packet: &Packet<'_>) -> eyre::Result<(Self, Option<PublishAck>)> {
        let res = match packet {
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

        Ok(res)
    }
}

/// Returns the address of the broker.
fn broker_addr() -> String {
    std::env::var("MCUTT_E2E_BROKER").unwrap_or_else(|_| DEFAULT_BROKER.to_string())
}

/// Returns the address of the broker using TLS.
fn broker_tls_addr() -> String {
    std::env::var("MCUTT_E2E_BROKER_TLS").unwrap_or_else(|_| DEFAULT_BROKER_TLS.to_string())
}

/// Returns the filters for a SUBSCRIBE.
fn subscribe_filters<'a>(filters: &[(&'a str, RequestedQos)]) -> Vec<SubscribeFilter<'a>> {
    filters
        .iter()
        .map(|&(topic, qos)| SubscribeFilter { topic, qos })
        .collect()
}

/// Returns the acknowledgements to wait for after a PUBLISH.
fn expected_acks(qos: PublishQos) -> Vec<Event> {
    match qos {
        PublishQos::AtMostOnce => Vec::new(),
        PublishQos::AtLeastOnce { pkid, .. } => vec![Event::PubAck(pkid)],
        PublishQos::ExactlyOnce { pkid, .. } => vec![Event::PubRec(pkid), Event::PubComp(pkid)],
    }
}

/// Returns the QoS for the first delivery of a PUBLISH, reserving the packet identifier if needed.
fn publish_qos<F>(qos: Qos, reserve: F) -> eyre::Result<PublishQos>
where
    F: FnOnce() -> Result<NonZero<u16>, Error>,
{
    let qos = match qos {
        Qos::AtMostOnce => PublishQos::AtMostOnce,
        Qos::AtLeastOnce => PublishQos::AtLeastOnce {
            pkid: reserve()?,
            dup: false,
        },
        Qos::ExactlyOnce => PublishQos::ExactlyOnce {
            pkid: reserve()?,
            dup: false,
        },
    };

    Ok(qos)
}
