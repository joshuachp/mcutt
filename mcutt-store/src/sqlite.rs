//! Store that keeps the packets in an SQLite database.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZero;
use std::path::Path;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_core::logging::{error, warn};
use rusqlite::{Connection, OptionalExtension, Params, Transaction, TransactionBehavior, params};

use crate::pkid_set::PkidSet;
use crate::{EntryRef, EntryState, PublishRef, Store, StoredQos};

/// Changes to the schema, the `user_version` of the database is how many were applied.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_queued.sql"),
];
/// Current version of the schema.
const VERSION: i64 = MIGRATIONS.len() as i64;

// Values of the `kind` column
const KIND_PUBLISH: u8 = 1;
const KIND_PUBREL: u8 = 2;

/// Error returned when an [`SqliteStore`] can't be opened.
#[derive(Debug)]
pub struct SqliteError(Repr);

#[derive(Debug)]
enum Repr {
    Sqlite(rusqlite::Error),
    /// Version of the schema that is not supported.
    Version(i64),
    /// The data stored is not valid.
    Invalid(&'static str),
}

impl core::fmt::Display for SqliteError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match &self.0 {
            Repr::Sqlite(_) => write!(f, "couldn't open the SQLite store"),
            Repr::Version(version) => {
                write!(f, "unsupported version {version} of the SQLite store")
            }
            Repr::Invalid(what) => write!(f, "invalid {what} in the SQLite store"),
        }
    }
}

impl std::error::Error for SqliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0 {
            Repr::Sqlite(error) => Some(error),
            Repr::Version(_) | Repr::Invalid(_) => None,
        }
    }
}

impl From<rusqlite::Error> for SqliteError {
    fn from(error: rusqlite::Error) -> Self {
        Self(Repr::Sqlite(error))
    }
}

/// Returns the error for a failed operation of the store, logging the one of the database.
///
/// It must not be an I/O error, since after one of them a packet could have been sent.
fn failed(msg: &'static str) -> impl FnOnce(rusqlite::Error) -> Error {
    move |error| {
        error!("SQLite store: {}: {}", msg, error);

        Error::new(ErrorKind::Store, msg)
    }
}

/// Packet identifier in use.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// Position in the order the packets were sent.
    seq: i64,
    state: EntryState,
}

/// Stores the packets in an SQLite database, so they are sent again after the application restarts.
///
/// They are discarded instead if the Server [lost the session](crate#lost-session) in the meantime.
///
/// The messages with QoS 1 and 2, and the state to complete their delivery, are written to the
/// database before they are sent. The packet identifiers that are only reserved are not: they are
/// free when the database is opened again, and the application must reserve new ones.
///
/// The database belongs to a single store. It's locked until the store is dropped, so it can't be
/// used by another one or read by other processes in the meantime. Use a different file for each
/// client.
///
/// The operations are not async. With a slow disk they block the thread of the runtime, and the other tasks
/// that use the same client.
///
/// # Durability
///
/// A store [opened](SqliteStore::open) from a path loses nothing if the application crashes. If the
/// system crashes or loses power, the last changes could be lost: a message could be missing, or be
/// sent or received twice. To also protect from it, at the cost of waiting for the disk on every
/// change, pass a connection with `synchronous` set to `FULL` to [`SqliteStore::from_connection`].
///
/// ```
/// use mcutt_store::SqliteStore;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("mcutt.db");
/// let store = SqliteStore::open(path)?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct SqliteStore {
    conn: Connection,
    /// Identifiers in use. Only the ones [not acknowledged](EntryState::is_unacked) are in the
    /// database.
    slots: BTreeMap<NonZero<u16>, Slot>,
    next_seq: i64,
    /// Last identifier reserved.
    last_pkid: NonZero<u16>,
    session: Option<String>,
    received: PkidSet,
}

impl SqliteStore {
    /// Opens the database at the path, creating it if it doesn't exist.
    ///
    /// It uses the write-ahead log, with `synchronous` set to `NORMAL`.
    ///
    /// # Errors
    ///
    /// If the database can't be opened, it's used by another store or the content is not valid.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SqliteError> {
        let conn = Connection::open(path)?;

