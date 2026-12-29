//! States of the client builders, for the choices that must be made before building the client.

use mcutt_core::bytes::Error;

use crate::BrokerUrl;

/// The store was not chosen yet, a client can't be built without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedsStore;

/// It was not chosen yet if the client uses TLS, a client can't be built without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedsTls;

/// It was chosen if the client uses TLS.
#[derive(Debug, Clone)]
pub struct TlsChosen {
    #[cfg(feature = "rustls")]
    config: Option<alloc::sync::Arc<rustls::ClientConfig>>,
}

impl TlsChosen {
    /// The client doesn't use TLS.
    #[doc(hidden)]
    #[must_use]
    pub const fn without_tls() -> Self {
        Self {
            #[cfg(feature = "rustls")]
            config: None,
        }
    }

    /// The client uses TLS with the configuration.
    #[cfg(feature = "rustls")]
    #[doc(hidden)]
    #[must_use]
    pub const fn with_config(config: alloc::sync::Arc<rustls::ClientConfig>) -> Self {
        Self {
            config: Some(config),
        }
    }

    /// Returns how to connect to the broker, for the scheme of its URL.
    ///
    /// # Errors
    ///
    /// If the scheme is `mqtts` and the client doesn't use TLS, or the host is not a valid server
    /// name.
    #[doc(hidden)]
    pub fn transport(&self, broker: &BrokerUrl) -> Result<Transport, Error> {
        #[cfg(feature = "rustls")]
        let transport = Transport {
            tls: broker.tls(self.config.as_ref())?,
        };

        #[cfg(not(feature = "rustls"))]
        let transport = if broker.is_tls() {
            return Err(Error::new(
                mcutt_core::bytes::ErrorKind::Invalid,
                "mqtts URL, the rustls feature is not enabled",
            ));
        } else {
            Transport {}
        };

        Ok(transport)
    }
}

/// How to open the socket: with TCP, or also with TLS.
///
/// It's not an enum because the features of this crate are shared by the clients. A client without
/// the `rustls` one could not match a variant enabled by another.
#[doc(hidden)]
#[derive(Debug)]
pub struct Transport {
    #[cfg(feature = "rustls")]
    tls: Option<crate::tls::Tls>,
}

impl Transport {
    /// Returns the TLS settings, or [`None`] to use only TCP.
    #[cfg(feature = "rustls")]
    #[must_use]
    pub fn tls(&self) -> Option<&crate::tls::Tls> {
        self.tls.as_ref()
    }
}
