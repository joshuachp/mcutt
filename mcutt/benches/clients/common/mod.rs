//! Setup shared by the benchmarks.

use std::num::NonZero;

use mcutt::mcutt_packets::v3::Qos;
use mcutt::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_test::{qos1, qos2};

pub mod sync_client;
pub mod tokio_client;

pub const BROKER: &str = "mqtt://127.0.0.1";

/// Sizes of the payloads, with the headers the last one is over the default limit for a packet.
pub const PAYLOADS: [usize; 3] = [16, 1024, 64 * 1024];

/// Limit for the packets sent by the benchmarks of the [`PAYLOADS`].
pub const MAX_SEND: usize = 128 * 1024;

/// Returns the smallest message.
pub fn message() -> PublishBuilder<'static> {
    PublishBuilder::new("topic", &[42])
}

/// Returns the QoS of a message that is acknowledged.
pub fn publish_qos(qos: Qos, pkid: NonZero<u16>) -> PublishQos {
    match qos {
        Qos::AtMostOnce => unreachable!("it's never acknowledged"),
        Qos::AtLeastOnce => qos1(pkid),
        Qos::ExactlyOnce => qos2(pkid),
    }
}

pub mod tls {
    //! Configuration to connect to the broker using TLS.

    use std::sync::Arc;

    use eyre::WrapErr;
    use rustls::ClientConfig;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;

    /// The certificate is valid only for this name.
    pub const BROKER: &str = "mqtts://localhost";

    const AUTHORITY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/broker/certs/ca.crt");

    /// Returns a configuration that trusts the certificate of the broker.
    pub fn config() -> eyre::Result<Arc<ClientConfig>> {
        let authority = CertificateDer::from_pem_file(AUTHORITY).wrap_err_with(|| {
            format!("couldn't read the certificate {AUTHORITY}, create it with `task bench`")
        })?;

        Ok(mcutt_test::tls::client_config(Some(authority)))
    }
}
