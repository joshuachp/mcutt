//! Store that keeps the packets in memory.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZero;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_core::slab::{self, Slab};

use crate::pkid_set::PkidSet;
use crate::{Entry, EntryState, Store};

/// Returns the packet identifier for an index of the slab.
fn pkid_from_index(idx: u16) -> NonZero<u16> {
    NonZero::<u16>::MIN.saturating_add(idx)
}

/// Returns the index of the slab for a packet identifier.
fn index_from_pkid(pkid: NonZero<u16>) -> u16 {
    pkid.get() - 1
}

#[derive(Debug)]
struct Item {
    /// Position in the order the packets were sent.
    seq: u64,
    entry: Entry,
}

/// Stores the packets in memory, they are lost when it's dropped.
#[derive(Debug)]
pub struct MemoryStore {
    /// The packet identifier is the index + 1.
    slab: Slab<Vec<slab::Entry<Item>>>,
    next_seq: u64,
    session: Option<String>,
    received: PkidSet,
}

impl MemoryStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            // Packet identifiers from 1 to 65535
            slab: Slab::new(u16::MAX),
            next_seq: 0,
            session: None,
            received: PkidSet::new(),
        }
    }

    /// Returns the next position in the order.
    fn next_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;

        seq
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Store for MemoryStore {
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        let seq = self.next_seq();

        self.slab
            .insert(|idx| {
                let item = Item {
                    seq,
                    entry: Entry::Reserved,
                };

                (item, pkid_from_index(idx))
            })
            .ok_or(Error::new(
                ErrorKind::OutOfRange,
                "no free packet identifier",
            ))
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        let item = self.slab.get(index_from_pkid(pkid));

        Ok(item.map(|item| item.entry.state()))
    }

    fn get(&self, pkid: NonZero<u16>) -> Result<Option<Cow<'_, Entry>>, Error> {
        let item = self.slab.get(index_from_pkid(pkid));

        Ok(item.map(|item| Cow::Borrowed(&item.entry)))
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: Entry) -> Result<(), Error> {
        let seq = self.next_seq();

        let item = self
            .slab
            .get_mut(index_from_pkid(pkid))
            .ok_or(Error::new(ErrorKind::Invalid, "packet identifier not used"))?;

        *item = Item { seq, entry };

        Ok(())
    }

    fn mark_sent(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        let seq = self.next_seq();

        match self.slab.get_mut(index_from_pkid(pkid)) {
            Some(item) if item.entry.state() == EntryState::Queued => {
                // The placeholder is always replaced
                if let Entry::Queued(publish) = core::mem::replace(&mut item.entry, Entry::Reserved)
                {
                    *item = Item {
                        seq,
                        entry: Entry::Publish(publish),
                    };
                }

                Ok(())
            }
            _ => Err(Error::new(ErrorKind::Invalid, "PUBLISH not queued")),
        }
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.slab.remove(index_from_pkid(pkid));

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        let removed: Vec<u16> = self
            .slab
            .iter()
            .filter(|(_, item)| !f(item.entry.state()))
            .map(|(idx, _)| idx)
            .collect();

        for idx in removed {
            self.slab.remove(idx);
        }

        Ok(())
    }

    fn unacked(&self) -> Result<Vec<NonZero<u16>>, Error> {
        let mut unacked: Vec<_> = self
            .slab
            .iter()
            .filter(|(_, item)| item.entry.state().is_unacked())
            .map(|(idx, item)| (item.seq, pkid_from_index(idx)))
            .collect();

        unacked.sort_unstable();

        Ok(unacked.into_iter().map(|(_, pkid)| pkid).collect())
    }

    fn session(&self) -> Result<Option<Cow<'_, str>>, Error> {
        Ok(self.session.as_deref().map(Cow::Borrowed))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.session = client_id.map(String::from);

        Ok(())
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.received.contains(pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.received.insert(pkid);

        Ok(())
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.received.remove(pkid);

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.received = PkidSet::new();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    crate::conformance::store_tests!(MemoryStore::new);

    #[test]
    fn reuses_the_first_free_identifier() {
        let mut store = MemoryStore::new();

        let first = store.reserve().unwrap();
        assert_eq!(first.get(), 1);
        store.reserve().unwrap();

        store.remove(first).unwrap();
        assert_eq!(store.reserve().unwrap(), first);
    }
}
