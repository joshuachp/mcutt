//! TLS settings to connect to the broker, with the certificate verifier of the platform.

use std::path::PathBuf;
use std::sync::Arc;

use eyre::WrapErr;
use mcutt_tokio::Tls;
use rustls::ClientConfig;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls_platform_verifier::Verifier;

/// Name in the certificate of the broker.
const SERVER_NAME: &str = "localhost";

/// Returns the settings that trust the certificate of the broker.
pub fn tls() -> eyre::Result<Tls> {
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

    with_authority(Some(authority))
}

/// Returns the settings that trust only the certificates of the system.
pub fn untrusted_tls() -> eyre::Result<Tls> {
    with_authority(None)
}

fn with_authority(authority: Option<CertificateDer<'static>>) -> eyre::Result<Tls> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = Verifier::new_with_extra_roots(authority, Arc::clone(&provider))?;

    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();

    Ok(Tls::new(Arc::new(config), SERVER_NAME.try_into()?))
}
