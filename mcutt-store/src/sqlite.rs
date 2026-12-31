//! Store that keeps the packets in an SQLite database.

use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZero;
use std::path::Path;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_core::logging::{error, warn};
use rusqlite::{Connection, OptionalExtension, Params, Transaction, TransactionBehavior, params};

use crate::asynchronous::{Index, send};
use crate::table::{HeapTable, Slot, Slots, Stored, Table};
use crate::{EntryRef, EntryState, PublishRef, Store, StoredPublish, StoredQos};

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
/// The operations block the thread. An async client does them on the threads of the runtime for the blocking
/// operations, so with a slow disk only the packets that must be stored wait.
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
    records: SqliteRecords,
    /// Only the packets [not acknowledged](EntryState::is_unacked) are in the database.
    table: HeapTable,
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

        let mut table = HeapTable::with_packets(load_packets(&tx)?);
        load_received(&tx, &mut table)?;
        let session: Option<String> = tx
            .query_row("SELECT client_id FROM session", [], |row| row.get(0))
            .optional()?;
        table
            .set_session(session.as_deref())
            .map_err(|_| SqliteError(Repr::Invalid("client id")))?;

        tx.commit()?;

        Ok(Self {
            records: SqliteRecords { conn },
            table,
        })
    }
}

/// Database of an [`SqliteStore`], see [`Records`](send::Records).
#[derive(Debug)]
pub struct SqliteRecords {
    conn: Connection,
}

impl SqliteRecords {
    /// Runs a statement, keeping it prepared for the next time.
    fn execute(&self, sql: &str, params: impl Params) -> rusqlite::Result<usize> {
        self.conn.prepare_cached(sql)?.execute(params)
    }

    /// Writes a PUBLISH or PUBREL, replacing the one with the same identifier.
    fn write(
        &self,
        pkid: NonZero<u16>,
        seq: u64,
        kind: u8,
        publish: Option<PublishRef<'_>>,
    ) -> Result<(), Error> {
        self.execute(
            "INSERT OR REPLACE INTO packets (pkid, seq, kind, qos, retain, topic, payload) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                pkid.get(),
                seq.cast_signed(),
                kind,
                publish.map(|publish| match publish.qos {
                    StoredQos::AtLeastOnce => 1,
                    StoredQos::ExactlyOnce => 2,
                }),
                publish.map(|publish| publish.retain),
                publish.map(|publish| publish.topic),
                publish.map(|publish| publish.payload),
            ],
        )
        .map_err(failed("couldn't write a packet"))?;

        Ok(())
    }

    /// Deletes a packet, if it's in the database.
    fn delete(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.execute("DELETE FROM packets WHERE pkid = ?1", [pkid.get()])
            .map_err(failed("couldn't remove a packet"))?;

        Ok(())
    }

    /// Adds a received identifier, if it's not in the database.
    fn insert_received(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.execute(
            "INSERT OR IGNORE INTO received (pkid) VALUES (?1)",
            [pkid.get()],
        )
        .map_err(failed("couldn't write a received identifier"))?;

        Ok(())
    }

    /// Deletes a received identifier, if it's in the database.
    fn delete_received(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.execute("DELETE FROM received WHERE pkid = ?1", [pkid.get()])
            .map_err(failed("couldn't remove a received identifier"))?;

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
    let mut statement = tx.prepare(
        "SELECT pkid, seq, kind, qos, \
         coalesce(length(CAST(topic AS BLOB)) + length(payload), 0) \
         FROM packets ORDER BY seq",
    )?;
    let mut rows = statement.query([])?;
    let mut packets = Vec::new();

    while let Some(row) = rows.next()? {
        let state = match (row.get(2)?, row.get::<_, Option<u8>>(3)?) {
            (KIND_PUBLISH, Some(1)) => EntryState::PubAck,
            (KIND_PUBLISH, Some(2)) => EntryState::PubRec,
            (KIND_PUBREL, None) => EntryState::PubComp,
            _ => return Err(SqliteError(Repr::Invalid("packet"))),
        };
        let seq = u64::try_from(row.get::<_, i64>(1)?)
            .map_err(|_| SqliteError(Repr::Invalid("position")))?;

        let message_len = usize::try_from(row.get::<_, i64>(4)?)
            .map_err(|_| SqliteError(Repr::Invalid("message")))?;

        packets.push((
            parse_pkid(row.get(0)?)?,
            Slot::synced(Some(state), seq, message_len),
        ));
    }

    Ok(packets)
}

/// Reads the identifiers of the PUBLISH received.
fn load_received(tx: &Transaction<'_>, table: &mut HeapTable) -> Result<(), SqliteError> {
    let mut statement = tx.prepare("SELECT pkid FROM received")?;
    let mut rows = statement.query([])?;

    while let Some(row) = rows.next()? {
        table
            .insert_received(parse_pkid(row.get(0)?)?)
            .map_err(|_| SqliteError(Repr::Invalid("received identifier")))?;
    }

    Ok(())
}

