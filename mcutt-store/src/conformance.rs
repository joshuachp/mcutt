//! Tests of the behaviour required by [`Store`], for all the implementations.

use core::num::NonZero;
use std::collections::HashSet;

use mcutt_core::bytes::ErrorKind;
use pretty_assertions::assert_eq;

use crate::{EntryRef, EntryState, PublishRef, Store, StoredQos};

/// Declares the tests for a store, with a function that creates an empty one and how many identifiers
/// it can reserve.
macro_rules! store_tests {
    ($new:expr, $capacity:expr) => {
        $crate::conformance::store_tests!(@tests $new,
            reserved_until_removed,
            set_replaces_the_entry,
            unacked_in_the_order_sent,
            mark_sent_only_if_queued,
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

pub(crate) use store_tests;

const MESSAGE: PublishRef<'static> = PublishRef {
    topic: "a/b",
    payload: b"payload",
    qos: StoredQos::ExactlyOnce,
    retain: false,
};

const PUBLISH: EntryRef<'static> = EntryRef::Publish(MESSAGE);

/// Returns the identifiers not acknowledged.
pub(crate) fn unacked(store: &impl Store) -> Vec<NonZero<u16>> {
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
pub(crate) fn session(store: &impl Store) -> Option<String> {
    store
        .session(|client_id| client_id.map(String::from))
        .unwrap()
}

/// Returns a copy of an entry.
#[cfg(feature = "sqlite")]
pub(crate) fn entry(store: &impl Store, pkid: NonZero<u16>) -> Option<crate::Entry> {
    store.get(pkid, |entry| entry.map(Into::into)).unwrap()
}

/// Checks an entry, without copying it.
fn assert_entry(store: &impl Store, pkid: NonZero<u16>, exp: Option<EntryRef<'_>>) {
    store.get(pkid, |entry| assert_eq!(entry, exp)).unwrap();
}

pub(crate) fn reserved_until_removed(mut store: impl Store) {
    let first = store.reserve().unwrap();
    assert_eq!(store.state(first).unwrap(), Some(EntryState::Reserved));

    let second = store.reserve().unwrap();
    assert_ne!(first, second);

    store.remove(first).unwrap();
    assert_eq!(store.state(first).unwrap(), None);
    assert_ne!(store.reserve().unwrap(), second);
}

pub(crate) fn set_replaces_the_entry(mut store: impl Store) {
    let pkid = store.reserve().unwrap();

    store.set(pkid, PUBLISH).unwrap();
    assert_eq!(store.state(pkid).unwrap(), Some(EntryState::PubRec));
    assert_entry(&store, pkid, Some(PUBLISH));

    store.remove(pkid).unwrap();
    let err = store.set(pkid, PUBLISH).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);
}

pub(crate) fn errors_when_all_the_identifiers_are_in_use(mut store: impl Store, capacity: u16) {
    let pkids: HashSet<_> = (0..capacity).map(|_| store.reserve().unwrap()).collect();
    assert_eq!(pkids.len(), usize::from(capacity));

    let err = store.reserve().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::OutOfRange);

    // The only one free
    let pkid = NonZero::new(capacity / 2).unwrap();
    store.remove(pkid).unwrap();
    assert_eq!(store.reserve().unwrap(), pkid);
}

pub(crate) fn unacked_in_the_order_sent(mut store: impl Store) {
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

pub(crate) fn mark_sent_only_if_queued(mut store: impl Store) {
    let [first, second] = std::array::from_fn(|_| store.reserve().unwrap());

    // Unknown, reserved and already sent
    assert!(store.mark_sent(NonZero::<u16>::MAX).is_err());
    assert!(store.mark_sent(first).is_err());
    assert_eq!(store.state(first).unwrap(), Some(EntryState::Reserved));

    store.set(first, EntryRef::Queued(MESSAGE)).unwrap();
    store.set(second, EntryRef::Queued(MESSAGE)).unwrap();
    assert_eq!(store.state(first).unwrap(), Some(EntryState::Queued));
    assert_eq!(unacked(&store), [first, second]);

    store.mark_sent(first).unwrap();
    assert_entry(&store, first, Some(PUBLISH));
    assert_eq!(unacked(&store), [second, first]);
    assert!(store.mark_sent(first).is_err());
}

pub(crate) fn received_and_session(mut store: impl Store) {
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

pub(crate) fn retain_removes_the_others(mut store: impl Store) {
    let reserved = store.reserve().unwrap();
    let sent = store.reserve().unwrap();
    store.set(sent, PUBLISH).unwrap();

    store.retain(|state| state == EntryState::Reserved).unwrap();

    assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
    assert_eq!(store.state(sent).unwrap(), None);
}
