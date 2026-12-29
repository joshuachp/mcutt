//! TLS settings to connect to the broker, with the certificate verifier of the platform.

use std::path::PathBuf;
use std::sync::Arc;

use eyre::WrapErr;
use mcutt_test::tls::client_config;
use rustls::ClientConfig;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

/// Returns the settings that trust the certificate of the broker.
pub fn tls() -> eyre::Result<Arc<ClientConfig>> {
    let path = std::env::var_os("MCUTT_E2E_CA").map_or_else(
        || {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../assets/broker/certs/ca.crt"
            ))
        },
        PathBuf::from,
    );

    let authority = CertificateDer::from_pem_file(&path)
        .wrap_err_with(|| format!("couldn't read the certificate {}", path.display()))?;

    Ok(client_config(Some(authority)))
}

/// Returns the settings that trust only the certificates of the system.
pub fn untrusted_tls() -> Arc<ClientConfig> {
    client_config(None)
}