        // Before the write-ahead log, so it doesn't need the shared memory
        lock_exclusive(&conn)?;

        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;

        if mode.eq_ignore_ascii_case("wal") {
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        } else {
            // With the other modes, NORMAL could corrupt the database
            warn!(
                "the write-ahead log is not supported, the journal mode is {}",
                mode
            );
        }

        Self::from_connection(conn)
    }

    /// Uses a connection opened by the application, to choose its settings.
    ///
    /// The `journal_mode` and `synchronous` settings are not changed. The database must be used only
    /// for the store, without other tables.
    ///
    /// # Errors
    ///
    /// If the database is used by another store, or the content is not valid.
    pub fn from_connection(mut conn: Connection) -> Result<Self, SqliteError> {
        lock_exclusive(&conn)?;

        // The lock is then held until the connection is closed
        let tx = conn.transaction_with_behavior(TransactionBehavior::Exclusive)?;

        migrate(&tx)?;

        let packets = load_packets(&tx)?;
        let received = load_received(&tx)?;
        let session = tx
            .query_row("SELECT client_id FROM session", [], |row| row.get(0))
            .optional()?;

        tx.commit()?;

        let last = packets.last().copied();

        Ok(Self {
            conn,
            slots: packets.into_iter().collect(),
            next_seq: last.map_or(0, |(_, slot)| slot.seq + 1),
            // The next one is the first identifier
            last_pkid: last.map_or(NonZero::<u16>::MAX, |(pkid, _)| pkid),
            session,
            received,
        })
    }

    /// Runs a statement, keeping it prepared for the next time.
    fn execute(&self, sql: &str, params: impl Params) -> rusqlite::Result<usize> {
        self.conn.prepare_cached(sql)?.execute(params)
    }

    /// Writes a PUBLISH or PUBREL, replacing the one with the same identifier.
    fn write(
        &self,
        pkid: NonZero<u16>,
        seq: i64,
        kind: u8,
        publish: Option<PublishRef<'_>>,
    ) -> rusqlite::Result<()> {
        self.execute(
            "INSERT OR REPLACE INTO packets (pkid, seq, kind, qos, retain, topic, payload) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                pkid.get(),
                seq,
                kind,
                publish.map(|publish| match publish.qos {
                    StoredQos::AtLeastOnce => 1,
                    StoredQos::ExactlyOnce => 2,
                }),
                publish.map(|publish| publish.retain),
                publish.map(|publish| publish.topic),
                publish.map(|publish| publish.payload),
            ],
        )?;

        Ok(())
    }

    /// Deletes a packet, if it's in the database.
    fn delete(&self, pkid: NonZero<u16>) -> rusqlite::Result<()> {
        let is_stored = self
            .slots
            .get(&pkid)
            .is_some_and(|slot| slot.state.is_unacked());

        if is_stored {
            self.execute("DELETE FROM packets WHERE pkid = ?1", [pkid.get()])?;
        }

        Ok(())
    }

    /// Reads a PUBLISH, calling the closure with it.
    fn read_publish<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(PublishRef<'_>) -> R,
    {
        self.conn
            .prepare_cached("SELECT qos, retain, topic, payload FROM packets WHERE pkid = ?1")
            .and_then(|mut statement| {
                statement.query_row([pkid.get()], |row| {
                    let publish = PublishRef {
                        // Checked by the schema
                        qos: match row.get::<_, u8>(0)? {
                            1 => StoredQos::AtLeastOnce,
                            _ => StoredQos::ExactlyOnce,
                        },
                        retain: row.get(1)?,
                        topic: row.get_ref(2)?.as_str()?,
                        payload: row.get_ref(3)?.as_blob()?,
                    };

                    Ok(f(publish))
                })
            })
            .map_err(failed("couldn't read a packet"))
    }

    /// Updates the state of an identifier after it was written, moving it last in the order.
    fn update_slot(&mut self, pkid: NonZero<u16>, state: EntryState) {
        let seq = self.next_seq;
        self.next_seq += 1;

        self.slots.insert(pkid, Slot { seq, state });
    }
}

/// Keeps the locks of the database until the connection is closed.
///
/// The state is also in memory, so it can't be changed by another connection.
fn lock_exclusive(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE")
}

