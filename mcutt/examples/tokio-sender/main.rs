use std::collections::{HashMap, VecDeque};
use std::num::NonZero;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use clap::Parser;
use mcutt::mcutt_core::bytes::ErrorKind;
use mcutt::mcutt_packets::v3::connect::KeepAlive;
use mcutt::mcutt_packets::v3::packet::Packet;
use mcutt::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt::mcutt_tokio::{Backoff, BrokerUrl, Client, MemoryStore, ReaderHalf, Receiver, Sender};
use tracing::level_filters::LevelFilter;
use tracing::{debug, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const BROKER: &str = "mqtt://127.0.0.1";

/// Sends a message every second, with QoS 1.
#[derive(Debug, Parser)]
struct Args {
    /// Number of messages to send before exiting, by default it continues until it's stopped
    #[arg(short = 'n', long)]
    count: Option<NonZero<u64>>,
}

/// Messages that the broker could still not have.
#[derive(Debug, Default)]
struct Messages {
    /// Their content, while they are waiting for the PUBACK.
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

/// Receives the packets, reconnecting when the connection is lost.
///
/// It returns only after the connection is closed by the application.
async fn receive(mut reader: ReaderHalf, broker: &BrokerUrl, unacked: &Unacked) {
    let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(30));

    loop {
        // It must be polled to send the PINGREQ packets
        match reader.recv().await {
            Ok(packet) => {
                debug!(%packet);

                if let Packet::PubAck(puback) = packet {
                    // Before the next packet, the identifier can be reserved again after it
                    let seconds = unacked.lock().unwrap().sent.remove(&puback.pkid().read());
                    debug!(?seconds, "message sent");
                }

                continue;
            }
            Err(err) => warn!(%err, "connection lost"),
        }

        loop {
            tokio::time::sleep(backoff.next_delay()).await;

            let res = reader.connect(broker).await;

            match res.and_then(|connack| connack.error_for_code()) {
                Ok(connack) => {
                    info!(%connack, "connected again");
                    if !connack.session_present() {
                        unacked.lock().unwrap().session_lost();
                    }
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
    let args = Args::parse();

    color_eyre::install()?;

    tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_error::ErrorLayer::default())
        .try_init()?;

    let broker: BrokerUrl = BROKER.parse()?;

    let keep_alive = KeepAlive::try_from(Duration::from_secs(30))?;

    // Without a clean session, so the client sends again the messages not acknowledged. This example does it
    // only if the broker lost the session.
    let mut client = Client::builder("mcutt-tokio-sender")
        .store(MemoryStore::new())
        .without_tls()
        .keep_alive(keep_alive)
        .build()?;

    let connack = client.connect(&broker).await?.error_for_code()?;

    debug!(%connack);

    let instant = Instant::now();
    let unacked = Unacked::default();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let (reader, writer) = client.split();

    let send = async {
        let mut left = args.count.map_or(u64::MAX, NonZero::get);

        loop {
            interval.tick().await;

            let lost = unacked.lock().unwrap().lost.pop_front();
            let seconds = if let Some(lost) = lost {
                lost
            } else if left > 0 {
                left -= 1;

                instant.elapsed().as_secs()
            } else if unacked.lock().unwrap().len() > 0 {
                // The broker could still have to receive them, if the connection was lost
                continue;
            } else {
                break;
            };
            let value = seconds.to_be_bytes();

            // The message is associated to the identifier before it's sent
            let pkid = writer.reserve_pkid()?;
            unacked.lock().unwrap().insert(pkid, seconds);

            let publish = PublishBuilder::new("interval/seconds", value.as_slice())
                .qos(PublishQos::AtLeastOnce { pkid, dup: false });

            // It waits while the connection is lost, or if there are too many in flight
            writer.publish(publish).await?;
        }

        writer.disconnect().await?;

        Ok(())
    };

    tokio::select! {
        res = send => res,
        () = receive(reader, &broker, &unacked) => Ok(()),
    }
}
