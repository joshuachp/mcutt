//! The client continues to work while an operation of the store is waiting.

mod common;

use std::num::NonZero;
use std::ops::Deref;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::{Error, ErrorKind};
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::mcutt_store::asynchronous::send::{AsyncStore, Records};
use mcutt_tokio::mcutt_store::{EntryState, PublishRef, SqliteStore, Store, StoredPublish};
use mcutt_tokio::{Receiver, Sender};
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use tokio::sync::Semaphore;

use self::common::*;

/// Decides when the operations can continue.
#[derive(Debug)]
struct Gate {
    started: Semaphore,
    allowed: Semaphore,
    fail: AtomicBool,
    panic: AtomicBool,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Semaphore::new(0),
            allowed: Semaphore::new(0),
            fail: AtomicBool::new(false),
            panic: AtomicBool::new(false),
        })
    }

    /// Waits until an operation starts.
    async fn started(&self) {
        self.started.acquire().await.unwrap().forget();
    }

    /// Lets some operations continue.
    fn allow(&self, count: usize) {
        self.allowed.add_permits(count);
    }

    /// All the next operations never wait.
    fn open(&self) {
        self.allow(Semaphore::MAX_PERMITS / 2);
    }

    async fn pass(&self) -> Result<(), Error> {
        self.started.add_permits(1);
        self.allowed.acquire().await.unwrap().forget();

        assert!(!self.panic.load(Ordering::SeqCst), "the store panicked");
        if self.fail.load(Ordering::SeqCst) {
            return Err(Error::new(ErrorKind::Store, "test"));
        }

        Ok(())
    }
}

/// Opens the gate at the end of the test, or the runtime would wait for the blocked thread.
struct Control(Arc<Gate>);

impl Deref for Control {
    type Target = Gate;

    fn deref(&self) -> &Gate {
        &self.0
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.0.open();
    }
}

type Index = <SqliteStore as AsyncStore>::Index;
type Inner = <SqliteStore as AsyncStore>::Records;

/// Store that waits for the [`Gate`] before each operation.
#[derive(Debug)]
struct SlowStore<const BLOCKING: bool> {
    store: SqliteStore,
    dir: TempDir,
    gate: Arc<Gate>,
}

struct SlowRecords {
    records: Inner,
    dir: TempDir,
    gate: Arc<Gate>,
}

impl<const BLOCKING: bool> AsyncStore for SlowStore<BLOCKING> {
    const BLOCKING: bool = BLOCKING;

    type Index = Index;

    type Records = SlowRecords;

    fn into_parts(self) -> (Index, SlowRecords) {
        let Self { store, dir, gate } = self;
        let (index, records) = store.into_parts();

        (index, SlowRecords { records, dir, gate })
    }

    fn from_parts(index: Index, records: SlowRecords) -> Self {
        let SlowRecords { records, dir, gate } = records;

        Self {
            store: SqliteStore::from_parts(index, records),
            dir,
            gate,
        }
    }
}

impl Records for SlowRecords {
    async fn write(
        &mut self,
        pkid: NonZero<u16>,
        seq: u64,
        publish: PublishRef<'_>,
    ) -> Result<(), Error> {
        self.gate.pass().await?;
        self.records.write(pkid, seq, publish).await
    }

    async fn write_pubrel(&mut self, pkid: NonZero<u16>, seq: u64) -> Result<(), Error> {
        self.gate.pass().await?;
        self.records.write_pubrel(pkid, seq).await
    }

    async fn read(&mut self, pkid: NonZero<u16>) -> Result<StoredPublish, Error> {
        self.gate.pass().await?;
        self.records.read(pkid).await
    }

    async fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.gate.pass().await?;
        self.records.remove(pkid).await
    }

    async fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.gate.pass().await?;
        self.records.insert_received(pkid).await
    }

    async fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.gate.pass().await?;
        self.records.remove_received(pkid).await
    }

    /// Only the ones after the connection wait.
    async fn reset(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.records.reset(client_id).await
    }
}

