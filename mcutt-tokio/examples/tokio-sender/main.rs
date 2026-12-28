use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;

use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::{Connection, Receiver, Sender};
use tracing::debug;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let mut connection = Connection::create("127.0.0.1:1883", Duration::from_secs(10)).await?;

    let keep_alive = KeepAlive::try_from(Duration::from_secs(30))?;

    let connect = ConnectBuilder::create("mcutt-tokio-sender")?
        .clean_session()
        .keepalive(keep_alive);

    let connack = connection
        .connect(connect)
        .await
        .and_then(|c| c.error_for_code())?;

    debug!(%connack);

    let instant = Instant::now();
    // Messages waiting for the PUBACK
    let mut unacked = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            // It must be polled to send the PINGREQ packets
            packet = connection.recv() => {
                let packet = packet?;
                debug!(%packet);

                if let Packet::PubAck(puback) = packet {
                    let seconds = unacked.remove(&puback.pkid().read());
                    debug!(?seconds, "message sent");
                }
            }
            _ = interval.tick() => {
                let seconds = instant.elapsed().as_secs();
                let value = seconds.to_be_bytes();

                // The message is associated to the identifier before it's sent
                let pkid = connection.reserve_pkid()?;
                unacked.insert(pkid, seconds);

                let publish = PublishBuilder::new("interval/seconds", value.as_slice())
                    .qos(PublishQos::AtLeastOnce { pkid, dup: false });

                connection.publish(publish).await?;
            }
        }
    }
}
