//! Builder of the client.

#[cfg(feature = "rustls")]
use std::sync::Arc;
use std::time::Duration;

use mcutt_core::bytes::Error;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::KeepAlive;
use mcutt_session::{ConnectSettings, NeedsStore, NeedsTls, Options, TlsChosen};
use mcutt_store::asynchronous::send::AsyncStore;

use crate::Client;

/// Settings used every time the client connects.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub(crate) settings: ConnectSettings,
    pub(crate) timeout: Duration,
}

/// Builder of a [`Client`], see [`Client::builder`].
///
/// Two choices are required, in any order, and each one can be made only once:
///
/// - Where to keep the packets until they are acknowledged, with [`ClientBuilder::store`].
/// - If the client uses TLS, with `ClientBuilder::tls_config` or [`ClientBuilder::without_tls`].
///
/// The type parameters are the state of the two choices. The other settings have a default.
///
/// ```
/// # use mcutt_tokio::{Client, MemoryStore};
/// let client = Client::builder("client-id")
///     .store(MemoryStore::new())
///     .without_tls()
///     .build()?;
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
///
/// It doesn't compile without the store:
///
/// ```compile_fail,E0599
/// # use mcutt_tokio::{Client, MemoryStore};
/// let client = Client::builder("client-id")
///     .without_tls()
///     .build()?;
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
///
/// Without choosing if it uses TLS:
///
/// ```compile_fail,E0599
/// # use mcutt_tokio::{Client, MemoryStore};
/// let client = Client::builder("client-id")
///     .store(MemoryStore::new())
///     .build()?;
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
///
/// Or if a choice is made twice:
///
/// ```compile_fail,E0599
/// # use mcutt_tokio::{Client, MemoryStore};
/// let client = Client::builder("client-id")
///     .store(MemoryStore::new())
///     .store(MemoryStore::new())
///     .without_tls()
///     .build()?;
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct ClientBuilder<T = NeedsStore, L = NeedsTls> {
    config: Config,
    options: Options,
    store: T,
    tls: L,
}

impl ClientBuilder {
    /// Default for [`ClientBuilder::timeout`].
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

    pub(crate) fn new(client_id: String) -> Self {
        Self {
            config: Config {
                settings: ConnectSettings::new(client_id),
                timeout: Self::DEFAULT_TIMEOUT,
            },
            options: Options::new(),
            store: NeedsStore,
            tls: NeedsTls,
        }
    }
}

impl<T, L> ClientBuilder<T, L> {
    /// Uses a clean session.
    ///
    /// The Server discards the state of the session when the connection is closed, and the client the
    /// packets not acknowledged when it connects again [MQTT-3.1.2-6]. The application must then publish again
    /// the messages without a PUBACK or PUBREC, see [lost session](mcutt_store#lost-session).
    pub fn clean_session(mut self) -> Self {
        self.config.settings.set_clean_session();
        self
    }

    /// Sets the keep alive, the default is 60 seconds.
    ///
    /// It's the longest interval between two packets sent by the client, that sends a PINGREQ when
    /// needed. It's also used to detect a dead connection: it's lost if nothing is received for a
    /// whole keep alive after a PINGREQ, so at most after about twice this value.
    ///
    /// It should be longer than the time to send the data buffered by the operating system, since
    /// the PINGREQ is sent after it. With `0` it's disabled, and a dead connection is not detected.
    pub fn keep_alive(mut self, keep_alive: KeepAlive) -> Self {
        self.config.settings.set_keep_alive(keep_alive);
        self
    }

    /// Sets the message the Server publishes if the connection is closed without a DISCONNECT.
    pub fn will(
        mut self,
        topic: impl Into<String>,
        message: impl Into<Vec<u8>>,
        qos: Qos,
        retain: bool,
    ) -> Self {
        self.config
            .settings
            .set_will(topic.into(), message.into(), qos, retain);
        self
    }

    /// Sets the username, without a password.
    pub fn username(mut self, username: impl Into<String>) -> Self {
        self.config.settings.set_credentials(username.into(), None);
        self
    }

    /// Sets the username and the password.
    ///
    /// They are sent in clear to a `mqtt://` URL. The ones in the URL are never used by themselves.
    pub fn username_password(
        mut self,
        username: impl Into<String>,
        password: impl Into<Vec<u8>>,
    ) -> Self {
        self.config
            .settings
            .set_credentials(username.into(), Some(password.into()));
        self
    }

