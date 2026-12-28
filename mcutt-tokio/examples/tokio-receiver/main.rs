use std::time::Duration;

use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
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

    let keep_alive = KeepAlive::try_from(Duration::from_secs(10))?;

    let connect = ConnectBuilder::create("mcutt-tokio-receiver")?
        .clean_session()
        .keepalive(keep_alive);

    let connack = connection
        .connect(connect)
        .await
        .and_then(|c| c.error_for_code())?;

    debug!(%connack);

    connection
        .subscribe(SubscribeBuilder::with_topic(&SubscribeFilter {
            topic: "interval/seconds",
            qos: RequestedQos::AtLeastOnce,
        }))
        .await?;

    loop {
        let ack = match connection.recv().await? {
            Packet::Publish(publish) => {
                debug!(topic = publish.topic(), payload = ?publish.payload());

                publish.ack()
            }
            _ => None,
        };

        // Acknowledge the PUBLISH once it's processed
        if let Some(ack) = ack {
            connection.ack(ack).await?;
        }
    }
}
