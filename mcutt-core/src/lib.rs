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
//! - `tracing`: Used by the other crates to log with [tracing](https://docs.rs/tracing), that needs an
//!   allocator.
//! - `log`: Used by the other crates to log with [log](https://docs.rs/log).
//! - `defmt`: Implements the `Format` of [defmt](https://docs.rs/defmt) for the errors. The
//!   other crates also use it to log, if `tracing` and `log` are not enabled. Then the build can't have the
//!   sync and tokio clients, the SQLite store and rustls, since they don't support it.
//!
//! Without `std` the crate is `no_std`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod bytes;
#[doc(hidden)]
pub mod logging;
#[cfg(feature = "alloc")]
pub mod slab;
