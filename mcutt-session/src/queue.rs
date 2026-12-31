//! Queue of the packets to send again.

#[cfg(feature = "alloc")]
use alloc::collections::VecDeque;
use core::fmt::Debug;
use core::num::NonZero;

use mcutt_core::bytes::Error;
#[cfg(feature = "heapless")]
use mcutt_core::bytes::ErrorKind;

/// Packet identifiers, in the order the packets must be sent on a new connection.
pub trait PkidQueue: Default + Debug {
    /// Responses to the packets received that can wait for space in the send buffer.
    ///
    /// No other packet is read when they are more. It's at most 16 without an allocator.
    const MAX_RESPONSES: usize = 16;

    /// Removes all the identifiers.
    fn clear(&mut self);

    /// Adds an identifier after the others.
    ///
    /// # Errors
    ///
    /// If there is no more space. It must have the same size of the store.
    fn push_back(&mut self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Returns the first identifier, without removing it.
    fn front(&self) -> Option<NonZero<u16>>;

    /// Removes the first identifier.
    fn pop_front(&mut self) -> Option<NonZero<u16>>;
}

#[cfg(feature = "alloc")]
impl PkidQueue for VecDeque<NonZero<u16>> {
    const MAX_RESPONSES: usize = 16 * 1024;

    fn clear(&mut self) {
        self.clear();
    }

    fn push_back(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.push_back(pkid);

        Ok(())
    }

    fn front(&self) -> Option<NonZero<u16>> {
        self.front().copied()
    }

    fn pop_front(&mut self) -> Option<NonZero<u16>> {
        self.pop_front()
    }
}

#[cfg(feature = "heapless")]
impl<const N: usize> PkidQueue for heapless::Deque<NonZero<u16>, N> {
    fn clear(&mut self) {
        self.clear();
    }

    fn push_back(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.push_back(pkid).map_err(|_| {
            Error::new(
                ErrorKind::NotEnoughSpace,
                "to send again the packets stored",
            )
        })
    }

    fn front(&self) -> Option<NonZero<u16>> {
        self.front().copied()
    }

    fn pop_front(&mut self) -> Option<NonZero<u16>> {
        self.pop_front()
    }
}
