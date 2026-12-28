//! Encoding and decoding of the MQTT packets.

#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

pub use mcutt_core;

#[cfg(feature = "mqtt_3_1_1")]
pub mod v3;
