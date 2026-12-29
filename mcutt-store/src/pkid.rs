//! Packet identifiers of the stores that use them as an index.
//!
//! `0` is not a valid identifier, so it's the index + 1.

use core::num::NonZero;

/// Returns the packet identifier for an index.
pub(crate) fn pkid_from_index(idx: u16) -> NonZero<u16> {
    NonZero::<u16>::MIN.saturating_add(idx)
}

/// Returns the index for a packet identifier.
pub(crate) fn index_from_pkid(pkid: NonZero<u16>) -> u16 {
    pkid.get() - 1
}
