//! Connects with mutual TLS, so the broker authenticates the client using its certificate.
//!
//! Start the broker of the repository with `./scripts/ci/start-broker.sh`, that also creates the
//! certificates. Then run:
//!
//! ```sh
//! cargo run -p mcutt --features tokio,rustls --example tokio-mtls -- [--count <N>]
//! ```
//!
//! It sends one or more messages to itself and disconnects. See the `tokio-full` example for how to
//! reconnect when the connection is lost.

use std::num::NonZero;
use std::sync::Arc;

use clap::Parser;
use color_eyre::eyre::{WrapErr, bail};
use mcutt::mcutt_packets::v3::packet::Packet;
use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt::mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt::mcutt_tokio::rustls::crypto::aws_lc_rs;
use mcutt::mcutt_tokio::rustls::pki_types::pem::PemObject;
use mcutt::mcutt_tokio::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use mcutt::mcutt_tokio::rustls::{ClientConfig, RootCertStore};
use mcutt::mcutt_tokio::{BrokerUrl, Client, MemoryStore, Receiver, Sender};
use tracing::info;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// The listener that requires a client certificate. The one of the broker is valid only for this name.
const BROKER: &str = "mqtts://localhost:8884";

// Created by scripts/ci/start-broker.sh
const AUTHORITY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/broker/certs/ca.crt");
const CERTIFICATE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../assets/broker/certs/client.crt"
);
const PRIVATE_KEY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../assets/broker/certs/client.key"
);

/// Sends messages to itself using mutual TLS.
#[derive(Debug, Parser)]
struct Args {
    /// Number of messages to send before exiting
    #[arg(short = 'n', long, default_value = "1")]
    count: NonZero<u64>,
}

/// Returns a configuration that trusts the broker, and has the certificate of the client.
fn tls_config() -> color_eyre::Result<Arc<ClientConfig>> {
    let missing =
        |path| format!("couldn't read {path}, create it with ./scripts/ci/start-broker.sh");

    // Only the authority of the broker is trusted. If its certificate is signed by a public one, use the
    // rustls-platform-verifier crate instead.
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(AUTHORITY).wrap_err_with(|| missing(AUTHORITY))?)?;

    // The file can also have the intermediate certificates, after the one of the client
    let chain = CertificateDer::pem_file_iter(CERTIFICATE)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .wrap_err_with(|| missing(CERTIFICATE))?;
    let key = PrivateKeyDer::from_pem_file(PRIVATE_KEY).wrap_err_with(|| missing(PRIVATE_KEY))?;

    let provider = Arc::new(aws_lc_rs::default_provider());

    // It fails if the key is not the one of the certificate
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, key)?;

    Ok(Arc::new(config))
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

    let client_id = format!("mcutt-tokio-mtls-{}", std::process::id());
    let topic = format!("mcutt/mtls/{client_id}");

    // Without a username, the broker uses the common name of the certificate
    let mut client = Client::builder(client_id.as_str())
        .store(MemoryStore::new())
        .tls_config(tls_config()?)
        .clean_session()
        .build()?;

    // With TLS 1.3 the client completes the handshake before the broker checks its certificate. If it's
    // refused, the error can be the one of a connection closed while waiting for the CONNACK.
    let connack = client.connect(&broker).await?.error_for_code()?;

    info!(%connack, "connected");

    client
        .subscribe(&[SubscribeFilter {
            topic: &topic,
            qos: RequestedQos::AtMostOnce,
        }])
        .await?;

    let mut remaining = args.count.get();

    loop {
        match client.recv().await? {
            Packet::SubAck(suback) => {
                if suback
                    .return_codes()
                    .iter()
                    .any(|code| matches!(code, SubAckCode::Failure))
                {
                    bail!("the broker refused the subscription");
                }

                client
                    .publish(PublishBuilder::new(&topic, b"hello from mTLS"))
                    .await?;
            }
            Packet::Publish(publish) => {
                let payload = String::from_utf8_lossy(publish.payload());
                info!(topic = publish.topic(), %payload, "message received");

                remaining -= 1;
                if remaining == 0 {
                    break;
                }

                client
                    .publish(PublishBuilder::new(&topic, b"hello from mTLS"))
                    .await?;
            }
            _ => {}
        }
    }

    client.disconnect().await?;

    info!("disconnected");

    Ok(())
}
