//! Certificates for a broker using TLS, and the configuration of a client that trusts it.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, date_time_ymd,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{
    ClientConfig, DEFAULT_VERSIONS, ServerConfig, ServerConnection, SupportedProtocolVersion,
};
use rustls_platform_verifier::Verifier;

/// Names the certificate is valid for, the address is the one of [`MockBroker`](crate::MockBroker).
pub const SERVER_NAMES: &[&str] = &["localhost", "127.0.0.1"];

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Returns a client configuration using the verifier of the platform.
///
/// The certificate authority is trusted only by this configuration.
pub fn client_config(authority: Option<CertificateDer<'static>>) -> Arc<ClientConfig> {
    let verifier =
        Verifier::new_with_extra_roots(authority, provider()).expect("platform verifier");

    let config = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(DEFAULT_VERSIONS)
        .expect("TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();

    Arc::new(config)
}

/// TLS configuration of the broker, with a new certificate authority.
#[derive(Clone)]
pub struct ServerTls {
    config: Arc<ServerConfig>,
    authority: CertificateDer<'static>,
}

impl Default for ServerTls {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerTls {
    pub fn new() -> Self {
        Self::with_versions(DEFAULT_VERSIONS)
    }

    /// Uses a certificate valid only for the name.
    pub fn with_name(name: &str) -> Self {
        Self::create(DEFAULT_VERSIONS, &[name])
    }

    /// Accepts only some versions of the protocol.
    pub fn with_versions(versions: &[&'static SupportedProtocolVersion]) -> Self {
        Self::create(versions, SERVER_NAMES)
    }

    fn create(versions: &[&'static SupportedProtocolVersion], names: &[&str]) -> Self {
        let mut params = certificate_params(&[]);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "mcutt test CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let authority =
            CertifiedIssuer::self_signed(params, generate_key()).expect("certificate of the CA");

        let mut params = certificate_params(names);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, names[0]);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let key = generate_key();
        let certificate = params
            .signed_by(&key, &authority)
            .expect("certificate of the broker");

        let config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(versions)
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .expect("valid certificate");

        Self {
            config: Arc::new(config),
            authority: authority.der().clone(),
        }
    }

    /// Returns the configuration of a client that trusts the broker.
    pub fn client_config(&self) -> Arc<ClientConfig> {
        client_config(Some(self.authority.clone()))
    }

    /// Returns the DER certificate of the authority, for the clients that don't use rustls.
    pub fn authority(&self) -> &[u8] {
        &self.authority
    }

    /// Returns the server side of a new connection.
    pub fn connection(&self) -> ServerConnection {
        ServerConnection::new(Arc::clone(&self.config)).expect("TLS configuration")
    }
}

/// Returns a key of the type supported by all the clients.
fn generate_key() -> KeyPair {
    KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("key of the certificate")
}

/// Returns the parameters for a certificate with a short validity.
///
/// The verifier of macOS refuses the ones valid for years.
fn certificate_params(names: &[&str]) -> CertificateParams {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    let names: Vec<_> = names.iter().map(ToString::to_string).collect();
    let mut params = CertificateParams::new(names).expect("valid names");
    params.distinguished_name = rcgen::DistinguishedName::new();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the system time should be after the unix epoch");
    let now = date_time_ymd(1970, 1, 1) + now;
    params.not_before = now - DAY;
    params.not_after = now + 30 * DAY;

    params
}
