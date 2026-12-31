//! Tests of the behaviour required by [`Store`], for all the implementations.
//!
//! They are also used by the stores in the other crates, with the `conformance` feature.

#![allow(missing_docs, clippy::missing_panics_doc, clippy::must_use_candidate)]

#[cfg(any(feature = "alloc", feature = "heapless"))]
use core::cell::RefCell;
use core::num::NonZero;
use core::task::{Context, Poll, Waker};
use std::collections::HashSet;
use std::string::String;
use std::vec::Vec;

#[cfg(any(feature = "alloc", feature = "heapless"))]
use mcutt_core::bytes::Error;
use mcutt_core::bytes::ErrorKind;
#[cfg(test)]
use pretty_assertions::assert_eq;

#[cfg(feature = "heapless")]
use crate::asynchronous::local;
#[cfg(feature = "alloc")]
use crate::asynchronous::send;
#[cfg(any(feature = "alloc", feature = "heapless"))]
use crate::table::{Slot, Stored};
use crate::{EntryRef, EntryState, PublishRef, Store, StoredQos};

/// Polls a future until it's ready.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());

    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

/// Uses the two parts of an async store as a [`Store`], doing the I/O immediately like a client.
macro_rules! driven {
    ($(#[$attr:meta])* $name:ident, $module:ident, |$records:ident, $pkid:ident, $f:ident| $read:expr, $new:item) => {
        $(#[$attr])*
        #[derive(Debug)]
        pub struct $name<I, T> {
            index: I,
            records: RefCell<T>,
        }

        $(#[$attr])*
        impl<I: Store, T: $module::Records> $name<I, T> {
            $new

            /// Discards everything and starts a new session.
            pub fn reset(&mut self, client_id: Option<&str>) {
                block_on($module::Records::reset(self.records.get_mut(), client_id)).unwrap();

                self.index.slots_mut().unwrap().clear_stored();
                reset(&mut self.index, client_id);
            }

            /// Removes the packets of the identifiers that are free.
            fn remove_stale(&mut self) -> Result<(), Error> {
                while let Some(pkid) = self.index.slots().unwrap().next_stale() {
                    block_on($module::Records::remove(self.records.get_mut(), pkid))?;
                    self.index.slots_mut().unwrap().set_stored(pkid, Stored::Nothing);
                }

                Ok(())
            }
        }

        $(#[$attr])*
        impl<I: Store, T: $module::Records> Store for $name<I, T> {
            fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
                self.index.reserve()
            }

            fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
                self.index.state(pkid)
            }

            fn get<F, R>(&self, $pkid: NonZero<u16>, $f: F) -> Result<R, Error>
            where
                F: FnOnce(Option<EntryRef<'_>>) -> R,
            {
                match self.index.state($pkid)? {
                    Some(EntryState::PubAck | EntryState::PubRec) => {
                        let mut records = self.records.borrow_mut();
                        let $records = &mut *records;

                        block_on(async { $read })
                    }
                    _ => self.index.get($pkid, $f),
                }
            }

            fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
                if self.index.state(pkid)?.is_none() {
                    return self.index.set(pkid, entry);
                }

                let stored = match entry {
                    EntryRef::Publish(publish) => {
                        let slots = self.index.slots_mut().unwrap();
                        let seq = slots.take_seq();
                        let slot = slots.slot(pkid);
                        slots.set_slot(pkid, Slot { seq, ..slot });

                        block_on($module::Records::write(self.records.get_mut(), pkid, seq, publish))?;
                        self.index.set(pkid, entry)?;

                        Stored::Other
                    }
                    EntryRef::PubRel => {
                        self.index.set(pkid, entry)?;
                        let seq = self.index.slots().unwrap().slot(pkid).seq;
                        block_on($module::Records::write_pubrel(self.records.get_mut(), pkid, seq))?;

                        Stored::PubRel
                    }
                    _ => {
                        self.index.set(pkid, entry)?;
                        block_on($module::Records::remove(self.records.get_mut(), pkid))?;

                        Stored::Nothing
                    }
                };
                self.index.slots_mut().unwrap().set_stored(pkid, stored);

                Ok(())
            }

            fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
                self.index.remove(pkid)?;

                self.remove_stale()
            }

            fn retain<F>(&mut self, f: F) -> Result<(), Error>
            where
                F: FnMut(EntryState) -> bool,
            {
                self.index.retain(f)?;

                self.remove_stale()
            }

            fn unacked<F>(&self, f: F) -> Result<(), Error>
            where
                F: FnMut(NonZero<u16>) -> Result<(), Error>,
            {
                self.index.unacked(f)
            }

            fn session<F, R>(&self, f: F) -> Result<R, Error>
            where
                F: FnOnce(Option<&str>) -> R,
            {
                self.index.session(f)
            }

            /// Only the client id, it's always changed by a reset in the clients.
            fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
                self.index.set_session(client_id)
            }

            fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
                self.index.is_received(pkid)
            }

            fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
                self.index.insert_received(pkid)?;

                block_on($module::Records::insert_received(self.records.get_mut(), pkid))
            }

            fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
                self.index.remove_received(pkid)?;

                block_on($module::Records::remove_received(self.records.get_mut(), pkid))
            }

            fn clear_received(&mut self) -> Result<(), Error> {
                self.index.clear_received()
            }
        }
    };
}

