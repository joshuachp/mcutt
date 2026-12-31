//! Store that keeps the packets in memory.

use alloc::collections::BTreeMap;
use core::num::NonZero;

use mcutt_core::bytes::Error;

use crate::table::{HeapTable, Table};
use crate::{EntryRef, EntryState, Store, StoredPublish};

/// Stores the packets in memory, they are lost when it's dropped.
#[derive(Debug)]
pub struct MemoryStore {
    table: HeapTable,
    /// Only for the PUBLISH.
    messages: BTreeMap<NonZero<u16>, StoredPublish>,
}

impl MemoryStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            table: HeapTable::new(),
            messages: BTreeMap::new(),
        }
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Store for MemoryStore {
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        self.table.reserve()
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        Ok(self.table.state(pkid))
    }

    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        let entry = self.table.state(pkid).and_then(|state| {
            EntryRef::without_message(state).or_else(|| {
                let publish = self.messages.get(&pkid)?;

                Some(EntryRef::Publish(publish.as_publish_ref()))
            })
        });

        Ok(f(entry))
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        self.table.ensure_used(pkid)?;

        match entry {
            EntryRef::Publish(publish) => self.messages.insert(pkid, publish.into()),
            _ => self.messages.remove(&pkid),
        };
        self.table
            .update(pkid, Some(entry.state()), entry.message_len());

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.messages.remove(&pkid);
        self.table.update(pkid, None, 0);

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        let Self { table, messages } = self;

        table.retain(|pkid, state| {
            let keep = f(state);
            if !keep {
                messages.remove(&pkid);
            }

            keep
        });

        Ok(())
    }

    fn unacked<F>(&self, f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        self.table.unacked(f)
    }

    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R,
    {
        Ok(f(self.table.session()))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.table.set_session(client_id)
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.table.is_received(pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.table.insert_received(pkid)
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.table.remove_received(pkid);

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.table.clear_received();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    crate::store_tests!(MemoryStore::new, u16::MAX);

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
