use std::num::NonZero;
use std::time::Duration;
use std::time::Instant;

use clap::Parser;
use mcutt::mcutt_packets::v3::connect::KeepAlive;
use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt::mcutt_sync::{BrokerUrl, Client, MemoryStore, Sender};
use tracing::debug;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Sends a message every second.
#[derive(Debug, Parser)]
struct Args {
    /// Number of messages to send before exiting, by default it continues until it's stopped
    #[arg(short = 'n', long)]
    count: Option<NonZero<u64>>,
}

fn main() -> color_eyre::Result<()> {
    let args = Args::parse();

    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let broker: BrokerUrl = "mqtt://127.0.0.1".parse()?;

    let keep_alive = KeepAlive::try_from(Duration::from_secs(30))?;

    let mut client = Client::builder("mcutt-sync-sender")
        .store(MemoryStore::new())
        .without_tls()
        .clean_session()
        .keep_alive(keep_alive)
        .build()?;

    let connack = client.connect(&broker)?.error_for_code()?;

    debug!(%connack);

    let instant = Instant::now();

    for _ in 0..args.count.map_or(u64::MAX, NonZero::get) {
        let value = instant.elapsed().as_secs().to_be_bytes();

        let publish = PublishBuilder::new("interval/seconds", value.as_slice());

        client.publish(publish)?;

        std::thread::sleep(Duration::from_secs(1));
    }

    client.disconnect()?;

    Ok(())
}
