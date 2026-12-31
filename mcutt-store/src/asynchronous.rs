//! Stores with operations that have to wait, for the async clients.
//!
//! The state of the client is never locked while one of them works, so a slow store doesn't block the other
//! tasks. A store has two parts:
//!
//! - An index in RAM with the state of the packet identifiers, that is always ready. It's an [`Index`], filled with
//!   the packets that are already stored.
//! - The `Records`, that do the I/O. The client calls them after the index is updated, and it sends a packet only
//!   when what it needs is stored.
//!
//! There are two versions of the traits: [`send`] for the clients that can use more threads, and [`local`] for the
//! ones that never allocate.
//!
//! A [`Store`] in memory, that never waits, can be used as the index. Then its [`NoRecords`] are never called.
//!
//! # When the operations are done
//!
//! There is only one at a time. A packet that needs one is sent after it's done:
//!
//! | Operation | When | Then |
//! | --------- | ---- | ---- |
//! | `write` | `publish` with QoS 1 or 2 | The PUBLISH is sent |
//! | `write_pubrel` | PUBREC handled by the application | The PUBREL is sent |
//! | `insert_received` | `ack` of a PUBLISH with QoS 2 | The PUBREC is sent |
//! | `remove_received` | PUBREL received | The PUBCOMP is sent |
//! | `remove` | PUBACK or PUBCOMP handled | Nothing, the identifier is already free |
//! | `read` | Connected and the Server has the session, once for each PUBLISH | The PUBLISH is sent again |
//! | `reset` | Connected and the session is lost or clean | `connect` returns |
//!
//! If `write` fails nothing is sent, and `publish` returns the error. For all the other ones the connection is lost
//! and `recv` or `connect` return the error. The operation is done again on the next connection, if it's still needed.
//!
//! # Custom stores
//!
//! For example, a store for the tokio client that keeps the packets in a remote database:
//!
//! ```
//! # #[cfg(feature = "alloc")]
//! # mod example {
//! use std::num::NonZero;
//!
//! use mcutt_core::bytes::{Error, ErrorKind};
//! use mcutt_store::asynchronous::Index;
//! use mcutt_store::asynchronous::send::{AsyncStore, Records};
//! use mcutt_store::table::{HeapTable, Slot, Table};
//! use mcutt_store::{EntryRef, PublishRef, StoredPublish};
//! # use std::collections::{BTreeMap, BTreeSet};
//! # #[derive(Default)]
//! # pub struct Database {
//! #     packets: BTreeMap<u16, (u64, Option<StoredPublish>)>,
//! #     received: BTreeSet<u16>,
//! #     client_id: Option<String>,
//! # }
//! # impl Database {
//! #     async fn set(&mut self, id: u16, seq: u64, message: Option<StoredPublish>) -> Result<(), Error> {
//! #         self.packets.insert(id, (seq, message));
//! #         Ok(())
//! #     }
//! #     async fn message(&mut self, id: u16) -> Option<StoredPublish> { self.packets.get(&id)?.1.clone() }
//! #     async fn remove(&mut self, id: u16) -> Result<(), Error> { self.packets.remove(&id); Ok(()) }
//! #     async fn set_received(&mut self, id: u16, received: bool) -> Result<(), Error> {
//! #         if received { self.received.insert(id); } else { self.received.remove(&id); }
//! #         Ok(())
//! #     }
//! #     async fn reset(&mut self, client_id: Option<&str>) -> Result<(), Error> {
//! #         *self = Self { client_id: client_id.map(String::from), ..Self::default() };
//! #         Ok(())
//! #     }
//! #     async fn load(&self) -> Result<(Vec<(NonZero<u16>, u64, Option<StoredPublish>)>, Vec<NonZero<u16>>, Option<String>), Error> {
//! #         let mut packets: Vec<_> = self.packets.iter()
//! #             .map(|(id, (seq, message))| (NonZero::new(*id).unwrap(), *seq, message.clone())).collect();
//! #         packets.sort_by_key(|(_, seq, _)| *seq);
//! #         Ok((packets, self.received.iter().filter_map(|id| NonZero::new(*id)).collect(), self.client_id.clone()))
//! #     }
//! # }
//!
//! pub struct RemoteStore {
//!     index: Index<HeapTable>,
//!     database: Database,
//! }
//!
//! impl RemoteStore {
//!     /// Fills the index with what is in the database.
//!     pub async fn open(database: Database) -> Result<Self, Error> {
//!         // The packets are in the order of their position
//!         let (packets, received, client_id) = database.load().await?;
//!
//!         let packets = packets.into_iter().map(|(pkid, seq, message)| {
//!             let entry = match &message {
//!                 Some(message) => EntryRef::Publish(message.as_publish_ref()),
//!                 None => EntryRef::PubRel,
//!             };
//!
//!             (pkid, Slot::synced(Some(entry.state()), seq, entry.message_len()))
//!         });
//!         let mut table = HeapTable::with_packets(packets);
//!         for pkid in received {
//!             table.insert_received(pkid)?;
//!         }
//!         table.set_session(client_id.as_deref())?;
//!
//!         let index = Index::new(table);
//!
//!         Ok(Self { index, database })
//!     }
//! }
//!
//! impl AsyncStore for RemoteStore {
//!     type Index = Index<HeapTable>;
//!     type Records = Database;
//!
//!     fn into_parts(self) -> (Self::Index, Database) {
//!         (self.index, self.database)
//!     }
//!
//!     fn from_parts(index: Self::Index, database: Database) -> Self {
//!         Self { index, database }
//!     }
//! }
//!
//! impl Records for Database {
//!     async fn write(
//!         &mut self,
//!         pkid: NonZero<u16>,
//!         seq: u64,
//!         publish: PublishRef<'_>,
//!     ) -> Result<(), Error> {
//!         self.set(pkid.get(), seq, Some(publish.into())).await
//!     }
//!
//!     async fn write_pubrel(&mut self, pkid: NonZero<u16>, seq: u64) -> Result<(), Error> {
//!         self.set(pkid.get(), seq, None).await
//!     }
//!
//!     async fn read(&mut self, pkid: NonZero<u16>) -> Result<StoredPublish, Error> {
//!         self.message(pkid.get())
//!             .await
//!             .ok_or(Error::new(ErrorKind::Store, "message not found"))
//!     }
//!
//!     async fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
//!         Database::remove(self, pkid.get()).await
//!     }
//!
//!     async fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
//!         self.set_received(pkid.get(), true).await
//!     }
//!
//!     async fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
//!         self.set_received(pkid.get(), false).await
//!     }
//!
//!     async fn reset(&mut self, client_id: Option<&str>) -> Result<(), Error> {
//!         // In a single transaction
//!         Database::reset(self, client_id).await
//!     }
//! }
//! # }
//! ```

