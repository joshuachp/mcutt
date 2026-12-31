//! Sends and receives from two tasks, using all the QoS, a will and the authentication.
//!
//! Start the broker of the repository with `./scripts/ci/start-broker.sh`, since it has the user of
//! this example. Then run it more than once, also together with the `sync-full` example: each
//! instance receives the messages of the other ones.
//!
//! ```sh
//! cargo run -p mcutt --features tokio --example tokio-full -- [--count <N>] [client id]
//! ```
//!
//! The client id must be different for each instance, by default it has the process id.
//!
//! Press Enter to disconnect, or use `--count` to do it after sending some messages. With Ctrl-C the
//! connection is closed without a DISCONNECT, so it's the broker that tells the other instances, by
//! publishing the will.

use std::collections::{HashMap, VecDeque};
use std::num::NonZero;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use color_eyre::eyre::ensure;
use mcutt::mcutt_core::bytes::{Error, ErrorKind};
use mcutt::mcutt_packets::v3::Qos;
use mcutt::mcutt_packets::v3::connect::KeepAlive;
use mcutt::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt::mcutt_packets::v3::packet::Packet;
use mcutt::mcutt_packets::v3::publish::Publish;
use mcutt::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt::mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt::mcutt_tokio::{
    Backoff, BrokerUrl, Client, MemoryStore, ReaderHalf, Receiver, Sender, WriterHalf,
};
use tokio::sync::oneshot;
use tracing::level_filters::LevelFilter;
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const BROKER: &str = "mqtt://127.0.0.1";
const KEEP_ALIVE: Duration = Duration::from_secs(10);

// The user is in assets/broker/config/pwfile. Without TLS the password is sent in clear.
const USERNAME: &str = "mcutt";
const PASSWORD: &str = "mcutt-example";

/// Each client publishes to `mcutt/example/<client id>/messages` and `mcutt/example/<client id>/status`.
const TOPIC_PREFIX: &str = "mcutt/example/";
const ALL_MESSAGES: &str = "mcutt/example/+/messages";
const ALL_STATUS: &str = "mcutt/example/+/status";

const ONLINE: &[u8] = b"online";
const OFFLINE: &[u8] = b"offline";

/// Exchanges messages with the other instances.
#[derive(Debug, Parser)]
struct Args {
    /// Client id, different for each instance. By default it has the process id
    client_id: Option<String>,
    /// Number of messages to send before exiting, by default it waits for Enter
    #[arg(short = 'n', long)]
    count: Option<NonZero<u64>>,
}

/// Messages that the broker could still not have.
#[derive(Debug, Default)]
struct Messages {
    /// Their number, while they are waiting for the PUBACK or PUBREC.
    sent: HashMap<NonZero<u16>, u64>,
    /// The ones to send again, since the broker lost the session.
    lost: VecDeque<u64>,
}

impl Messages {
    /// Associates a message to the identifier, before it's sent.
    fn insert(&mut self, pkid: NonZero<u16>, message: u64) {
        // The identifier could be reserved again only since the client discarded the old message
        if let Some(old) = self.sent.insert(pkid, message) {
            self.lost.push_back(old);
        }
    }

    /// The client discarded all the messages, and it's not known if the broker received them.
    ///
    /// One that is still waiting to be sent is also here, so it could be received twice.
    fn session_lost(&mut self) {
        let mut lost: Vec<_> = self.sent.drain().map(|(_, message)| message).collect();
        lost.sort_unstable();
        self.lost.extend(lost);
    }

    fn len(&self) -> usize {
        self.sent.len() + self.lost.len()
    }
}

type Unacked = Mutex<Messages>;

fn status_topic(client_id: &str) -> String {
    format!("{TOPIC_PREFIX}{client_id}/status")
}