impl SqliteStore {
    /// Deletes a packet, if it's in the database.
    fn delete(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.table.slot(pkid).stored == Stored::Nothing {
            return Ok(());
        }

        self.records.delete(pkid)
    }
}

// The state in memory is always updated after the database, so it's not changed on error
impl Store for SqliteStore {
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
        let Some(state) = self.table.state(pkid) else {
            return Ok(f(None));
        };

        match EntryRef::without_message(state) {
            Some(entry) => Ok(f(Some(entry))),
            None => self
                .records
                .read_publish(pkid, |publish| f(Some(EntryRef::Publish(publish)))),
        }
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        self.table.ensure_used(pkid)?;

        let seq = self.table.take_seq();

        match entry {
            EntryRef::Publish(publish) => {
                self.records.write(pkid, seq, KIND_PUBLISH, Some(publish))
            }
            EntryRef::PubRel => self.records.write(pkid, seq, KIND_PUBREL, None),
            // Not needed on another connection
            EntryRef::Reserved | EntryRef::Subscribe | EntryRef::Unsubscribe => self.delete(pkid),
        }?;

        let slot = Slot::synced(Some(entry.state()), seq, entry.message_len());
        self.table.set_slot(pkid, slot);

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.delete(pkid)?;
        self.table.update(pkid, None, 0);

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        let mut changed = Vec::new();
        let mut stored = Vec::new();
        // The closure is called only once, before anything is removed
        for (pkid, slot) in self.table.slots() {
            let state = slot.state.filter(|state| f(*state));
            if state.is_some_and(EntryState::is_unacked) {
                continue;
            }

            // Also if an async client couldn't remove it, when the identifier was free
            if slot.stored != Stored::Nothing {
                stored.push(pkid);
            }
            changed.push((pkid, Slot::synced(state, slot.seq, 0)));
        }

        if !stored.is_empty() {
            delete_all(&mut self.records.conn, &stored)
                .map_err(failed("couldn't remove the packets"))?;
        }

        for (pkid, slot) in changed {
            self.table.set_slot(pkid, slot);
        }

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
        match client_id {
            Some(client_id) => self.records.execute(
                "INSERT OR REPLACE INTO session (id, client_id) VALUES (1, ?1)",
                [client_id],
            ),
            None => self.records.execute("DELETE FROM session", []),
        }
        .map_err(failed("couldn't write the session"))?;

        self.table.set_session(client_id)
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.table.is_received(pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if !self.table.is_received(pkid) {
            self.records.insert_received(pkid)?;
            self.table.insert_received(pkid)?;
        }

        Ok(())
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.table.is_received(pkid) {
            self.records.delete_received(pkid)?;
            self.table.remove_received(pkid);
        }

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.records
            .execute("DELETE FROM received", [])
            .map_err(failed("couldn't remove the received identifiers"))?;

        self.table.clear_received();

        Ok(())
    }
}

/// The operations block the thread, so the clients use another one for them.
impl send::AsyncStore for SqliteStore {
    const BLOCKING: bool = true;

    type Index = Index<HeapTable>;

    type Records = SqliteRecords;

    fn into_parts(self) -> (Index<HeapTable>, SqliteRecords) {
        let Self { records, table } = self;

        (Index::new(table), records)
    }

    fn from_parts(index: Index<HeapTable>, records: SqliteRecords) -> Self {
        Self {
            records,
            table: index.into_table(),
        }
    }
}

impl send::Records for SqliteRecords {
    async fn write(
        &mut self,
        pkid: NonZero<u16>,
        seq: u64,
        publish: PublishRef<'_>,
    ) -> Result<(), Error> {
        SqliteRecords::write(self, pkid, seq, KIND_PUBLISH, Some(publish))
    }

    async fn write_pubrel(&mut self, pkid: NonZero<u16>, seq: u64) -> Result<(), Error> {
        SqliteRecords::write(self, pkid, seq, KIND_PUBREL, None)
    }

    async fn read(&mut self, pkid: NonZero<u16>) -> Result<StoredPublish, Error> {
        self.read_publish(pkid, |publish| publish.into())
    }

    async fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.delete(pkid)
    }

    async fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        SqliteRecords::insert_received(self, pkid)
    }

    async fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.delete_received(pkid)
    }

    async fn reset(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        reset(&mut self.conn, client_id).map_err(failed("couldn't discard the session"))
    }
}

/// Discards everything and starts a new session, or nothing changes on error.
fn reset(conn: &mut Connection, client_id: Option<&str>) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;

    tx.execute_batch("DELETE FROM packets; DELETE FROM received; DELETE FROM session;")?;
    if let Some(client_id) = client_id {
        tx.execute(
            "INSERT INTO session (id, client_id) VALUES (1, ?1)",
            [client_id],
        )?;
    }

    tx.commit()
}