use core::num::NonZero;

use mcutt_core::bytes::{Error, ErrorKind};

use crate::table::{Slot, Slots, Table};
use crate::{EntryRef, EntryState, Store};

/// State of the packet identifiers of an async store.
///
/// Its changes are written later by the client, so an operation is never an error for the I/O. The message of a
/// PUBLISH is not in RAM, so [`Store::get`] can't be used for one.
#[derive(Debug, Default)]
pub struct Index<T>(T);

impl<T> Index<T>
where
    T: Table,
{
    /// Uses a table with the packets that are already stored.
    pub const fn new(table: T) -> Self {
        Self(table)
    }

    /// Returns the table.
    pub const fn table(&self) -> &T {
        &self.0
    }

    /// Returns the table.
    ///
    /// Some packets that are not in use could still be in the store, if removing them failed.
    pub fn into_table(self) -> T {
        self.0
    }
}

/// The slots keep what is stored, the clients update it after the I/O.
impl<T> Store for Index<T>
where
    T: Table,
{
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        self.0.reserve()
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        Ok(self.0.state(pkid))
    }

    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        let Some(state) = self.0.state(pkid) else {
            return Ok(f(None));
        };

        match EntryRef::without_message(state) {
            Some(entry) => Ok(f(Some(entry))),
            None => Err(Error::new(ErrorKind::Store, "the message is not in RAM")),
        }
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        self.0.ensure_used(pkid)?;

        let slot = self.0.slot(pkid);
        let seq = match &entry {
            // It was already written with this position
            EntryRef::Publish(_) => slot.seq,
            _ => self.0.take_seq(),
        };

        self.0.set_slot(
            pkid,
            Slot {
                stored: slot.stored,
                ..Slot::synced(Some(entry.state()), seq, entry.message_len())
            },
        );

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        let slot = self.0.slot(pkid);
        self.0.set_slot(
            pkid,
            Slot {
                state: None,
                ..slot
            },
        );

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        self.0.update_all(|_, slot| Slot {
            state: slot.state.filter(|state| f(*state)),
            ..slot
        });

        Ok(())
    }

    fn unacked<F>(&self, f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        self.0.unacked(f)
    }

    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R,
    {
        Ok(f(self.0.session()))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.0.set_session(client_id)
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.0.is_received(pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.0.insert_received(pkid)
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.0.remove_received(pkid);

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.0.clear_received();

        Ok(())
    }

    fn slots(&self) -> Option<&dyn Slots> {
        Some(&self.0)
    }

    fn slots_mut(&mut self) -> Option<&mut dyn Slots> {
        Some(&mut self.0)
    }
}

/// Records of a store that is always in memory, they are never used.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRecords;

const NO_RECORDS: Error = Error::new(ErrorKind::Store, "the store has no records");