type SlowClient<const BLOCKING: bool> = mcutt_tokio::Client<SlowStore<BLOCKING>>;

async fn slow_client<const BLOCKING: bool>()
-> (AsyncBroker, SlowClient<BLOCKING>, AsyncPeer, Control) {
    let gate = Gate::new();
    let dir = tempfile::tempdir().unwrap();
    let store = SlowStore {
        store: open(&dir),
        dir,
        gate: Arc::clone(&gate),
    };
    let (broker, client, peer) = resume(store, false).await;

    (broker, client, peer, Control(gate))
}

fn message(pkid: NonZero<u16>, payload: &[u8]) -> PublishBuilder<'_> {
    PublishBuilder::new("a/b", payload).qos(qos1(pkid))
}

fn open(dir: &TempDir) -> SqliteStore {
    SqliteStore::open(dir.path().join("mcutt.db")).unwrap()
}

/// Returns the packets that are really in the database, reading it again.
fn stored<const BLOCKING: bool>(store: SlowStore<BLOCKING>) -> Vec<(u16, EntryState)> {
    let SlowStore { store, dir, .. } = store;
    drop(store);
    let store = open(&dir);

    unacked(&store)
        .into_iter()
        .map(|pkid| (pkid.get(), store.state(pkid).unwrap().unwrap()))
        .collect()
}

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Creates a test for a store that waits, and one for a store that blocks the thread.
///
/// The runtime has only one thread.
macro_rules! both {
    ($($(#[$attr:meta])* $name:ident,)*) => {
        both!(@mode waiting, false, $($(#[$attr])* $name,)*);
        both!(@mode blocking, true, $($(#[$attr])* $name,)*);
    };
    (@mode $mode:ident, $blocking:literal, $($(#[$attr:meta])* $name:ident,)*) => {
        mod $mode {$(
            #[rstest::rstest]
            #[timeout(super::TEST_TIMEOUT)]
            #[tokio::test]
            $(#[$attr])*
            async fn $name() {
                super::$name::<$blocking>().await;
            }
        )*}
    };
}

both! {
    other_operations_continue,
    publish_not_polled,
    publish_dropped,
    ack_waits_for_the_store,
    into_store_waits,
    into_store_stores_the_last_changes,
    failed_publish,
    failed_pubrel_returns_the_reason,
    connection_lost_while_storing,
    panic_is_not_a_deadlock,
    #[should_panic(expected = "the store panicked")]
    into_store_panics_with_the_store,
}

async fn other_operations_continue<const BLOCKING: bool>() {
    let (_broker, client, mut peer, gate) = slow_client::<BLOCKING>().await;
    let (mut reader, writer) = client.split();
    let pkid = writer.reserve_pkid().unwrap();

    // Still waiting for the socket
    writer
        .publish(PublishBuilder::new("a/b", b"before"))
        .await
        .unwrap();

    let publisher = tokio::spawn({
        let writer = writer.clone();
        async move { writer.publish(message(pkid, b"slow")).await }
    });
    gate.started().await;

    // The identifiers are in RAM
    let other = writer.reserve_pkid().unwrap();
    writer.release_pkid(other).unwrap();
    writer.release_pkid(pkid).unwrap_err();

    // It's received, and the acknowledgement doesn't need the store
    peer.send(&publish_qos1("a/b", 7, false, b"in")).await;
    let (_, _, ack) = recv_publish(&mut reader).await;
    writer.ack(ack.unwrap()).await.unwrap();

    let before = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!(before.payload, b"before");
    assert_eq!(peer.expect_packet("PUBACK").await.pkid(), 7);
    // Nothing is sent before it's stored
    peer.assert_no_packet(SHORT).await;
    assert!(!publisher.is_finished());

    gate.allow(1);
    publisher.await.unwrap().unwrap();
    assert_publish(&mut peer, pkid, false, b"slow").await;
}

async fn publish_not_polled<const BLOCKING: bool>() {
    let (_broker, client, mut peer, gate) = slow_client::<BLOCKING>().await;
    let (first, second) = (
        client.reserve_pkid().unwrap(),
        client.reserve_pkid().unwrap(),
    );
    let (_reader, writer) = client.split();

    let mut publish = pin!(writer.publish(message(first, b"first")));
    assert!(poll_once(publish.as_mut()).await.is_none());

    // The future is still there, but the other ones don't need it
    gate.allow(2);
    writer.publish(message(second, b"second")).await.unwrap();
    assert_publish(&mut peer, first, false, b"first").await;
    assert_publish(&mut peer, second, false, b"second").await;

    publish.await.unwrap();
}

async fn publish_dropped<const BLOCKING: bool>() {
    let (_broker, client, mut peer, gate) = slow_client::<BLOCKING>().await;
    let pkid = client.reserve_pkid().unwrap();

    assert!(
        poll_once(client.publish(message(pkid, b"a")))
            .await
            .is_none()
    );
    gate.started().await;
    gate.allow(1);

    // Sent by the task, no one else is using the client
    assert_publish(&mut peer, pkid, false, b"a").await;
    assert_eq!(stored(client.into_store().await), [(1, EntryState::PubAck)]);
}

async fn ack_waits_for_the_store<const BLOCKING: bool>() {
    let (_broker, mut client, mut peer, gate) = slow_client::<BLOCKING>().await;
    peer.send(&publish_qos2("a/b", 7, false, b"in")).await;
    let (_, _, ack) = recv_publish(&mut client).await;
    let ack = ack.unwrap();

    // The PUBREC is sent also if it's dropped
    assert!(poll_once(client.ack(ack)).await.is_none());
    gate.started().await;
    peer.assert_no_packet(SHORT).await;
    gate.allow(1);
    assert_eq!(peer.expect_packet("PUBREC").await.pkid(), 7);

    // The same for the PUBCOMP, while waiting for the next packet
    peer.send(&pubrel(7)).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRel(_)));
    peer.assert_no_packet(SHORT).await;
    gate.allow(1);
    assert_eq!(peer.expect_packet("PUBCOMP").await.pkid(), 7);
}

async fn into_store_waits<const BLOCKING: bool>() {
    let (_broker, client, _peer, gate) = slow_client::<BLOCKING>().await;
    let pkid = client.reserve_pkid().unwrap();
    assert!(
        poll_once(client.publish(message(pkid, b"a")))
            .await
            .is_none()
    );

    let mut into_store = pin!(client.into_store());
    for _ in 0..3 {
        assert!(poll_once(into_store.as_mut()).await.is_none());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    gate.allow(1);
    assert_eq!(stored(into_store.await), [(1, EntryState::PubAck)]);
}

/// The last acknowledgement is handled by it.
async fn into_store_stores_the_last_changes<const BLOCKING: bool>() {
    let (_broker, mut client, mut peer, gate) = slow_client::<BLOCKING>().await;
    gate.open();
    for qos in [qos1, qos2, qos2] {
        send_publish(&client, b"a", qos).await;
    }

    peer.send(&[puback(1), pubrec(2)].concat()).await;
    for _ in 0..2 {
        client.recv().await.unwrap();
    }

    let expected = [(3, EntryState::PubRec), (2, EntryState::PubComp)];
    assert_eq!(stored(client.into_store().await), expected);
}

async fn failed_publish<const BLOCKING: bool>() {
    let (_broker, client, mut peer, gate) = slow_client::<BLOCKING>().await;
    gate.open();
    let pkid = client.reserve_pkid().unwrap();

    gate.fail.store(true, Ordering::SeqCst);
    let err = client.publish(message(pkid, b"a")).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Store);
    peer.assert_no_packet(SHORT).await;

    // Still connected, and with the same identifier
    gate.fail.store(false, Ordering::SeqCst);
    client.publish(message(pkid, b"b")).await.unwrap();
    assert_publish(&mut peer, pkid, false, b"b").await;
}

async fn failed_pubrel_returns_the_reason<const BLOCKING: bool>() {
    let (broker, mut client, mut peer, gate) = slow_client::<BLOCKING>().await;
    gate.open();
    send_publish(&client, b"a", qos2).await;
    peer.expect_packet("PUBLISH").await;

    gate.fail.store(true, Ordering::SeqCst);
    peer.send(&pubrec(1)).await;
    client.recv().await.unwrap();
    let err = client.recv().await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Store);
    peer.assert_closed().await;

    // Done again on the next connection
    gate.fail.store(false, Ordering::SeqCst);
    let accept = broker.accept_later(connack(true, 0));
    client.connect(&url(&broker)).await.unwrap();
    let (mut peer, _) = accept.await.unwrap();
    let mut recv = pin!(client.recv());
    assert!(poll_once(recv.as_mut()).await.is_none());
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), 1);
}

async fn connection_lost_while_storing<const BLOCKING: bool>() {
    let (broker, client, peer, gate) = slow_client::<BLOCKING>().await;
    let pkid = client.reserve_pkid().unwrap();
    let (mut reader, writer) = client.split();

    let mut publish = pin!(writer.publish(message(pkid, b"a")));
    assert!(poll_once(publish.as_mut()).await.is_none());
    drop(peer);
    reader.recv().await.unwrap_err();

    // The connection waits for the operation
    let accept = broker.accept_later(connack(true, 0));
    let url = url(&broker);
    let mut connect = Box::pin(reader.connect(&url));
    let waiting = tokio::time::timeout(SHORT, connect.as_mut()).await;
    assert!(waiting.is_err());

    gate.open();
    connect.as_mut().await.unwrap();
    drop(connect);
    // It's stored
    publish.await.unwrap();
    let (mut peer, _) = accept.await.unwrap();
    assert!(poll_once(reader.recv()).await.is_none());
    assert_publish(&mut peer, pkid, true, b"a").await;
}

async fn panic_is_not_a_deadlock<const BLOCKING: bool>() {
    let (_broker, client, mut peer, gate) = slow_client::<BLOCKING>().await;
    gate.open();
    gate.panic.store(true, Ordering::SeqCst);
    let pkid = client.reserve_pkid().unwrap();
    let (mut reader, writer) = client.split();

    writer.publish(message(pkid, b"a")).await.unwrap_err();
    peer.assert_closed().await;
    writer.reserve_pkid().unwrap_err();
    reader.recv().await.unwrap_err();
    let _: Result<(), Error> = writer.disconnect().await;
}

async fn into_store_panics_with_the_store<const BLOCKING: bool>() {
    let (_broker, client, _peer, gate) = slow_client::<BLOCKING>().await;
    gate.open();
    gate.panic.store(true, Ordering::SeqCst);
    let pkid = client.reserve_pkid().unwrap();
    client.publish(message(pkid, b"a")).await.unwrap_err();

    client.into_store().await;
}

/// The operations are tasks of the runtime used to connect.
#[test]
fn runtime_shut_down() {
    let first = tokio::runtime::Runtime::new().unwrap();
    let (_broker, client, _peer, gate) = first.block_on(slow_client::<false>());
    let pkid = client.reserve_pkid().unwrap();
    first.block_on(async {
        assert!(
            poll_once(client.publish(message(pkid, b"a")))
                .await
                .is_none()
        );
        gate.started().await;
    });
    drop(first);

    let second = tokio::runtime::Runtime::new().unwrap();
    second.block_on(async {
        let err = client.publish(message(pkid, b"a")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);
        // It was never written
        gate.open();
        assert_eq!(
            stored(client.into_store().await),
            [(1, EntryState::Reserved); 0]
        );
    });
}
