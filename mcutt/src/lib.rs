//! An MQTT client library, with a sync and an async client, and one for embedded systems.
//!
//! The library is split in different crates, exported by this one:
//!
//! - [`mcutt_sync`]: the sync client, using the [mio](https://docs.rs/mio) sockets.
//! - [`mcutt_tokio`]: the async client, using the [tokio](https://tokio.rs) sockets.
//! - [`mcutt_embedded`]: the async client for embedded systems, that never allocates.
//! - [`mcutt_store`]: storage of the packets waiting for an acknowledgement.
//! - [`mcutt_packets`]: encoding and decoding of the MQTT packets.
//! - [`mcutt_core`]: types and traits shared by the other crates.
//!
//! The sync and tokio clients have the same API, the [embedded](#embedded-client) one is similar. Each
//! one is enabled by a [feature](#feature-flags).
//!
//! [`mcutt_sync`]: https://docs.rs/mcutt-sync
//! [`mcutt_tokio`]: https://docs.rs/mcutt-tokio
//! [`mcutt_embedded`]: https://docs.rs/mcutt-embedded
//! [`mcutt_store`]: https://docs.rs/mcutt-store
//!
//! # Connecting to a broker
//!
//! The client is created by a builder, and then connected with the URL of the broker. Two choices are
//! required, or it doesn't compile:
//!
//! - The store that keeps the packets until they are acknowledged. With a `MemoryStore` they are lost
//!   when the application exits, with an [`SqliteStore`](#persistence) they are not.
//! - If the client uses [TLS](#tls), with `tls_config` or `without_tls`.
//!
//! The settings are kept by the client. When the connection is lost, call `connect` again: the messages
//! with QoS 1 and 2 that were not acknowledged are sent again, unless it uses a clean session.
//!
//! The scheme of the URL selects the transport:
//!
//! | Scheme  | Transport | Default port |
//! | ------- | --------- | ------------ |
//! | `mqtt`  | TCP       | 1883         |
//! | `mqtts` | TLS       | 8883         |
//!
//! The username and password of a URL are not sent by themselves, pass them to the builder:
//!
//! ```
//! # #[cfg(feature = "sync")]
//! # {
//! use mcutt::mcutt_sync::{BrokerUrl, Client, MemoryStore};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let broker: BrokerUrl = "mqtt://user:pass@broker.example.com".parse()?;
//!
//! let mut builder = Client::builder("client-id")
//!     .store(MemoryStore::new())
//!     .without_tls();
//!
//! if let (Some(username), Some(password)) = (broker.username(), broker.password()) {
//!     builder = builder.username_password(username, password);
//! }
//!
//! let client = builder.build()?;
//! # Ok(())
//! # }
//! # main().unwrap();
//! # }
//! ```
//!
//! # Examples
//!
//! Both examples subscribe to a topic, then print and acknowledge the messages received. The packets for
//! the keep alive are sent only while waiting in `recv`, so call it continuously.
//!
//! ## Sync client
//!
//! It needs the `sync` feature, enabled by default.
//!
//! ```no_run
//! # #[cfg(feature = "sync")]
//! # {
//! use mcutt::mcutt_packets::v3::packet::Packet;
//! use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
//! use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
//! use mcutt::mcutt_sync::{BrokerUrl, Client, MemoryStore, Receiver, Sender};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;
//!
//!     let mut client = Client::builder("client-id")
//!         .store(MemoryStore::new())
//!         .without_tls()
//!         .build()?;
//!
//!     let connack = client.connect(&broker)?.error_for_code()?;
//!
//!     // Otherwise the broker still has the subscriptions
//!     if !connack.session_present() {
//!         client.subscribe(&[SubscribeFilter {
//!             topic: "sensors/temperature",
//!             qos: RequestedQos::AtLeastOnce,
//!         }])?;
//!     }
//!
//!     loop {
//!         let ack = match client.recv()? {
//!             Packet::Publish(publish) => {
//!                 println!("{}: {:?}", publish.topic(), publish.payload());
//!
//!                 publish.ack()
//!             }
//!             _ => None,
//!         };
//!
//!         // Acknowledge the message once it's processed
//!         if let Some(ack) = ack {
//!             client.ack(ack)?;
//!         }
//!     }
//! }
//! # }
//! ```
//!
//! ## Tokio client
//!
//! It needs the `tokio` feature. The runtime must have both the I/O and time drivers enabled.
//!
//! ```no_run
//! # #[cfg(feature = "tokio")]
//! # {
//! use mcutt::mcutt_packets::v3::packet::Packet;
//! use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
//! use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
//! use mcutt::mcutt_tokio::{BrokerUrl, Client, MemoryStore, Receiver, Sender};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;
//!
//!     let mut client = Client::builder("client-id")
//!         .store(MemoryStore::new())
//!         .without_tls()
//!         .build()?;
//!
//!     let connack = client.connect(&broker).await?.error_for_code()?;
//!
//!     // Otherwise the broker still has the subscriptions
//!     if !connack.session_present() {
//!         client
//!             .subscribe(&[SubscribeFilter {
//!                 topic: "sensors/temperature",
//!                 qos: RequestedQos::AtLeastOnce,
//!             }])
//!             .await?;
//!     }
//!
//!     loop {
//!         let ack = match client.recv().await? {
//!             Packet::Publish(publish) => {
//!                 println!("{}: {:?}", publish.topic(), publish.payload());
//!
//!                 publish.ack()
//!             }
//!             _ => None,
//!         };
//!
//!         // Acknowledge the message once it's processed
//!         if let Some(ack) = ack {
//!             client.ack(ack).await?;
//!         }
//!     }
//! }
//! # }
//! ```
//!
//! # Embedded client
//!
//! It needs the `embedded` feature, and works without the standard library and without an allocator: the
//! sizes of all the buffers are chosen when it's created. It uses the
//! [embassy](https://embassy.dev) timers, and any socket that implements the `Connector` trait.
//!
//! The `embassy-net` feature has the connector for the TCP sockets of embassy-net, and `embedded-tls` the
//! one for TLS. Without other features, none of the dependencies needs an allocator.
//!
//! ```
//! # #[cfg(feature = "embassy-net")]
//! # {
//! use mcutt::mcutt_embedded::embassy_net::Stack;
//! use mcutt::mcutt_embedded::embassy_sync::blocking_mutex::raw::NoopRawMutex;
//! use mcutt::mcutt_embedded::{Client, HeaplessStore, Receiver, TcpConnector};
//!
//! async fn mqtt(stack: Stack<'_>) -> Result<(), mcutt::mcutt_core::bytes::Error> {
//!     let (mut rx, mut tx) = ([0; 1024], [0; 1024]);
//!     let broker = ("broker.example.com", 1883);
//!     let mut connector = TcpConnector::new(stack, broker, &mut rx, &mut tx);
//!
//!     // Up to 8 messages not acknowledged, with 64 bytes of topic and 512 of payload
//!     let mut client = Client::builder("client-id")
//!         .store(HeaplessStore::<8, 64, 512, 8>::new())
//!         .build::<NoopRawMutex, 1024, 1024>()?;
//!
//!     if let Ok(mut connection) = client.connect(&mut connector).await {
//!         while let Ok(packet) = connection.recv().await {
//!             // Process the packet, and acknowledge it if it's a PUBLISH
//! #           let _ = packet;
//!         }
//!     }
//!
//!     Ok(())
//! }
//! # }
//! ```
//!
//! See the documentation of [`mcutt_embedded`] for the complete examples, that connect again and send
//! messages from the other tasks.
//!
//! # TLS
//!
//! The sync and tokio clients support TLS using [rustls](https://docs.rs/rustls), with the `rustls`
//! feature. The application creates the `ClientConfig` and enables a crypto provider in the features of
//! `rustls`, for example `aws_lc_rs` or `ring`. This one uses the certificates of the system, with
//! [rustls-platform-verifier](https://docs.rs/rustls-platform-verifier):
//!
//! ```no_run
//! # #[cfg(all(feature = "tokio", feature = "rustls"))]
//! # {
//! use std::sync::Arc;
//!
//! use mcutt::mcutt_tokio::rustls::ClientConfig;
//! use mcutt::mcutt_tokio::{BrokerUrl, Client, MemoryStore};
//! use rustls_platform_verifier::ConfigVerifierExt;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let broker: BrokerUrl = "mqtts://broker.example.com".parse()?;
//!     let config = Arc::new(ClientConfig::with_platform_verifier()?);
//!
//!     let mut client = Client::builder("client-id")
//!         .store(MemoryStore::new())
//!         .tls_config(config)
//!         .build()?;
//!
//!     client.connect(&broker).await?.error_for_code()?;
//!
//!     Ok(())
//! }
//! # }
//! ```
//!
//! The certificate of the broker must be valid for the host of the URL. An `mqtts` URL is an error for a
//! client created with `without_tls`. An `mqtt` URL is **never encrypted**, even with `tls_config`.
//!
//! For mutual TLS, set the certificate of the client in the `ClientConfig` using `with_client_auth_cert`.
//! See the [`sync-mtls`](https://github.com/joshuachp/mcutt/tree/main/mcutt/examples/sync-mtls) and
//! [`tokio-mtls`](https://github.com/joshuachp/mcutt/tree/main/mcutt/examples/tokio-mtls) examples.
//!
//! # Persistence
//!
//! With the `sqlite` feature, the messages with QoS 1 and 2 can be stored in an SQLite database. They are
//! sent again after the application restarts, if it uses the same file and client id:
//!
//! ```
//! # #[cfg(all(feature = "sync", feature = "sqlite"))]
//! # {
//! use mcutt::mcutt_store::SqliteStore;
//! use mcutt::mcutt_sync::Client;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("client-id.db");
//! let client = Client::builder("client-id")
//!     .store(SqliteStore::open(path)?)
//!     .without_tls()
//!     .build()?;
//! # Ok(())
//! # }
//! # main().unwrap();
//! # }
//! ```
//!
//! The packet identifiers that were reserved, but not used to publish, are free after a restart. The last
//! messages could be lost if the system loses power, see the documentation of `SqliteStore` to avoid it.
//!
//! # Feature flags
//!
//! - `sync` _(default)_: Enables the sync client, using the [mio](https://docs.rs/mio) sockets.
//! - `tokio`: Enables the async client, using the tokio sockets.
//! - `embedded`: Enables the async client for embedded systems, that never allocates.
//! - `embassy-net`: Enables the TCP connector of the embedded client, using embassy-net.
//! - `embedded-tls`: Enables the TLS connector of the embedded client, using embedded-tls.
//! - `log`: Logs with the [log](https://docs.rs/log) crate in the embedded client. The other ones use
//!   [tracing](https://docs.rs/tracing).
//! - `rustls`: Enables the TLS connections of the sync and tokio clients. It needs `sync` or `tokio`.
//! - `sqlite`: Enables the store that uses an SQLite database. It links the SQLite of the system by
//!   default.
//! - `vendored`: Compiles the native libraries from source, instead of using the ones of the system. It
//!   needs a C compiler, and does nothing if no native library is enabled.
//! - `bindgen`: Generates the bindings of the native libraries while building. It needs `libclang`, and
//!   does nothing if no native library is enabled.
//! - `std`: Enables the features that need the standard library. It's enabled by `sync`, `tokio` and
//!   `sqlite`.
//! - `alloc`: Enables the types that need an allocator, and the store of the packets. It's enabled by
//!   `std`.
//!
//! Without `std` the crate is `no_std`: disable the default features to use only the packets, or the
//! embedded client.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

pub use mcutt_core;
#[cfg(feature = "embedded")]
pub use mcutt_embedded;
pub use mcutt_packets;
#[cfg(feature = "alloc")]
pub use mcutt_store;
#[cfg(feature = "sync")]
pub use mcutt_sync;
#[cfg(feature = "tokio")]
pub use mcutt_tokio;
