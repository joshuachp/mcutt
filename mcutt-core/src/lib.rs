//! Generic types and traits shared by the mcutt crates.

#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod bytes;
#[cfg(feature = "alloc")]
pub mod slab;
#[cfg(any(test, feature = "__test-utils"))]
#[doc(hidden)]
pub mod test_utils;
