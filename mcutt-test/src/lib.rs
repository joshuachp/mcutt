//! Helpers for the tests of the mcutt crates.
//!
//! The mock broker needs the `broker` feature, so the crates that only use the [`snapshot`] helpers
//! don't have to build the TLS dependencies.

#![allow(missing_docs)]

#[cfg(feature = "broker")]
mod broker;
pub mod snapshot;
#[cfg(feature = "broker")]
mod store;
#[cfg(feature = "broker")]
mod stream;
#[cfg(feature = "broker")]
pub mod tls;

#[cfg(feature = "broker")]
pub use self::broker::*;
#[cfg(feature = "broker")]
pub use self::store::unacked;
