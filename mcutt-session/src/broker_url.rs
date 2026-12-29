//! URL of a broker.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Debug;
use core::str::FromStr;

use mcutt_core::bytes::{Error, ErrorKind};
use percent_encoding::percent_decode_str;
use url::{Host, Url};

/// Address of a broker, from an `mqtt://` or `mqtts://` URL.
///
/// The scheme selects how to connect:
///
/// - `mqtt` uses TCP, by default on the port 1883. **Nothing is encrypted**, also if the client has
///   a TLS configuration.
/// - `mqtts` uses TLS, by default on the port 8883. The certificate of the Server must be valid for
///   the host.
///
/// The URL can have a username and a password, but the clients never send them by themselves. Pass
/// [`BrokerUrl::username`] and [`BrokerUrl::password`] to the builder of the client to use them.
///
/// ```
/// use mcutt_session::BrokerUrl;
///
/// let broker: BrokerUrl = "mqtts://user:pass@broker.example.com".parse()?;
///
/// assert!(broker.is_tls());
/// assert_eq!(broker.addr(), ("broker.example.com", 8883));
/// assert_eq!(broker.username(), Some("user"));
/// assert_eq!(broker.password(), Some(b"pass".as_slice()));
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct BrokerUrl {
    tls: bool,
    /// Without the brackets of an IPv6 address.
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<Vec<u8>>,
}

impl BrokerUrl {
    /// Default port of the `mqtt` scheme.
    pub const DEFAULT_PORT: u16 = 1883;
    /// Default port of the `mqtts` scheme.
    pub const DEFAULT_TLS_PORT: u16 = 8883;

    /// Returns the host and the port to connect to.
    #[must_use]
    pub fn addr(&self) -> (&str, u16) {
        (&self.host, self.port)
    }

    /// Returns `true` for the `mqtts` scheme.
    #[must_use]
    pub fn is_tls(&self) -> bool {
        self.tls
    }

    /// Returns the username, already decoded.
    #[must_use]
    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    /// Returns the password, already decoded.
    #[must_use]
    pub fn password(&self) -> Option<&[u8]> {
        self.password.as_deref()
    }
}

/// Returns the error for a URL that is not valid.
const fn invalid(msg: &'static str) -> Error {
    Error::new(ErrorKind::Invalid, msg)
}

impl TryFrom<&Url> for BrokerUrl {
    type Error = Error;

    fn try_from(url: &Url) -> Result<Self, Error> {
        let (tls, default_port) = match url.scheme() {
            "mqtt" => (false, Self::DEFAULT_PORT),
            "mqtts" => (true, Self::DEFAULT_TLS_PORT),
            _ => return Err(invalid("URL scheme, it must be mqtt or mqtts")),
        };

        // The URL standard doesn't validate the host of these schemes
        let host = url
            .host_str()
            .and_then(|host| Host::parse(host).ok())
            .ok_or(invalid("URL host"))?;
        let host = match host {
            Host::Domain(domain) => domain,
            Host::Ipv4(ip) => ip.to_string(),
            Host::Ipv6(ip) => ip.to_string(),
        };

        // They have no meaning, so they are not silently ignored
        if !matches!(url.path(), "" | "/") {
            return Err(invalid("URL, it can't have a path"));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(invalid("URL, it can't have a query or a fragment"));
        }

        let username = match url.username() {
            "" => None,
            username => Some(
                percent_decode_str(username)
                    .decode_utf8()
                    .map_err(|_| invalid("URL username, it must be UTF-8"))?
                    .into_owned(),
            ),
        };
        let password = url
            .password()
            .map(|password| percent_decode_str(password).collect());

        // Without a username there can't be a password [MQTT-3.1.2-22]
        if username.is_none() && password.is_some() {
            return Err(invalid("URL, it has a password without a username"));
        }

        Ok(Self {
            tls,
            host,
            port: url.port().unwrap_or(default_port),
            username,
            password,
        })
    }
}

impl FromStr for BrokerUrl {
    type Err = Error;

    fn from_str(url: &str) -> Result<Self, Error> {
        let url = Url::parse(url).map_err(|_| invalid("URL"))?;

        Self::try_from(&url)
    }
}

