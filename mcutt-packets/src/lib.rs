//! Encoding and decoding of the MQTT packets.
//!
//! It has no I/O, so it can be used with any transport. For a complete client see the
//! [mcutt](https://docs.rs/mcutt) crate.
//!
//! The packets are from the point of view of a client:
//!
//! - The ones it sends are created by a builder, like the `PublishBuilder`. They are written with the
//!   [`Encode`](mcutt_core::bytes::Encode) trait.
//! - The ones it receives are parsed by `Packet`, with the [`Decode`](mcutt_core::bytes::Decode) trait. They
//!   borrow the buffer. The packets that only a Server receives are an error, like a CONNECT.
//!
//! A PUBLISH can be both sent and received:
//!
//! ```
//! # #[cfg(feature = "mqtt_3_1_1")]
//! # {
//! use mcutt_packets::mcutt_core::bytes::{Decode, Encode, SliceWriter};
//! use mcutt_packets::v3::packet::Packet;
//! use mcutt_packets::v3::publish::Publish;
//! use mcutt_packets::v3::publish::builder::PublishBuilder;
//!
//! # fn main() -> Result<(), mcutt_packets::mcutt_core::bytes::Error> {
//! let mut buf = [0; 64];
//!
//! let publish = PublishBuilder::new("sensors/temperature", b"21.5");
//! let written = Publish::write_sync(&mut SliceWriter::new(&mut buf), &publish)?;
//!
//! // The rest are the bytes of the next packets
//! let (packet, rest) = Packet::parse(&buf[..written])?;
//! assert!(rest.is_empty());
//!
//! let Packet::Publish(publish) = packet else {
//!     panic!("it's a PUBLISH");
//! };
//! assert_eq!(publish.topic(), "sensors/temperature");
//! assert_eq!(publish.payload(), b"21.5");
//! # Ok(())
//! # }
//! # main().unwrap();
//! # }
//! ```
//!
//! # Feature flags
//!
//! - `mqtt_3_1_1` _(default)_: Enables the packets of the `v3` module.
//! - `std` _(default)_: Enables the features that need the standard library, like writing the packets to any
//!   `std::io::Write`. It also enables `alloc`.
//! - `alloc`: Enables the features that need an allocator.
//! - `defmt`: Implements the `Format` of [defmt](https://docs.rs/defmt) for the packets.
//!
//! Without `std` the crate is `no_std`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

pub use mcutt_core;

#[cfg(feature = "mqtt_3_1_1")]
pub mod v3;
