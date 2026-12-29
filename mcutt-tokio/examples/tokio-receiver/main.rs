use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::{Error, ErrorKind};
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::{Backoff, BrokerUrl, Client, MemoryStore, Receiver, Sender};
use tracing::level_filters::LevelFilter;
use tracing::{debug, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const BROKER: &str = "mqtt://127.0.0.1";
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Returns a random number for the jitter, it doesn't need to be secure.
fn random() -> u32 {
    RandomState::new().build_hasher().finish() as u32
}

/// Subscribes if the broker doesn't have the session, then receives until the connection is lost.
async fn receive(client: &mut Client, connack: ConnAck) -> Result<(), Error> {
    if !connack.session_present() {
        client
            .subscribe(&[SubscribeFilter {
                topic: "interval/seconds",
                qos: RequestedQos::AtLeastOnce,
            }])
            .await?;
    }

    loop {
        let ack = match client.recv().await? {
            Packet::Publish(publish) => {
                debug!(topic = publish.topic(), payload = ?publish.payload());

                publish.ack()
            }
            _ => None,
        };

        // Acknowledge the PUBLISH once it's processed
        if let Some(ack) = ack {
            client.ack(ack).await?;
        }
    }
}

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let broker: BrokerUrl = BROKER.parse()?;

    // Without a clean session, so the broker stores the messages while the connection is lost
    let mut client = Client::builder("mcutt-tokio-receiver")
        .store(MemoryStore::new())
        .without_tls()
        .keep_alive(KeepAlive::try_from(KEEP_ALIVE)?)
        .build()?;

    let mut connack = client.connect(&broker).await?.error_for_code()?;

    let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));

    loop {
        debug!(%connack);

        if let Err(err) = receive(&mut client, connack).await {
            warn!(%err, "connection lost");
        }

        connack = loop {
            tokio::time::sleep(backoff.next_delay(random())).await;

            let res = client.connect(&broker).await;

            match res.and_then(|connack| connack.error_for_code()) {
                Ok(connack) => break connack,
                // Closed by the application
                Err(err) if err.kind() == ErrorKind::Closed => return Ok(()),
                Err(err) => warn!(%err, "couldn't reconnect"),
            }
        };

        info!("connected again");
        backoff.reset();
    }
}
