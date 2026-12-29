//! Helpers for the stores of the packets.

use std::num::NonZero;

use mcutt_store::Store;

/// Returns the identifiers of the packets not acknowledged.
pub fn unacked(store: &impl Store) -> Vec<NonZero<u16>> {
    let mut unacked = Vec::new();
    store
        .unacked(|pkid| {
            unacked.push(pkid);
            Ok(())
        })
        .expect("the store works");

    unacked
}
