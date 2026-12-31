//! Operations on the records of an async store.
//!
//! The index of the store is in the [`ClientState`](crate::client::ClientState), and it's always updated immediately.
//! The operations are the differences with what is stored, so there is no queue of them: one that failed or was
//! cancelled is just still to be done.

use core::num::NonZero;

use mcutt_core::bytes::Error;
use mcutt_store::table::{Slots, Stored};
use mcutt_store::{EntryState, PublishRef, Store};

use crate::client::Position;

/// Operation to do on the records, without the state locked.
///
/// See [`ClientState::next_operation`](crate::client::ClientState::next_operation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use = "the next operations wait for this one"]
pub enum Operation {
    /// Write a PUBREL, with its position in the order.
    WritePubRel {
        /// Identifier of the packet.
        pkid: NonZero<u16>,
        /// Position in the order.
        seq: u64,
    },
    /// Remove a packet.
    Remove(NonZero<u16>),
    /// Add the identifier of a PUBLISH received.
    InsertReceived(NonZero<u16>),
    /// Remove the identifier of a PUBLISH received.
    RemoveReceived(NonZero<u16>),
    /// Read a PUBLISH to send it again.
    Read(NonZero<u16>),
}

/// PUBLISH to write in the records before it's sent.
///
/// See [`ClientState::poll_publish_started`](crate::client::ClientState::poll_publish_started).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use = "the next operations wait for this one"]
pub struct ToStore<'a> {
    /// Identifier of the packet.
    pub pkid: NonZero<u16>,
    /// Position in the order.
    pub seq: u64,
    /// The packet.
    pub publish: PublishRef<'a>,
}

/// What to do with a PUBLISH.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Started<'a> {
    /// It's in the buffer.
    Added(Position),
    Store(ToStore<'a>),
}

/// Operation in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    Operation(Operation),
    /// The size of the packet is reserved in the buffer.
    Publish {
        pkid: NonZero<u16>,
        len: usize,
        /// What was stored before it.
        stored: Stored,
    },
    /// The session is discarded.
    Reset,
}

/// Returns the operation to write a PUBREL, if it's not already stored.
pub(crate) fn write_pubrel(slots: &dyn Slots, pkid: NonZero<u16>) -> Option<Operation> {
    let slot = slots.slot(pkid);

    (slot.state == Some(EntryState::PubComp) && slot.stored != Stored::PubRel).then_some(
        Operation::WritePubRel {
            pkid,
            seq: slot.seq,
        },
    )
}

/// Updates the slots after an operation that didn't fail.
pub(crate) fn finish(slots: &mut dyn Slots, operation: Operation) {
    match operation {
        Operation::WritePubRel { pkid, .. } => slots.set_stored(pkid, Stored::PubRel),
        Operation::Remove(pkid) => slots.set_stored(pkid, Stored::Nothing),
        Operation::InsertReceived(_) | Operation::RemoveReceived(_) | Operation::Read(_) => {}
    }
}

/// Returns the next change that is not stored yet, for an index that is not used by a client anymore.
///
/// Call [`finish_change`] if it doesn't fail. Otherwise the packet is only sent again.
///
/// # Errors
///
/// If the index failed.
pub fn next_change<T: Store>(index: &T) -> Result<Option<Operation>, Error> {
    let Some(slots) = index.slots() else {
        return Ok(None);
    };
    if let Some(pkid) = slots.next_stale() {
        return Ok(Some(Operation::Remove(pkid)));
    }

    let mut change = None;
    index.unacked(|pkid| {
        change = change.or_else(|| write_pubrel(slots, pkid));

        Ok(())
    })?;

    Ok(change)
}

/// Updates the index after a change was stored, see [`next_change`].
pub fn finish_change<T: Store>(index: &mut T, change: Operation) {
    if let Some(slots) = index.slots_mut() {
        finish(slots, change);
    }
}
