use std::num::NonZero;
use std::time::Duration;

use clap::Parser;
use mcutt::mcutt_core::bytes::{Error, ErrorKind};
use mcutt::mcutt_packets::v3::connect::KeepAlive;
use mcutt::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt::mcutt_packets::v3::packet::Packet;
use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt::mcutt_tokio::{Backoff, BrokerUrl, Client, MemoryStore, Receiver, Sender};
use tracing::level_filters::LevelFilter;
use tracing::{debug, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const BROKER: &str = "mqtt://127.0.0.1";
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Receives the messages of the sender examples.
#[derive(Debug, Parser)]
struct Args {
    /// Number of messages to receive before exiting, by default it continues until it's stopped
    #[arg(short = 'n', long)]
    count: Option<NonZero<u64>>,
}

/// Subscribes if the broker doesn't have the session, then receives until the connection is lost.
///
/// It returns without an error only after receiving all the `remaining` messages, if they are limited.
async fn receive(
    client: &mut Client,
    connack: ConnAck,
    remaining: &mut Option<u64>,
) -> Result<(), Error> {
    if !connack.session_present() {
        client
            .subscribe(&[SubscribeFilter {
                topic: "interval/seconds",
                qos: RequestedQos::AtLeastOnce,
            }])
            .await?;
    }

    loop {
        let Packet::Publish(publish) = client.recv().await? else {
            continue;
        };

        debug!(topic = publish.topic(), payload = ?publish.payload());

        // Acknowledge the PUBLISH once it's processed
        if let Some(ack) = publish.ack() {
            client.ack(ack).await?;
        }

        if let Some(remaining) = remaining {
            *remaining -= 1;

            if *remaining == 0 {
                return Ok(());
            }
        }
    }
}

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    let args = Args::parse();

    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let broker: BrokerUrl = BROKER.parse()?;

    // Without a clean session, so the broker stores the messages while the connection is lost
    let mut builder = Client::builder("mcutt-tokio-receiver")
        .store(MemoryStore::new())
        .without_tls()
        .keep_alive(KeepAlive::try_from(KEEP_ALIVE)?);

    // It will not come back for the messages stored by the broker
    if args.count.is_some() {
        builder = builder.clean_session();
    }

    let mut client = builder.build()?;

    let mut connack = client.connect(&broker).await?.error_for_code()?;

    let mut remaining = args.count.map(NonZero::get);
    let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));

    loop {
        debug!(%connack);

        match receive(&mut client, connack, &mut remaining).await {
            Ok(()) => {
                client.disconnect().await?;

                return Ok(());
            }
            Err(err) => warn!(%err, "connection lost"),
        }

        connack = loop {
            tokio::time::sleep(backoff.next_delay()).await;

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
