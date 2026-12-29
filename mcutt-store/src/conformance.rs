//! Tests of the behaviour required by [`Store`], for all the implementations.

use core::num::NonZero;
use std::collections::HashSet;

use mcutt_core::bytes::ErrorKind;
use pretty_assertions::assert_eq;

use crate::{Entry, EntryState, Store, StoredPublish, StoredQos};

/// Declares the tests for a store, with a function that creates an empty one.
macro_rules! store_tests {
    ($new:expr) => {
        $crate::conformance::store_tests!(@tests $new,
            reserved_until_removed,
            set_replaces_the_entry,
            errors_when_all_the_identifiers_are_in_use,
            unacked_in_the_order_sent,
            mark_sent_only_if_queued,
            received_and_session,
            retain_removes_the_others,
        );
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

fn stored() -> StoredPublish {
    StoredPublish {
        topic: "a/b".into(),
        payload: b"payload".to_vec(),
        qos: StoredQos::ExactlyOnce,
        retain: false,
    }
}

fn publish() -> Entry {
    Entry::Publish(stored())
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

    store.set(pkid, publish()).unwrap();
    assert_eq!(store.state(pkid).unwrap(), Some(EntryState::PubRec));
    assert_eq!(store.get(pkid).unwrap().as_deref(), Some(&publish()));

    store.remove(pkid).unwrap();
    let err = store.set(pkid, publish()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);
}

pub(crate) fn errors_when_all_the_identifiers_are_in_use(mut store: impl Store) {
    let pkids: HashSet<_> = (1..=u16::MAX).map(|_| store.reserve().unwrap()).collect();
    assert_eq!(pkids.len(), usize::from(u16::MAX));

    let err = store.reserve().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::OutOfRange);

    // The only one free
    let pkid = NonZero::new(300).unwrap();
    store.remove(pkid).unwrap();
    assert_eq!(store.reserve().unwrap(), pkid);
}

pub(crate) fn unacked_in_the_order_sent(mut store: impl Store) {
    let pkids: [_; 5] = std::array::from_fn(|_| store.reserve().unwrap());

    store.set(pkids[3], publish()).unwrap();
    store.set(pkids[1], publish()).unwrap();
    store.set(pkids[0], publish()).unwrap();
    store.set(pkids[4], Entry::Subscribe).unwrap();

    // pkids[2] is only reserved
    assert_eq!(store.unacked().unwrap(), [pkids[3], pkids[1], pkids[0]]);

    store.set(pkids[3], Entry::PubRel).unwrap();
    assert_eq!(store.unacked().unwrap(), [pkids[1], pkids[0], pkids[3]]);
}

pub(crate) fn mark_sent_only_if_queued(mut store: impl Store) {
    let [first, second] = std::array::from_fn(|_| store.reserve().unwrap());

    // Unknown, reserved and already sent
    assert!(store.mark_sent(NonZero::<u16>::MAX).is_err());
    assert!(store.mark_sent(first).is_err());
    assert_eq!(store.state(first).unwrap(), Some(EntryState::Reserved));

    store.set(first, Entry::Queued(stored())).unwrap();
    store.set(second, Entry::Queued(stored())).unwrap();
    assert_eq!(store.state(first).unwrap(), Some(EntryState::Queued));
    assert_eq!(store.unacked().unwrap(), [first, second]);

    store.mark_sent(first).unwrap();
    assert_eq!(store.get(first).unwrap().as_deref(), Some(&publish()));
    assert_eq!(store.unacked().unwrap(), [second, first]);
    assert!(store.mark_sent(first).is_err());
}

pub(crate) fn received_and_session(mut store: impl Store) {
    let pkid = store.reserve().unwrap();

    assert!(!store.is_received(pkid).unwrap());
    store.insert_received(pkid).unwrap();
    assert!(store.is_received(pkid).unwrap());
    store.clear_received().unwrap();
    assert!(!store.is_received(pkid).unwrap());

    assert_eq!(store.session().unwrap(), None);
    store.set_session(Some("id")).unwrap();
    assert_eq!(store.session().unwrap().as_deref(), Some("id"));
    store.set_session(None).unwrap();
    assert_eq!(store.session().unwrap(), None);
}

pub(crate) fn retain_removes_the_others(mut store: impl Store) {
    let reserved = store.reserve().unwrap();
    let sent = store.reserve().unwrap();
    store.set(sent, publish()).unwrap();

    store.retain(|state| state == EntryState::Reserved).unwrap();

    assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
    assert_eq!(store.state(sent).unwrap(), None);
}