/// Deletes the packets from the database, or none of them on error.
fn delete_all(conn: &mut Connection, packets: &[NonZero<u16>]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;

    {
        let mut statement = tx.prepare_cached("DELETE FROM packets WHERE pkid = ?1")?;

        for pkid in packets {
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

    use crate::Entry;
    use crate::conformance::{self, Driven, entry, session, unacked};

    use super::*;

    crate::store_tests!(
        || { SqliteStore::from_connection(Connection::open_in_memory().unwrap()).unwrap() },
        u16::MAX
    );

    /// Used by an async client.
    mod asynchronous {
        use pretty_assertions::assert_eq;

        use crate::asynchronous::send::AsyncStore;

        use super::*;

        crate::store_tests!(
            || {
                let conn = Connection::open_in_memory().unwrap();

                Driven::new(SqliteStore::from_connection(conn).unwrap())
            },
            u16::MAX
        );

        /// The database is the same one with both the traits.
        #[test]
        fn same_content_after_reopening() {
            let sent = Entry::Publish(publish(StoredQos::ExactlyOnce, true, b"payload"));

            let filled = |fill: &dyn Fn(SqliteStore)| {
                let (_dir, path) = database();
                fill(SqliteStore::open(&path).unwrap());

                conformance::snapshot(&SqliteStore::open(&path).unwrap())
            };
            let fill = |store: &mut dyn FnMut(Step)| {
                for step in [
                    Step::Session(Some("old")),
                    Step::Send(1),
                    Step::Received(1),
                    Step::Reset(Some("id")),
                    Step::Send(1),
                    Step::Send(2),
                    Step::Send(3),
                    Step::Release(1),
                    Step::Remove(2),
                    Step::Received(2),
                    Step::Received(3),
                    Step::Released(2),
                ] {
                    store(step);
                }
            };

            let sync = filled(&|mut store| fill(&mut |step| apply(&mut store, step, &sent)));
            let asynchronous = filled(&|store| {
                let mut store = Driven::new(store);
                fill(&mut |step| match step {
                    Step::Reset(client_id) => store.reset(client_id),
                    step => apply(&mut store, step, &sent),
                });
            });

            assert_eq!(sync.packets.len(), 2);
            assert_eq!(sync, asynchronous);
        }

        /// An async client frees the identifiers before their packets are removed, and it could fail.
        #[test]
        fn retain_deletes_the_packets_not_removed() {
            let (_dir, path) = database();
            let sent = publish(StoredQos::AtLeastOnce, false, b"payload");
            let mut store = SqliteStore::open(&path).unwrap();
            let pkids = [(); 3].map(|()| store.reserve().unwrap());
            for pkid in pkids {
                let entry = EntryRef::Publish(sent.as_publish_ref());
                store.set(pkid, entry).unwrap();
            }

            let (mut index, records) = store.into_parts();
            index.remove(pkids[0]).unwrap();
            index.remove(pkids[1]).unwrap();
            // Used again for something that is not stored
            let slots = index.slots_mut().unwrap();
            let slot = slots.slot(pkids[1]);
            let state = Some(EntryState::Reserved);
            slots.set_slot(pkids[1], Slot { state, ..slot });
            let mut store = SqliteStore::from_parts(index, records);

            store.retain(|_| true).unwrap();
            assert_eq!(store.state(pkids[1]).unwrap(), Some(EntryState::Reserved));
            drop(store);
            assert_eq!(unacked(&SqliteStore::open(&path).unwrap()), [pkids[2]]);
        }

        #[derive(Clone, Copy)]
        enum Step {
            Session(Option<&'static str>),
            Reset(Option<&'static str>),
            Send(u16),
            Release(u16),
            Remove(u16),
            Received(u16),
            Released(u16),
        }

        fn apply(store: &mut impl Store, step: Step, sent: &Entry) {
            let id = |pkid| NonZero::new(pkid).unwrap();

            match step {
                Step::Session(client_id) => store.set_session(client_id).unwrap(),
                Step::Reset(client_id) => conformance::reset(store, client_id),
                Step::Send(pkid) => {
                    while store.state(id(pkid)).unwrap().is_none() {
                        store.reserve().unwrap();
                    }
                    store.set(id(pkid), sent.as_entry_ref()).unwrap();
                }
                Step::Release(pkid) => store.set(id(pkid), EntryRef::PubRel).unwrap(),
                Step::Remove(pkid) => store.remove(id(pkid)).unwrap(),
                Step::Received(pkid) => store.insert_received(id(pkid)).unwrap(),
                Step::Released(pkid) => store.remove_received(id(pkid)).unwrap(),
            }
        }
    }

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
                .records
                .conn
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };

        let store = SqliteStore::open(&path).unwrap();
        let mode: String = store
            .records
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

        store
            .records
            .conn
            .pragma_update(None, "query_only", true)
            .unwrap();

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
            .records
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