impl TryFrom<&str> for BrokerUrl {
    type Error = Error;

    fn try_from(url: &str) -> Result<Self, Error> {
        url.parse()
    }
}

impl Debug for BrokerUrl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self {
            tls,
            host,
            port,
            username,
            password,
        } = self;

        f.debug_struct("BrokerUrl")
            .field("tls", tls)
            .field("host", host)
            .field("port", port)
            .field("username", username)
            .field("password", &password.as_ref().map(|_| "..."))
            .finish()
    }
}

#[cfg(feature = "rustls")]
impl BrokerUrl {
    /// Returns the TLS settings to connect, or [`None`] for the `mqtt` scheme.
    ///
    /// It's an error if the scheme is `mqtts` without a configuration, or the host is not a valid
    /// server name.
    pub(crate) fn tls(
        &self,
        config: Option<&alloc::sync::Arc<rustls::ClientConfig>>,
    ) -> Result<Option<crate::tls::Tls>, Error> {
        if !self.tls {
            return Ok(None);
        }

        let config = config.ok_or(invalid("mqtts URL, the client has no TLS configuration"))?;
        let server_name = rustls::pki_types::ServerName::try_from(self.host.clone())
            .map_err(|_| invalid("URL host, it's not a server name"))?;

        Ok(Some(crate::tls::Tls::new(
            alloc::sync::Arc::clone(config),
            server_name,
        )))
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use std::format;

    use super::*;

    #[test]
    fn parses_the_address() {
        for (url, tls, host, port) in [
            ("mqtt://example.com", false, "example.com", 1883),
            ("mqtts://example.com", true, "example.com", 8883),
            ("mqtt://example.com/", false, "example.com", 1883),
            ("MQTTS://EXAMPLE.com:1", true, "example.com", 1),
            ("mqtt://localhost:8883", false, "localhost", 8883),
            ("mqtt://127.0.0.1:1884", false, "127.0.0.1", 1884),
            ("mqtts://[::1]", true, "::1", 8883),
            ("mqtts://[::1]:1884", true, "::1", 1884),
            (
                "mqtt://bücher.example",
                false,
                "xn--bcher-kva.example",
                1883,
            ),
        ] {
            let broker: BrokerUrl = url.parse().unwrap();

            assert_eq!(broker.is_tls(), tls, "{url}");
            assert_eq!(broker.addr(), (host, port), "{url}");
            assert_eq!(
                (broker.username(), broker.password()),
                (None, None),
                "{url}"
            );
        }
    }

    #[test]
    fn decodes_the_credentials() {
        for (url, username, password) in [
            ("mqtt://user@host", "user", None),
            ("mqtt://user:pass@host", "user", Some(b"pass".as_slice())),
            (
                "mqtt://us%40er:p%3Aa%2Fss@host",
                "us@er",
                Some(b"p:a/ss".as_slice()),
            ),
            ("mqtt://%C3%A9:%FF%00@host", "é", Some(&[0xFF, 0x00])),
        ] {
            let broker: BrokerUrl = url.parse().unwrap();

            assert_eq!(broker.username(), Some(username), "{url}");
            assert_eq!(broker.password(), password, "{url}");
        }
    }

    #[test]
    fn rejects_invalid_urls() {
        for url in [
            "",
            "example.com",
            "example.com:1883",
            "http://example.com",
            "ws://example.com",
            "mqtt:example.com",
            "mqtt://",
            "mqtt:///",
            "mqtt://exa%20mple.com",
            "mqtt://example.com:65536",
            "mqtt://example.com/topic",
            "mqtt://example.com?client_id=a",
            "mqtt://example.com#a",
            "mqtt://:pass@example.com",
            "mqtt://%FF@example.com",
        ] {
            let err = url.parse::<BrokerUrl>().unwrap_err();

            assert_eq!(err.kind(), ErrorKind::Invalid, "{url}");
        }
    }

    #[test]
    fn debug_hides_the_password() {
        let broker: BrokerUrl = "mqtt://user:secret@host".parse().unwrap();
        let debug = format!("{broker:?}");

        assert!(debug.contains("user"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");
        // Neither as bytes
        assert!(!debug.contains("115"), "{debug}");
    }
}