/// Logs a message of another client.
fn handle_publish(client_id: &str, publish: &Publish<'_>) {
    let Some((from, kind)) = publish
        .topic()
        .strip_prefix(TOPIC_PREFIX)
        .and_then(|topic| topic.split_once('/'))
    else {
        return;
    };

    // The broker also sends back the messages of this client
    if from == client_id {
        return;
    }

    match (kind, publish.payload()) {
        ("status", OFFLINE) => info!(from, "client offline"),
        ("status", ONLINE) => info!(from, "client online"),
        (_, payload) => {
            let payload = String::from_utf8_lossy(payload);

            info!(from, qos = ?publish.qos(), %payload, "message received");
        }
    }
}

/// Receives until the connection is lost.
async fn receive(
    reader: &mut ReaderHalf,
    writer: &WriterHalf,
    client_id: &str,
    unacked: &Unacked,
) -> Result<(), Error> {
    // It's needed only without a session, see `ConnAck::session_present`. But the broker sends the
    // retained messages again for each SUBSCRIBE, and a status with QoS 0 is not stored for the clients
    // that are not connected.
    writer
        .subscribe(&[
            SubscribeFilter {
                topic: ALL_MESSAGES,
                qos: RequestedQos::ExactlyOnce,
            },
            SubscribeFilter {
                topic: ALL_STATUS,
                qos: RequestedQos::AtLeastOnce,
            },
        ])
        .await?;

    // On every connection, since the broker published the will if the previous one was lost.
    //
    // With QoS 1 or 2 it could wait for an acknowledgement, that only this task can receive.
    writer
        .publish(PublishBuilder::new(&status_topic(client_id), ONLINE).retain())
        .await?;

    loop {
        let ack = match reader.recv().await? {
            Packet::Publish(publish) => {
                handle_publish(client_id, &publish);

                publish.ack()
            }
            // Before the next packet, the identifier can be reserved again after it
            Packet::PubAck(puback) => {
                let number = unacked.lock().unwrap().sent.remove(&puback.pkid().read());
                info!(?number, "message with QoS 1 sent");

                None
            }
            // The broker has the message, the client continues with the PUBREL by itself
            Packet::PubRec(pubrec) => {
                let number = unacked.lock().unwrap().sent.remove(&pubrec.pkid().read());
                info!(?number, "message with QoS 2 sent");

                None
            }
            Packet::SubAck(suback) => {
                for code in suback.return_codes() {
                    if matches!(code, SubAckCode::Failure) {
                        warn!("the broker refused a subscription");
                    }
                }

                None
            }
            _ => None,
        };

        // Acknowledge the PUBLISH once it's processed
        if let Some(ack) = ack {
            writer.ack(ack).await?;
        }
    }
}

/// Task that receives the packets, reconnecting when the connection is lost.
///
/// It returns only after the connection is closed by the application.
async fn receive_task(
    mut reader: ReaderHalf,
    writer: WriterHalf,
    broker: BrokerUrl,
    mut connack: ConnAck,
    client_id: String,
    unacked: Arc<Unacked>,
) {
    let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));

    loop {
        info!(%connack, "connected");

        if let Err(err) = receive(&mut reader, &writer, &client_id, &unacked).await {
            warn!(%err, "connection lost");
        }

        connack = loop {
            tokio::time::sleep(backoff.next_delay()).await;

            let res = reader.connect(&broker).await;

            match res.and_then(|connack| connack.error_for_code()) {
                Ok(connack) => {
                    if !connack.session_present() {
                        unacked.lock().unwrap().session_lost();
                    }

                    break connack;
                }
                // Closed by the application
                Err(err) if err.kind() == ErrorKind::Closed => return,
                Err(err) => warn!(%err, "couldn't reconnect"),
            }
        };

        backoff.reset();
    }
}

