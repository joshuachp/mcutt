use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::{Error, ErrorKind};
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::{Backoff, Connection, Receiver, Sender};
use tracing::level_filters::LevelFilter;
use tracing::{debug, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const ADDR: &str = "127.0.0.1:1883";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Returns a random number for the jitter, it doesn't need to be secure.
fn random() -> u32 {
    RandomState::new().build_hasher().finish() as u32
}

/// Subscribes if the broker doesn't have the session, then receives until the connection is lost.
async fn receive(connection: &mut Connection, connack: ConnAck) -> Result<(), Error> {
    if !connack.session_present() {
        connection
            .subscribe(&[SubscribeFilter {
                topic: "interval/seconds",
                qos: RequestedQos::AtLeastOnce,
            }])
            .await?;
    }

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

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let mut connection = Connection::create(ADDR, TIMEOUT).await?;

    let keep_alive = KeepAlive::try_from(TIMEOUT)?;

    // Without a clean session, so the broker stores the messages while the connection is lost
    let connect = ConnectBuilder::create("mcutt-tokio-receiver")?.keepalive(keep_alive);

    let mut connack = connection
        .connect(connect)
        .await
        .and_then(|c| c.error_for_code())?;

    let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));

    loop {
        debug!(%connack);

        if let Err(err) = receive(&mut connection, connack).await {
            warn!(%err, "connection lost");
        }

        connack = loop {
            tokio::time::sleep(backoff.next_delay(random())).await;

            let res = connection.reconnect(ADDR, TIMEOUT, connect).await;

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