/// Traits for the clients that can use more threads, with an allocator.
#[cfg(feature = "alloc")]
pub mod send {
    use core::future::Future;
    use core::num::NonZero;

    use mcutt_core::bytes::Error;

    use super::{NO_RECORDS, NoRecords};
    use crate::{MemoryStore, PublishRef, Store, StoredPublish};

    /// Part of a store that does the I/O.
    ///
    /// Only one operation is done at a time. An operation can be repeated after an error, so it must have the same
    /// result if it was already done.
    pub trait Records {
        /// Writes a PUBLISH, replacing the packet with the same identifier.
        ///
        /// The position is the one of the packet in the order they were sent, and it's bigger than the previous ones.
        ///
        /// # Errors
        ///
        /// If it failed. With [`ErrorKind::PacketTooBig`](mcutt_core::bytes::ErrorKind::PacketTooBig) if there is no
        /// space for the message, then the previous packet must not be changed.
        fn write(
            &mut self,
            pkid: NonZero<u16>,
            seq: u64,
            publish: PublishRef<'_>,
        ) -> impl Future<Output = Result<(), Error>> + Send;

        /// Writes a PUBREL, replacing the packet with the same identifier.
        ///
        /// The message is not needed anymore.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn write_pubrel(
            &mut self,
            pkid: NonZero<u16>,
            seq: u64,
        ) -> impl Future<Output = Result<(), Error>> + Send;

        /// Reads the message of a PUBLISH.
        ///
        /// # Errors
        ///
        /// If it failed, or the packet is not a PUBLISH.
        fn read(
            &mut self,
            pkid: NonZero<u16>,
        ) -> impl Future<Output = Result<StoredPublish, Error>> + Send;

        /// Removes a packet, it does nothing if there isn't one.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn remove(&mut self, pkid: NonZero<u16>) -> impl Future<Output = Result<(), Error>> + Send;