/// Creates or updates the tables.
fn migrate(tx: &Transaction<'_>) -> Result<(), SqliteError> {
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;

    let missing = usize::try_from(version)
        .ok()
        .and_then(|applied| MIGRATIONS.get(applied..))
        .ok_or(SqliteError(Repr::Version(version)))?;

    for migration in missing {
        tx.execute_batch(migration)?;
    }

    if !missing.is_empty() {
        tx.pragma_update(None, "user_version", VERSION)?;
    }

    Ok(())
}

/// Returns a packet identifier read from the database.
fn parse_pkid(pkid: u16) -> Result<NonZero<u16>, SqliteError> {
    NonZero::new(pkid).ok_or(SqliteError(Repr::Invalid("packet identifier")))
}

/// Reads the state of the packets, in the order they were sent.
fn load_packets(tx: &Transaction<'_>) -> Result<Vec<(NonZero<u16>, Slot)>, SqliteError> {
    let mut statement = tx.prepare("SELECT pkid, seq, kind, qos FROM packets ORDER BY seq")?;
    let mut rows = statement.query([])?;
    let mut packets = Vec::new();

    while let Some(row) = rows.next()? {
        let state = match (row.get(2)?, row.get::<_, Option<u8>>(3)?) {
            (KIND_PUBLISH, Some(1)) => EntryState::PubAck,
            (KIND_PUBLISH, Some(2)) => EntryState::PubRec,
            (KIND_PUBREL, None) => EntryState::PubComp,
            _ => return Err(SqliteError(Repr::Invalid("packet"))),
        };
        let slot = Slot {
            seq: row.get(1)?,
            state,
        };

        packets.push((parse_pkid(row.get(0)?)?, slot));
    }

    Ok(packets)
}

/// Reads the identifiers of the PUBLISH received.
fn load_received(tx: &Transaction<'_>) -> Result<PkidSet, SqliteError> {
    let mut statement = tx.prepare("SELECT pkid FROM received")?;
    let mut rows = statement.query([])?;
    let mut received = PkidSet::new();

    while let Some(row) = rows.next()? {
        received.insert(parse_pkid(row.get(0)?)?);
    }

    Ok(received)
}

// The state in memory is always updated after the database, so it's not changed on error
impl Store for SqliteStore {
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        if self.slots.len() == usize::from(u16::MAX) {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                "no free packet identifier",
            ));
        }

        let mut pkid = self.last_pkid;
        // At least one is free
        loop {
            pkid = pkid.checked_add(1).unwrap_or(NonZero::<u16>::MIN);

            if !self.slots.contains_key(&pkid) {
                break;
            }
        }

        self.last_pkid = pkid;
        self.update_slot(pkid, EntryState::Reserved);

        Ok(pkid)
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        Ok(self.slots.get(&pkid).map(|slot| slot.state))
    }

    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        let entry = match self.slots.get(&pkid).map(|slot| slot.state) {
            None => None,
            Some(EntryState::Reserved) => Some(EntryRef::Reserved),
            Some(EntryState::PubAck | EntryState::PubRec) => {
                return self.read_publish(pkid, |publish| f(Some(EntryRef::Publish(publish))));
            }
            Some(EntryState::PubComp) => Some(EntryRef::PubRel),
            Some(EntryState::SubAck) => Some(EntryRef::Subscribe),
            Some(EntryState::UnsubAck) => Some(EntryRef::Unsubscribe),
        };

        Ok(f(entry))
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        if !self.slots.contains_key(&pkid) {
            return Err(Error::new(ErrorKind::Invalid, "packet identifier not used"));
        }

        let seq = self.next_seq;

        match entry {
            EntryRef::Publish(publish) => self.write(pkid, seq, KIND_PUBLISH, Some(publish)),
            EntryRef::PubRel => self.write(pkid, seq, KIND_PUBREL, None),
            // Not needed on another connection
            EntryRef::Reserved | EntryRef::Subscribe | EntryRef::Unsubscribe => self.delete(pkid),
        }
        .map_err(failed("couldn't write a packet"))?;

        self.update_slot(pkid, entry.state());

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.delete(pkid)
            .map_err(failed("couldn't remove a packet"))?;

        self.slots.remove(&pkid);

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        let removed: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, slot)| !f(slot.state))
            .map(|(pkid, slot)| (*pkid, slot.state))
            .collect();

        if removed.iter().any(|(_, state)| state.is_unacked()) {
            delete_all(&mut self.conn, &removed).map_err(failed("couldn't remove the packets"))?;
        }

        for (pkid, _) in removed {
            self.slots.remove(&pkid);
        }

        Ok(())
    }

    fn unacked<F>(&self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        let mut unacked: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.state.is_unacked())
            .map(|(pkid, slot)| (slot.seq, *pkid))
            .collect();

        unacked.sort_unstable();

        for (_, pkid) in unacked {
            f(pkid)?;
        }

        Ok(())
    }

    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R,
    {
        Ok(f(self.session.as_deref()))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        match client_id {
            Some(client_id) => self.execute(
                "INSERT OR REPLACE INTO session (id, client_id) VALUES (1, ?1)",
                [client_id],
            ),
            None => self.execute("DELETE FROM session", []),
        }
        .map_err(failed("couldn't write the session"))?;

        self.session = client_id.map(String::from);

        Ok(())
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.received.contains(pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if !self.received.contains(pkid) {
            self.execute("INSERT INTO received (pkid) VALUES (?1)", [pkid.get()])
                .map_err(failed("couldn't write a received identifier"))?;

            self.received.insert(pkid);
        }

        Ok(())
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.received.contains(pkid) {
            self.execute("DELETE FROM received WHERE pkid = ?1", [pkid.get()])
                .map_err(failed("couldn't remove a received identifier"))?;

            self.received.remove(pkid);
        }

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.execute("DELETE FROM received", [])
            .map_err(failed("couldn't remove the received identifiers"))?;

        self.received = PkidSet::new();

        Ok(())
    }
}