    /// Sets how long to wait for the Server, the default is
    /// [10 seconds](ClientBuilder::DEFAULT_TIMEOUT).
    ///
    /// It's for each one of the addresses of the broker, including the TLS handshake, and then for the
    /// CONNACK. It's used only when connecting.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    /// Sets the limits for the packets.
    ///
    /// The default is at most 64 PUBLISH with QoS 1 or 2 in flight, 64 KiB for each packet sent
    /// and 256 KiB for each one received.
    pub fn options(mut self, options: Options) -> Self {
        self.options = options;
        self
    }
}

impl<L> ClientBuilder<NeedsStore, L> {
    /// Sets the store that keeps the packets sent until they are acknowledged.
    ///
    /// With a [`MemoryStore`](mcutt_store::MemoryStore) they are lost when the application exits.
    ///
    /// It can have the packets of a previous client. The PUBLISH and PUBREL packets not acknowledged are
    /// sent again after [`Client::connect`], with the same identifiers and before any other packet
    /// [MQTT-4.4.0-1]. Their acknowledgements are
    /// returned by [`Receiver::recv`](crate::Receiver::recv). Use [`Store::unacked`](mcutt_store::Store::unacked) and
    /// [`Store::get`](mcutt_store::Store::get) before this call to know which ones they are, for example after the application
    /// restarts. To replace a connection that was lost, [`Client::connect`] is enough.
    ///
    /// The packets are discarded when connecting with a clean session, if the previous connection had
    /// one [MQTT-3.1.2-6], or if the Server [lost the session](mcutt_store#lost-session). The client id must be the same of the previous client.
    pub fn store<T>(self, store: T) -> ClientBuilder<T, L>
    where
        T: AsyncStore,
    {
        ClientBuilder {
            config: self.config,
            options: self.options,
            store,
            tls: self.tls,
        }
    }
}

impl<T> ClientBuilder<T, NeedsTls> {
    /// Sets the TLS configuration, needed to connect to a `mqtts://` URL.
    ///
    /// The [`ClientConfig`](rustls::ClientConfig) needs a crypto provider, one must be enabled in the
    /// features of `rustls` by the application. The certificate of the Server must be valid for the
    /// host of the URL.
    ///
    /// It's not used for a `mqtt://` URL, that is never encrypted.
    ///
    /// ```no_run
    /// use std::sync::Arc;
    ///
    /// use mcutt_tokio::rustls::ClientConfig;
    /// use mcutt_tokio::{BrokerUrl, Client, MemoryStore};
    /// use rustls_platform_verifier::ConfigVerifierExt;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let broker: BrokerUrl = "mqtts://broker.example.com".parse()?;
    /// let config = Arc::new(ClientConfig::with_platform_verifier()?);
    ///
    /// let mut client = Client::builder("client-id")
    ///     .store(MemoryStore::new())
    ///     .tls_config(config)
    ///     .build()?;
    /// client.connect(&broker).await?.error_for_code()?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "rustls")]
    pub fn tls_config(self, config: Arc<rustls::ClientConfig>) -> ClientBuilder<T, TlsChosen> {
        self.choose_tls(TlsChosen::with_config(config))
    }

    /// Doesn't use TLS, so **nothing is encrypted**.
    ///
    /// The client can connect only to a `mqtt://` URL, it's an error for a `mqtts://` one.
    pub fn without_tls(self) -> ClientBuilder<T, TlsChosen> {
        self.choose_tls(TlsChosen::without_tls())
    }

    fn choose_tls(self, tls: TlsChosen) -> ClientBuilder<T, TlsChosen> {
        ClientBuilder {
            config: self.config,
            options: self.options,
            store: self.store,
            tls,
        }
    }
}

impl<T> ClientBuilder<T, TlsChosen>
where
    T: AsyncStore,
{
    /// Creates the client, without connecting it.
    ///
    /// # Errors
    ///
    /// If the settings are not valid: the client id, a CONNECT bigger than
    /// [`Options::max_send_size`], or an [`Options::max_receive_size`] too small for the header of a
    /// packet. Also if the store failed, or has the session of another client id.
    ///
    /// The store is dropped on error, so the packets of a [`MemoryStore`](mcutt_store::MemoryStore) are lost. Use
    /// [`Store::session`](mcutt_store::Store::session) to check the client id before this call.
    pub fn build(self) -> Result<Client<T>, Error> {
        Client::create(self.config, self.tls, self.options, self.store)
    }
}