driven!(
    #[cfg(feature = "alloc")]
    Driven,
    send,
    |records, pkid, f| {
        let publish = send::Records::read(records, pkid).await?;

        Ok(f(Some(EntryRef::Publish(publish.as_publish_ref()))))
    },
    pub fn new<S>(store: S) -> Self
    where
        S: send::AsyncStore<Index = I, Records = T>,
    {
        let (index, records) = store.into_parts();

        Self {
            index,
            records: RefCell::new(records),
        }
    }
);

driven!(
    #[cfg(feature = "heapless")]
    LocalDriven,
    local,
    |records, pkid, f| {
        local::Records::read(records, pkid, |publish| f(Some(EntryRef::Publish(publish)))).await
    },
    pub fn new((index, records): (I, T)) -> Self {
        Self {
            index,
            records: RefCell::new(records),
        }
    }
);

/// Declares the tests for a store, with a function that creates an empty one and how many identifiers
/// it can reserve.
#[doc(hidden)]
#[macro_export]
macro_rules! store_tests {
    ($new:expr, $capacity:expr) => {
        $crate::store_tests!(@tests $new,
            reserved_until_removed,
            set_replaces_the_entry,
            unacked_in_the_order_sent,
            received_and_session,
            retain_removes_the_others,
        );

        #[test]
        fn errors_when_all_the_identifiers_are_in_use() {
            $crate::conformance::errors_when_all_the_identifiers_are_in_use(($new)(), $capacity);
        }
    };
    (@tests $new:expr, $($name:ident,)*) => {
        $(
            #[test]
            fn $name() {
                $crate::conformance::$name(($new)());
            }
        )*
    };
}

const PUBLISH: EntryRef<'static> = EntryRef::Publish(PublishRef {
    topic: "a/b",
    payload: b"payload",
    qos: StoredQos::ExactlyOnce,
    retain: false,
});

/// Returns the identifiers not acknowledged.
pub fn unacked(store: &impl Store) -> Vec<NonZero<u16>> {
    let mut unacked = Vec::new();
    store
        .unacked(|pkid| {
            unacked.push(pkid);
            Ok(())
        })
        .unwrap();

    unacked
}

/// Returns a copy of the client id.
pub fn session(store: &impl Store) -> Option<String> {
    store
        .session(|client_id| client_id.map(String::from))
        .unwrap()
}

/// Discards everything and starts a new session, only the identifiers reserved are kept.
pub fn reset(store: &mut impl Store, client_id: Option<&str>) {
    store.retain(|state| state == EntryState::Reserved).unwrap();
    store.clear_received().unwrap();
    store.set_session(client_id).unwrap();
}

/// Everything that is kept after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// In order, with the debug format of the entry.
    pub packets: Vec<(NonZero<u16>, String)>,
    pub session: Option<String>,
    /// Only the first identifiers.
    pub received: Vec<u16>,
}

