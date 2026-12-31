//! Builder of the client.

use core::num::NonZero;

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_time::Duration;
use mcutt_core::bytes::Error;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::KeepAlive;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_session::NeedsStore;

use crate::{BoundedStore, Client};

/// Settings used every time the client connects.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Config<'c> {
    /// The values are validated when the client is created.
    pub(crate) connect: ConnectBuilder<'c>,
    pub(crate) timeout: Duration,
}

/// Builder of a [`Client`], see [`Client::builder`].
///
/// The [store](ClientBuilder::store) must be chosen, it doesn't compile without it. The other
/// settings have a default. The values are borrowed, since they are never copied.
///
/// ```
/// use mcutt_embedded::embassy_sync::blocking_mutex::raw::NoopRawMutex;
/// use mcutt_embedded::{Client, HeaplessStore};
///
/// let client = Client::builder("client-id")
///     .store(HeaplessStore::<8, 64, 512, 8>::new())
///     .build::<NoopRawMutex, 1024, 1024>()?;
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
///
/// ```compile_fail,E0599
/// use mcutt_embedded::embassy_sync::blocking_mutex::raw::NoopRawMutex;
/// use mcutt_embedded::Client;
///
/// let client = Client::builder("client-id")
///     .build::<NoopRawMutex, 1024, 1024>()?;
/// # Ok::<(), mcutt_core::bytes::Error>(())
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct ClientBuilder<'c, T = NeedsStore> {
    config: Config<'c>,
    max_inflight: Option<NonZero<u16>>,
    store: T,
}

impl<'c> ClientBuilder<'c> {
    /// Default for [`ClientBuilder::timeout`].
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

    pub(crate) fn new(client_id: &'c str) -> Self {
        Self {
            config: Config {
                connect: ConnectBuilder::new_unchecked(client_id),
                timeout: Self::DEFAULT_TIMEOUT,
            },
            max_inflight: None,
            store: NeedsStore,
        }
    }

    /// Sets the store that keeps the packets sent until they are acknowledged.
    ///
    /// It can have the packets of a previous client. The PUBLISH and PUBREL packets not acknowledged
    /// are sent again after [`Duplex::connect`](crate::Duplex::connect), with the same identifiers and before any other packet
    /// [MQTT-4.4.0-1]. The packets are discarded with a clean session, if the previous connection had
    /// one [MQTT-3.1.2-6], or if the Server [lost the session](mcutt_store#lost-session). The client id must be the same of the previous client.
    pub fn store<T>(self, store: T) -> ClientBuilder<'c, T>
    where
        T: BoundedStore,
    {
        ClientBuilder {
            config: self.config,
            max_inflight: self.max_inflight,
            store,
        }
    }
}

impl<'c, T> ClientBuilder<'c, T> {
    /// Uses a clean session.
    ///
    /// The Server discards the state of the session when the connection is closed, and the client the
    /// packets not acknowledged when it connects again [MQTT-3.1.2-6]. The application must then publish again
    /// the messages without a PUBACK or PUBREC, see [lost session](mcutt_store#lost-session).
    pub fn clean_session(mut self) -> Self {
        self.config.connect = self.config.connect.clean_session();
        self
    }

    /// Sets the keep alive, the default is 60 seconds.
    ///
    /// It's the longest interval between two packets sent by the client, that sends a PINGREQ when
    /// needed. It's also used to detect a dead connection: it's lost if nothing is received for a
    /// whole keep alive after a PINGREQ, so at most after about twice this value.
    ///
    /// With `0` it's disabled, and a dead connection is not detected.
    pub fn keep_alive(mut self, keep_alive: KeepAlive) -> Self {
        self.config.connect = self.config.connect.keepalive(keep_alive);
        self
    }

    /// Sets the message the Server publishes if the connection is closed without a DISCONNECT.
    pub fn will(mut self, topic: &'c str, message: &'c [u8], qos: Qos, retain: bool) -> Self {
        self.config.connect.will(topic, message, qos, retain);
        self
    }

    /// Sets the username, without a password.
    pub fn username(mut self, username: &'c str) -> Self {
        self.config.connect.username(username);
        self
    }

    /// Sets the username and the password.
    ///
    /// They are sent in clear if the socket doesn't use TLS.
    pub fn username_password(mut self, username: &'c str, password: &'c [u8]) -> Self {
        self.config.connect.username_password(username, password);
        self
    }

    /// Sets how long to wait for the Server, the default is
    /// [10 seconds](ClientBuilder::DEFAULT_TIMEOUT). With [`Duration::MAX`] it waits forever.
    ///
    /// It's for the socket, and then for the CONNACK. It's used only when connecting.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    /// Sets how many PUBLISH with QoS 1 or 2 can be sent and not completely acknowledged.
    ///
    /// The default is the number of packets that can be [stored](BoundedStore::SLOTS), and it can't be
    /// more. With a lower value some identifiers are always free for the SUBSCRIBE and UNSUBSCRIBE
    /// packets.
    pub fn max_inflight(mut self, max: NonZero<u16>) -> Self {
        self.max_inflight = Some(max);
        self
    }
}

impl<'c, T> ClientBuilder<'c, T>
where
    T: BoundedStore,
{
    /// Creates the client, without connecting it.
    ///
    /// The type parameters are:
    ///
    /// - `M`: Protects the state of the client. Use a
    ///   [`NoopRawMutex`](embassy_sync::blocking_mutex::raw::NoopRawMutex) if it's used from a single
    ///   executor, that is almost always the case.
    /// - `RX`: Size of the biggest packet that can be received. A bigger PUBLISH is acknowledged and
    ///   skipped, so the message is lost. For any other packet the connection is closed.
    /// - `TX`: Size of the biggest packet that can be sent. A bigger one is an error, also when it's
    ///   one of the store. It's also the size of the send buffer, so with a bigger one more packets can be
    ///   written together.
    ///
    /// The sizes are for the whole packet, with the fixed header.
    ///
    /// # Errors
    ///
    /// If the settings are not valid, like the client id, or the CONNECT is bigger than `TX`. Without a
    /// clean session, also if the client id is [too long](BoundedStore::MAX_CLIENT_ID) for the store. Also
    /// if a packet stored is bigger than `TX`, or the store has the session of another client id. With a clean session the packets in the store
    /// are not checked, since they are discarded.
    pub fn build<M, const RX: usize, const TX: usize>(
        self,
    ) -> Result<Client<'c, M, T, RX, TX>, Error>
    where
        M: RawMutex,
    {
        let max_inflight = self
            .max_inflight
            .map_or(T::SLOTS, |max| max.get().min(T::SLOTS));
        // Without a slot no identifier can be reserved
        let max_inflight = NonZero::new(max_inflight).unwrap_or(NonZero::<u16>::MIN);

        Client::create(self.config, max_inflight, self.store)
    }
}
