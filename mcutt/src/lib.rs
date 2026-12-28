//! MQTT client implementation.

#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

pub use mcutt_core;
pub use mcutt_packets;

#[cfg(feature = "sync")]
pub mod sync;
#[cfg(feature = "sync")]
mod sys;