        /// Adds the identifier of a PUBLISH with QoS 2 received, it can be already there.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn insert_received(
            &mut self,
            pkid: NonZero<u16>,
        ) -> impl Future<Output = Result<(), Error>> + Send;

        /// Removes the identifier of a PUBLISH received, it does nothing if it's not there.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn remove_received(
            &mut self,
            pkid: NonZero<u16>,
        ) -> impl Future<Output = Result<(), Error>> + Send;

        /// Removes all the packets and the identifiers received, then sets the client id of the new Session.
        ///
        /// It's [`None`] if the Session must not be resumed. If it's interrupted the previous Session must not be
        /// resumed, so its client id must be removed before the packets.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn reset(
            &mut self,
            client_id: Option<&str>,
        ) -> impl Future<Output = Result<(), Error>> + Send;
    }

    /// Store used by a client with more threads.
    ///
    /// Each operation is a task of the runtime, so it continues also if the future that needs it is dropped.
    pub trait AsyncStore: Sized + 'static {
        /// The operations block the thread instead of waiting, so the client uses another one for them.
        const BLOCKING: bool = false;

        /// State of the packet identifiers, in RAM. It's an [`Index`](super::Index), or a [`Store`] that never waits.
        type Index: Store + Send + 'static;

        /// Part that does the I/O.
        type Records: Records + Send + 'static;

        /// Returns the two parts.
        fn into_parts(self) -> (Self::Index, Self::Records);

        /// Creates the store again from its parts.
        fn from_parts(index: Self::Index, records: Self::Records) -> Self;
    }

    impl AsyncStore for MemoryStore {
        type Index = Self;

        type Records = NoRecords;

        fn into_parts(self) -> (Self, NoRecords) {
            (self, NoRecords)
        }

        fn from_parts(index: Self, _: NoRecords) -> Self {
            index
        }
    }

    impl Records for NoRecords {
        async fn write(&mut self, _: NonZero<u16>, _: u64, _: PublishRef<'_>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn write_pubrel(&mut self, _: NonZero<u16>, _: u64) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn read(&mut self, _: NonZero<u16>) -> Result<StoredPublish, Error> {
            Err(NO_RECORDS)
        }

        async fn remove(&mut self, _: NonZero<u16>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn insert_received(&mut self, _: NonZero<u16>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn remove_received(&mut self, _: NonZero<u16>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn reset(&mut self, _: Option<&str>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }
    }
}

/// Traits for the clients that never allocate, the futures can't be sent to other threads.
#[cfg(feature = "heapless")]
pub mod local {
    use core::future::Future;
    use core::num::NonZero;

    use mcutt_core::bytes::Error;

    use super::{NO_RECORDS, NoRecords};
    use crate::{PublishRef, Store};

    /// Part of a store that does the I/O.
    ///
    /// Only one operation is done at a time. An operation can be repeated after an error or if its future is dropped,
    /// so it must have the same result if it was already done.
    pub trait Records {
        /// Writes a PUBLISH, replacing the packet with the same identifier.
        ///
        /// The position is the one of the packet in the order they were sent, and it's bigger than the previous ones.
        ///
        /// # Errors
        ///
        /// If it failed. With [`ErrorKind::PacketTooBig`](mcutt_core::bytes::ErrorKind::PacketTooBig) if there is no
        /// space for the message, then the previous packet must not be changed.
        fn write(
            &mut self,
            pkid: NonZero<u16>,
            seq: u64,
            publish: PublishRef<'_>,
        ) -> impl Future<Output = Result<(), Error>>;

        /// Writes a PUBREL, replacing the packet with the same identifier.
        ///
        /// The message is not needed anymore.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn write_pubrel(
            &mut self,
            pkid: NonZero<u16>,
            seq: u64,
        ) -> impl Future<Output = Result<(), Error>>;

        /// Reads a PUBLISH, calling the closure with it.
        ///
        /// # Errors
        ///
        /// If it failed, or the packet is not a PUBLISH.
        fn read<F, R>(
            &mut self,
            pkid: NonZero<u16>,
            f: F,
        ) -> impl Future<Output = Result<R, Error>>
        where
            F: FnOnce(PublishRef<'_>) -> R;

        /// Removes a packet, it does nothing if there isn't one.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn remove(&mut self, pkid: NonZero<u16>) -> impl Future<Output = Result<(), Error>>;

        /// Adds the identifier of a PUBLISH with QoS 2 received, it can be already there.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn insert_received(
            &mut self,
            pkid: NonZero<u16>,
        ) -> impl Future<Output = Result<(), Error>>;

        /// Removes the identifier of a PUBLISH received, it does nothing if it's not there.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn remove_received(
            &mut self,
            pkid: NonZero<u16>,
        ) -> impl Future<Output = Result<(), Error>>;

        /// Removes all the packets and the identifiers received, then sets the client id of the new Session.
        ///
        /// It's [`None`] if the Session must not be resumed. If it's interrupted the previous Session must not be
        /// resumed, so its client id must be removed before the packets.
        ///
        /// # Errors
        ///
        /// If it failed.
        fn reset(&mut self, client_id: Option<&str>) -> impl Future<Output = Result<(), Error>>;
    }

    impl<T> Records for &mut T
    where
        T: Records,
    {
        async fn write(
            &mut self,
            pkid: NonZero<u16>,
            seq: u64,
            publish: PublishRef<'_>,
        ) -> Result<(), Error> {
            (**self).write(pkid, seq, publish).await
        }

        async fn write_pubrel(&mut self, pkid: NonZero<u16>, seq: u64) -> Result<(), Error> {
            (**self).write_pubrel(pkid, seq).await
        }

        async fn read<F, R>(&mut self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
        where
            F: FnOnce(PublishRef<'_>) -> R,
        {
            (**self).read(pkid, f).await
        }

        async fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
            (**self).remove(pkid).await
        }

        async fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
            (**self).insert_received(pkid).await
        }

        async fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
            (**self).remove_received(pkid).await
        }

        async fn reset(&mut self, client_id: Option<&str>) -> Result<(), Error> {
            (**self).reset(client_id).await
        }
    }

    /// Store used by a client that never allocates.
    pub trait AsyncStore {
        /// State of the packet identifiers, in RAM. It's an [`Index`](super::Index), or a [`Store`] that never waits.
        type Index: Store;

        /// Part that does the I/O, usually it's a reference.
        type Records<'a>: Records
        where
            Self: 'a;

        /// Returns the two parts.
        fn parts(&mut self) -> (&mut Self::Index, Self::Records<'_>);
    }

    /// To use a store without moving it, for example from a `static`.
    impl<S> AsyncStore for &mut S
    where
        S: AsyncStore,
    {
        type Index = S::Index;

        type Records<'a>
            = S::Records<'a>
        where
            Self: 'a;

        fn parts(&mut self) -> (&mut S::Index, S::Records<'_>) {
            (**self).parts()
        }
    }

    impl Records for NoRecords {
        async fn write(&mut self, _: NonZero<u16>, _: u64, _: PublishRef<'_>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn write_pubrel(&mut self, _: NonZero<u16>, _: u64) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn read<F, R>(&mut self, _: NonZero<u16>, _: F) -> Result<R, Error>
        where
            F: FnOnce(PublishRef<'_>) -> R,
        {
            Err(NO_RECORDS)
        }

        async fn remove(&mut self, _: NonZero<u16>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn insert_received(&mut self, _: NonZero<u16>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn remove_received(&mut self, _: NonZero<u16>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }

        async fn reset(&mut self, _: Option<&str>) -> Result<(), Error> {
            Err(NO_RECORDS)
        }
    }
}