pub fn snapshot(store: &impl Store) -> Snapshot {
    let debug = |pkid| store.get(pkid, |entry| std::format!("{entry:?}")).unwrap();

    Snapshot {
        packets: unacked(store)
            .into_iter()
            .map(|pkid| (pkid, debug(pkid)))
            .collect(),
        session: session(store),
        received: (1..100)
            .filter(|id| store.is_received(NonZero::new(*id).unwrap()).unwrap())
            .collect(),
    }
}

/// Returns a copy of an entry.
#[cfg(feature = "sqlite")]
pub fn entry(store: &impl Store, pkid: NonZero<u16>) -> Option<crate::Entry> {
    store.get(pkid, |entry| entry.map(Into::into)).unwrap()
}

/// Checks an entry, without copying it.
fn assert_entry(store: &impl Store, pkid: NonZero<u16>, exp: Option<EntryRef<'_>>) {
    store.get(pkid, |entry| assert_eq!(entry, exp)).unwrap();
}

pub fn reserved_until_removed(mut store: impl Store) {
    let first = store.reserve().unwrap();
    assert_eq!(store.state(first).unwrap(), Some(EntryState::Reserved));

    let second = store.reserve().unwrap();
    assert_ne!(first, second);

    store.remove(first).unwrap();
    assert_eq!(store.state(first).unwrap(), None);
    assert_ne!(store.reserve().unwrap(), second);
}

pub fn set_replaces_the_entry(mut store: impl Store) {
    let pkid = store.reserve().unwrap();

    store.set(pkid, PUBLISH).unwrap();
    assert_eq!(store.state(pkid).unwrap(), Some(EntryState::PubRec));
    assert_entry(&store, pkid, Some(PUBLISH));

    store.remove(pkid).unwrap();
    let err = store.set(pkid, PUBLISH).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);
}

pub fn errors_when_all_the_identifiers_are_in_use(mut store: impl Store, capacity: u16) {
    let pkids: HashSet<_> = (0..capacity).map(|_| store.reserve().unwrap()).collect();
    assert_eq!(pkids.len(), usize::from(capacity));

    let err = store.reserve().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::OutOfRange);

    // The only one free
    let pkid = NonZero::new(capacity / 2).unwrap();
    store.remove(pkid).unwrap();
    assert_eq!(store.reserve().unwrap(), pkid);
}

pub fn unacked_in_the_order_sent(mut store: impl Store) {
    let pkids: [_; 5] = std::array::from_fn(|_| store.reserve().unwrap());

    store.set(pkids[3], PUBLISH).unwrap();
    store.set(pkids[1], PUBLISH).unwrap();
    store.set(pkids[0], PUBLISH).unwrap();
    store.set(pkids[4], EntryRef::Subscribe).unwrap();

    // pkids[2] is only reserved
    assert_eq!(unacked(&store), [pkids[3], pkids[1], pkids[0]]);

    store.set(pkids[3], EntryRef::PubRel).unwrap();
    assert_eq!(unacked(&store), [pkids[1], pkids[0], pkids[3]]);
}

pub fn received_and_session(mut store: impl Store) {
    let pkid = store.reserve().unwrap();

    assert!(!store.is_received(pkid).unwrap());
    store.insert_received(pkid).unwrap();
    assert!(store.is_received(pkid).unwrap());
    store.clear_received().unwrap();
    assert!(!store.is_received(pkid).unwrap());

    assert_eq!(session(&store), None);
    store.set_session(Some("id")).unwrap();
    assert_eq!(session(&store).as_deref(), Some("id"));
    store.set_session(None).unwrap();
    assert_eq!(session(&store), None);
}

pub fn retain_removes_the_others(mut store: impl Store) {
    let reserved = store.reserve().unwrap();
    let sent = store.reserve().unwrap();
    store.set(sent, PUBLISH).unwrap();

    store.retain(|state| state == EntryState::Reserved).unwrap();

    assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
    assert_eq!(store.state(sent).unwrap(), None);
}
