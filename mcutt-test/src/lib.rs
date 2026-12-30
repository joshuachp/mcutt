//! Helpers for the tests of the mcutt crates.
//!
//! The mock broker needs the `broker` feature, so the crates that only use the [`snapshot`] helpers
//! don't have to build the TLS dependencies. The `tokio` feature has the same broker for the async clients.

#![allow(missing_docs)]

#[cfg(feature = "tokio")]
mod async_broker;
#[cfg(feature = "broker")]
mod broker;
pub mod snapshot;
#[cfg(feature = "broker")]
mod store;
#[cfg(feature = "broker")]
mod stream;
#[cfg(feature = "broker")]
pub mod tls;

#[cfg(feature = "tokio")]
pub use self::async_broker::*;
#[cfg(feature = "broker")]
pub use self::broker::*;
#[cfg(feature = "broker")]
pub use self::store::unacked;