/// Deletes the packets that are in the database, or none of them on error.
fn delete_all(
    conn: &mut Connection,
    packets: &[(NonZero<u16>, EntryState)],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;

    {
        let mut statement = tx.prepare_cached("DELETE FROM packets WHERE pkid = ?1")?;

        for (pkid, _) in packets.iter().filter(|(_, state)| state.is_unacked()) {
            statement.execute([pkid.get()])?;
        }
    }

    tx.commit()
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::path::PathBuf;
    use std::time::Duration;

    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use crate::conformance::{entry, session, unacked};
    use crate::{Entry, StoredPublish};

    use super::*;

    crate::store_tests!(
        || { SqliteStore::from_connection(Connection::open_in_memory().unwrap()).unwrap() },
        u16::MAX
    );

    fn database() -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcutt.db");

        (dir, path)
    }

    fn publish(qos: StoredQos, retain: bool, payload: &[u8]) -> StoredPublish {
        StoredPublish {
            topic: "a/è".into(),
            payload: payload.to_vec(),
            qos,
            retain,
        }
    }

    #[test]
    fn keeps_the_packets_after_reopening() {
        let (_dir, path) = database();
        let mut store = SqliteStore::open(&path).unwrap();

        let entries = [
            Entry::Publish(publish(StoredQos::AtLeastOnce, false, b"first")),
            Entry::PubRel,
            Entry::Publish(publish(StoredQos::ExactlyOnce, true, b"")),
            Entry::Publish(publish(StoredQos::AtLeastOnce, false, b"\0\xff")),
            Entry::Publish(publish(StoredQos::ExactlyOnce, true, b"last")),
        ];
        let mut stored: Vec<_> = entries
            .into_iter()
            .map(|entry| (store.reserve().unwrap(), entry))
            .collect();
        // Not in the order of the identifiers
        stored.reverse();
        for (pkid, entry) in &stored {
            store.set(*pkid, entry.as_entry_ref()).unwrap();
        }

        let reserved = store.reserve().unwrap();
        let subscribe = store.reserve().unwrap();
        store.set(subscribe, EntryRef::Subscribe).unwrap();

        let received = [1, 64, u16::MAX].map(|pkid| NonZero::new(pkid).unwrap());
        for pkid in received {
            store.insert_received(pkid).unwrap();
        }
        store.remove_received(received[1]).unwrap();
        store.set_session(Some("id")).unwrap();

        drop(store);
        let mut store = SqliteStore::open(&path).unwrap();

        let pkids: Vec<_> = stored.iter().map(|(pkid, _)| *pkid).collect();
        assert_eq!(unacked(&store), pkids);
        for (pkid, entry) in &stored {
            assert_eq!(store.state(*pkid).unwrap(), Some(entry.state()));
            assert_eq!(self::entry(&store, *pkid).as_ref(), Some(entry));
        }

        assert_eq!(store.state(reserved).unwrap(), None);
        assert_eq!(store.state(subscribe).unwrap(), None);
        assert_eq!(
            received.map(|pkid| store.is_received(pkid).unwrap()),
            [true, false, true]
        );
        assert_eq!(session(&store).as_deref(), Some("id"));

        // The new packets are after the stored ones
        let new = store.reserve().unwrap();
        assert!(!pkids.contains(&new));
        store.set(new, EntryRef::PubRel).unwrap();
        assert_eq!(unacked(&store).last(), Some(&new));
        assert_eq!(unacked(&store).len(), pkids.len() + 1);
    }

    #[test]
    fn keeps_the_removals_after_reopening() {
        let (_dir, path) = database();
        let mut store = SqliteStore::open(&path).unwrap();

        let pkids: [_; 5] = core::array::from_fn(|_| store.reserve().unwrap());
        let sent = Entry::Publish(publish(StoredQos::ExactlyOnce, false, b"payload"));
        for pkid in pkids {
            store.set(pkid, sent.as_entry_ref()).unwrap();
        }
        // Moved last
        store.set(pkids[0], sent.as_entry_ref()).unwrap();
        store.remove(pkids[1]).unwrap();
        store.set(pkids[2], EntryRef::Reserved).unwrap();
        store.set(pkids[3], EntryRef::PubRel).unwrap();
        store.retain(|state| state != EntryState::PubComp).unwrap();
        store.insert_received(pkids[0]).unwrap();
        store.clear_received().unwrap();
        store.set_session(Some("id")).unwrap();
        store.set_session(None).unwrap();

        drop(store);
        let store = SqliteStore::open(&path).unwrap();

        assert_eq!(unacked(&store), [pkids[4], pkids[0]]);
        assert_eq!(store.state(pkids[0]).unwrap(), Some(EntryState::PubRec));
        assert!(!store.is_received(pkids[0]).unwrap());
        assert_eq!(session(&store), None);
    }

    #[test]
    fn reserve_wraps_around_skipping_the_ones_in_use() {
        let mut store =
            SqliteStore::from_connection(Connection::open_in_memory().unwrap()).unwrap();

        let first = store.reserve().unwrap();
        assert_eq!(first.get(), 1);

        store.last_pkid = NonZero::<u16>::MAX;
        assert_eq!(store.reserve().unwrap().get(), 2);
    }

    #[test]
    fn only_one_store_for_a_database() {
        let (_dir, path) = database();
        let connection = || {
            let conn = Connection::open(&path).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            conn
        };

        // The journal is changed to the write-ahead log only by the second one
        let first = SqliteStore::from_connection(connection()).unwrap();
        SqliteStore::from_connection(connection()).unwrap_err();
        drop(first);

        let first = SqliteStore::open(&path).unwrap();
        SqliteStore::from_connection(connection()).unwrap_err();
        drop(first);

        // Already in the write-ahead log before the lock
        let first = SqliteStore::from_connection(connection()).unwrap();
        let err = SqliteStore::from_connection(connection()).unwrap_err();
        assert!(err.source().is_some());
        drop(first);

        SqliteStore::from_connection(connection()).unwrap();
    }

    #[test]
    fn settings_of_the_connection() {
        let (_dir, path) = database();
        let synchronous = |store: &SqliteStore| -> i64 {
            store
                .conn
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };

        let store = SqliteStore::open(&path).unwrap();
        let mode: String = store
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!((mode.as_str(), synchronous(&store)), ("wal", 1));
        drop(store);

        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "synchronous", "FULL").unwrap();
        let store = SqliteStore::from_connection(conn).unwrap();
        assert_eq!(synchronous(&store), 2);
    }

    /// The version 0.3.0 stored the messages while there was no connection.
    #[test]
    fn queued_packets_are_migrated() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute_batch(
            "INSERT INTO packets (pkid, seq, kind, qos, retain, topic, payload) VALUES
                (3, 0, 1, 1, 0, 'a/è', x'00'),
                (1, 1, 2, NULL, NULL, NULL, NULL),
                (4, 2, 0, 2, 1, 'a/è', x'01'),
                (2, 3, 0, 1, 0, 'a/è', x'02');",
        )
        .unwrap();

        let store = SqliteStore::from_connection(conn).unwrap();

        let expected = [
            (
                3,
                Entry::Publish(publish(StoredQos::AtLeastOnce, false, b"\0")),
            ),
            (1, Entry::PubRel),
            (
                4,
                Entry::Publish(publish(StoredQos::ExactlyOnce, true, b"\x01")),
            ),
            (
                2,
                Entry::Publish(publish(StoredQos::AtLeastOnce, false, b"\x02")),
            ),
        ]
        .map(|(pkid, entry)| (NonZero::new(pkid).unwrap(), entry));

        assert_eq!(unacked(&store), expected.each_ref().map(|(pkid, _)| *pkid));
        for (pkid, sent) in &expected {
            assert_eq!(entry(&store, *pkid).as_ref(), Some(sent));
        }
    }

    #[test]
    fn unsupported_version() {
        for version in [-1, 1000] {
            let conn = Connection::open_in_memory().unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();

            let err = SqliteStore::from_connection(conn).unwrap_err();
            assert!(err.to_string().contains(&version.to_string()), "{err}");
        }
    }

    #[test]
    fn failed_writes_change_nothing() {
        let mut store =
            SqliteStore::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let sent = Entry::Publish(publish(StoredQos::AtLeastOnce, false, b"payload"));

        let [first, second, reserved] = core::array::from_fn(|_| store.reserve().unwrap());
        store.set(first, sent.as_entry_ref()).unwrap();
        store.set(second, sent.as_entry_ref()).unwrap();
        store.insert_received(first).unwrap();
        store.set_session(Some("id")).unwrap();

        store.conn.pragma_update(None, "query_only", true).unwrap();

        for res in [
            store.set(first, EntryRef::PubRel),
            store.set(first, EntryRef::Reserved),
            store.set(reserved, sent.as_entry_ref()),
            store.remove(first),
            store.retain(|_| false),
            store.insert_received(second),
            store.remove_received(first),
            store.clear_received(),
            store.set_session(None),
        ] {
            let err = res.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Store);
            assert!(!err.is_io());
        }

        assert_eq!(unacked(&store), [first, second]);
        assert_eq!(entry(&store, first).as_ref(), Some(&sent));
        assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
        assert!(store.is_received(first).unwrap());
        assert!(!store.is_received(second).unwrap());
        assert_eq!(session(&store).as_deref(), Some("id"));
    }

    /// The changes are written only when the statement completes, so it can also fail at the end.
    #[test]
    fn failed_commits_change_nothing() {
        let mut store =
            SqliteStore::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let sent = Entry::Publish(publish(StoredQos::AtLeastOnce, false, b"payload"));

        let [first, second] = core::array::from_fn(|_| store.reserve().unwrap());
        store.set(first, sent.as_entry_ref()).unwrap();
        store.set(second, sent.as_entry_ref()).unwrap();

        // The deferred foreign key is checked by the commit
        store
            .conn
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                CREATE TABLE parent (id INTEGER PRIMARY KEY);
                CREATE TABLE child (
                    id INTEGER REFERENCES parent (id) DEFERRABLE INITIALLY DEFERRED
                );
                CREATE TRIGGER fail_update AFTER UPDATE ON packets
                BEGIN INSERT INTO child VALUES (1); END;
                CREATE TRIGGER fail_delete AFTER DELETE ON packets
                BEGIN INSERT INTO child VALUES (1); END;",
            )
            .unwrap();

        for res in [store.remove(first), store.retain(|_| false)] {
            assert_eq!(res.unwrap_err().kind(), ErrorKind::Store);
        }

        assert_eq!(unacked(&store), [first, second]);
        assert_eq!(entry(&store, first).as_ref(), Some(&sent));
    }
}
