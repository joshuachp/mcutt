//! Generic types and traits shared by the mcutt crates.
//!
//! Most applications should use the [mcutt](https://docs.rs/mcutt) crate, that exports this one.
//!
//! - [`bytes`]: the [`Encode`](bytes::Encode) and [`Decode`](bytes::Decode) traits of the packets, where
//!   they are [written](bytes::WriteBytes), and the [`Error`](bytes::Error) returned by all the crates.
//! - `slab`: stores values by index, with the `alloc` feature.
//!
//! # Feature flags
//!
//! - `std` _(default)_: Enables the I/O errors, and writing the packets to any `std::io::Write`. It also
//!   enables `alloc`.
//! - `alloc`: Enables the types that need an allocator.
//!
//! Without `std` the crate is `no_std`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod bytes;
#[cfg(feature = "alloc")]
pub mod slab;
