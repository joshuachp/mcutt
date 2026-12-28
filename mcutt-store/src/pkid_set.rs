//! Set of packet identifiers.

use alloc::boxed::Box;
use core::num::NonZero;

/// Set of packet identifiers.
#[derive(Debug)]
pub(crate) struct PkidSet {
    bits: Box<[u64; 1024]>,
}

impl PkidSet {
    pub(crate) fn new() -> Self {
        Self {
            bits: Box::new([0; 1024]),
        }
    }

    fn position(pkid: NonZero<u16>) -> (usize, u64) {
        let pkid = usize::from(pkid.get());

        (pkid / 64, 1 << (pkid % 64))
    }

    pub(crate) fn contains(&self, pkid: NonZero<u16>) -> bool {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] & bit != 0
    }

    pub(crate) fn insert(&mut self, pkid: NonZero<u16>) {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] |= bit;
    }

    /// Removes the packet identifier.
    pub(crate) fn remove(&mut self, pkid: NonZero<u16>) {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] &= !bit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_remove() {
        let mut set = PkidSet::new();
        let pkids = [1, 63, 64, 65, u16::MAX].map(|pkid| NonZero::new(pkid).unwrap());

        for pkid in pkids {
            assert!(!set.contains(pkid));
            set.insert(pkid);
            assert!(set.contains(pkid));
        }

        set.remove(pkids[2]);
        assert!(!set.contains(pkids[2]));
        assert!(set.contains(pkids[1]));
        assert!(set.contains(pkids[3]));
    }
}