/// Task that sends a message every second, with a different QoS each time.
///
/// With a `count` it returns after the broker has all the messages.
async fn send_task(
    writer: WriterHalf,
    client_id: String,
    unacked: Arc<Unacked>,
    count: Option<NonZero<u64>>,
) -> Result<(), Error> {
    let topic = format!("{TOPIC_PREFIX}{client_id}/messages");
    let mut interval = tokio::time::interval(Duration::from_secs(1));

    let mut numbers = 0..count.map_or(u64::MAX, NonZero::get);

    loop {
        interval.tick().await;

        let lost = unacked.lock().unwrap().lost.pop_front();
        let Some(number) = lost.or_else(|| numbers.next()) else {
            if unacked.lock().unwrap().len() == 0 {
                return Ok(());
            }

            // The connection could still be lost before the acknowledgements
            continue;
        };

        let payload = format!("message {number}");
        let publish = PublishBuilder::new(&topic, payload.as_bytes());

        if number % 3 == 0 {
            // It has no identifier, and it can't be sent while the connection is lost
            if let Err(err) = writer.publish(publish).await {
                warn!(number, %err, "message with QoS 0 not sent");
            }

            continue;
        }

        // The message is associated to the identifier before it's sent
        let pkid = writer.reserve_pkid()?;
        unacked.lock().unwrap().insert(pkid, number);

        let qos = if number % 3 == 1 {
            PublishQos::AtLeastOnce { pkid, dup: false }
        } else {
            PublishQos::ExactlyOnce { pkid, dup: false }
        };

        // It waits while the connection is lost, or if there are too many in flight
        writer.publish(publish.qos(qos)).await?;
    }
}

/// Tells the other clients that this one is offline, then disconnects.
async fn close(writer: &WriterHalf, client_id: &str) -> Result<(), Error> {
    // The session is kept by the broker, so it would store the messages for this client
    if let Err(err) = writer.unsubscribe([ALL_MESSAGES, ALL_STATUS]).await {
        warn!(%err, "couldn't unsubscribe");
    }

    // The broker discards the will after a DISCONNECT. It's retained to replace the online status.
    let topic = status_topic(client_id);
    let publish = PublishBuilder::new(&topic, OFFLINE).retain();
    if let Err(err) = writer.publish(publish).await {
        warn!(%err, "couldn't publish the status");
    }

    writer.disconnect().await
}

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    let args = Args::parse();

    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let broker: BrokerUrl = BROKER.parse()?;

    // Each instance needs its own, the broker closes the connection of a client with the same one
    let client_id = args
        .client_id
        .unwrap_or_else(|| format!("mcutt-tokio-{}", std::process::id()));

    // It's a level of the topics
    ensure!(
        !client_id.is_empty() && !client_id.contains(['/', '+', '#']),
        "the client id can't be empty or contain '/', '+' or '#'"
    );

    // Without a clean session, so the client sends the messages again if the connection is lost. This
    // example does it only if the broker lost the session.
    let mut client = Client::builder(client_id.as_str())
        .store(MemoryStore::new())
        .without_tls()
        .keep_alive(KeepAlive::try_from(KEEP_ALIVE)?)
        .username_password(USERNAME, PASSWORD)
        .will(status_topic(&client_id), OFFLINE, Qos::AtLeastOnce, true)
        .build()?;

    let connack = client.connect(&broker).await?.error_for_code()?;

    let unacked = Arc::new(Unacked::default());
    let (reader, writer) = client.split();

    let receive = tokio::spawn(receive_task(
        reader,
        writer.clone(),
        broker,
        connack,
        client_id.clone(),
        Arc::clone(&unacked),
    ));
    let send = tokio::spawn(send_task(
        writer.clone(),
        client_id.clone(),
        Arc::clone(&unacked),
        args.count,
    ));

    let (enter_tx, enter_rx) = oneshot::channel();
    if args.count.is_none() {
        // Not a task of the runtime, that would wait for it to exit
        std::thread::spawn(move || {
            let res = std::io::stdin().read_line(&mut String::new());
            let _ = enter_tx.send(res);
        });

        info!(client_id, "press Enter to disconnect");
    }

    tokio::select! {
        res = enter_rx, if args.count.is_none() => {
            res??;
        }
        // It returns only for an error, or after sending all the messages
        res = send => res??,
        res = receive => return Ok(res?),
    }

    close(&writer, &client_id).await?;

    let unacked = unacked.lock().unwrap().len();
    info!(unacked, "disconnected");

    Ok(())
}
