use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::num::NonZero;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::{Backoff, Connection, ReaderHalf, Receiver, Sender};
use tracing::level_filters::LevelFilter;
use tracing::{debug, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const ADDR: &str = "127.0.0.1:1883";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Messages waiting for the PUBACK.
type Unacked = Mutex<HashMap<NonZero<u16>, u64>>;

/// Returns a random number for the jitter, it doesn't need to be secure.
fn random() -> u32 {
    RandomState::new().build_hasher().finish() as u32
}

/// Receives the packets, reconnecting when the connection is lost.
///
/// It returns only after the connection is closed by the application.
async fn receive(mut reader: ReaderHalf, connect: ConnectBuilder<'_>, unacked: &Unacked) {
    let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));

    loop {
        // It must be polled to send the PINGREQ packets
        match reader.recv().await {
            Ok(packet) => {
                debug!(%packet);

                if let Packet::PubAck(puback) = packet {
                    // Before the next packet, the identifier can be reserved again after it
                    let seconds = unacked.lock().unwrap().remove(&puback.pkid().read());
                    debug!(?seconds, "message sent");
                }

                continue;
            }
            Err(err) => warn!(%err, "connection lost"),
        }

        loop {
            tokio::time::sleep(backoff.next_delay(random())).await;

            let res = reader.reconnect(ADDR, TIMEOUT, connect).await;

            match res.and_then(|connack| connack.error_for_code()) {
                Ok(connack) => {
                    info!(%connack, "connected again");
                    backoff.reset();

                    break;
                }
                Err(err) if err.kind() == ErrorKind::Closed => return,
                Err(err) => warn!(%err, "couldn't reconnect"),
            }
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

    let keep_alive = KeepAlive::try_from(Duration::from_secs(30))?;

    // Without a clean session, so the messages not acknowledged are sent again
    let connect = ConnectBuilder::create("mcutt-tokio-sender")?.keepalive(keep_alive);

    let connack = connection
        .connect(connect)
        .await
        .and_then(|c| c.error_for_code())?;

    debug!(%connack);

    let instant = Instant::now();
    let unacked = Unacked::default();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let (reader, writer) = connection.split();

    let send = async {
        loop {
            interval.tick().await;

            let seconds = instant.elapsed().as_secs();
            let value = seconds.to_be_bytes();

            // The message is associated to the identifier before it's sent
            let pkid = writer.reserve_pkid()?;
            unacked.lock().unwrap().insert(pkid, seconds);

            let publish = PublishBuilder::new("interval/seconds", value.as_slice())
                .qos(PublishQos::AtLeastOnce { pkid, dup: false });

            // It's stored while the connection is lost, up to the maximum in flight
            match writer.publish(publish).await {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::MaxInflight => {
                    warn!(seconds, "too many messages stored, skipping one");

                    unacked.lock().unwrap().remove(&pkid);
                    writer.release_pkid(pkid)?;
                }
                Err(err) => return Err(color_eyre::Report::from(err)),
            }
        }
    };

    tokio::select! {
        res = send => res,
        () = receive(reader, connect, &unacked) => Ok(()),
    }
}
