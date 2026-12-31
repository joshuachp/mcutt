//! Benchmarks to compare the stores of the packets, with the messages that are acknowledged.
//!
//! Each group has the results of all the clients, with these stores:
//!
//! - `memory`: the packets are only in memory.
//! - `sqlite`: a database with the default settings, it doesn't wait for the disk.
//! - `sqlite-full`: a database with `synchronous` set to `FULL`, it waits for the disk on every change.
//!   It always uses 10 samples, the `--sample-size` argument is only for the other ones.
//!
//! The results depend on the disk with the target directory of Cargo, where the databases are created.
//! With a file system in memory, `sqlite-full` would not be slower.

use criterion::measurement::WallTime;
use criterion::{BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group};
use mcutt::mcutt_packets::v3::Qos;
use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt::mcutt_store::asynchronous::send::AsyncStore;
use mcutt::mcutt_store::{MemoryStore, SqliteStore, Store};
use rusqlite::Connection;
use tempfile::TempDir;
use tokio::runtime::Runtime;

use crate::common::sync_client::bench_batch;
use crate::common::tokio_client::{bench_async, runtime};
use crate::common::{PAYLOADS, message, sync_client, tokio_client};

const SYNC_ID: &str = "mcutt-bench-sync-store";
const TOKIO_ID: &str = "mcutt-bench-tokio-store";

/// Samples for the store that waits for the disk, since each iteration is slow.
const SLOW_SAMPLES: usize = 10;

/// Creates a database with the default settings.
fn normal(dir: &TempDir) -> SqliteStore {
    SqliteStore::open(dir.path().join("normal")).unwrap()
}

/// Creates a database that waits for the disk on every change.
fn full(dir: &TempDir) -> SqliteStore {
    let conn = Connection::open(dir.path().join("full")).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "synchronous", "FULL").unwrap();

    SqliteStore::from_connection(conn).unwrap()
}

/// Function to measure with each client, and each store.
trait Bench {
    fn sync<T>(&self, group: &mut BenchmarkGroup<'_, WallTime>, id: BenchmarkId, store: T)
    where
        T: Store + Send;

    fn tokio<T>(
        &self,
        rt: &Runtime,
        group: &mut BenchmarkGroup<'_, WallTime>,
        id: BenchmarkId,
        store: T,
    ) where
        T: AsyncStore;
}

/// Benchmark to repeat with each client and store.
struct Case<B> {
    /// Input of the benchmark, if the group has more than one.
    parameter: Option<String>,
    throughput: Throughput,
    bench: B,
}

impl<B> Case<B> {
    /// Returns the id for the names of a client and a store.
    fn id(&self, name: &str) -> BenchmarkId {
        match &self.parameter {
            Some(parameter) => BenchmarkId::new(name, parameter),
            None => BenchmarkId::from_parameter(name),
        }
    }
}

/// Creates the directory for the databases of a client, it's deleted when dropped.
fn database_dir() -> TempDir {
    // Not in the default directory, it's often in memory
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// Runs all the benchmarks of a group, with all the stores and clients.
fn bench_group<B>(c: &mut Criterion, name: &str, cases: &[Case<B>])
where
    B: Bench,
{
    let rt = runtime();
    let mut group = c.benchmark_group(name);

    for case in cases {
        let (sync, tokio) = (database_dir(), database_dir());
        let bench = &case.bench;

        group.throughput(case.throughput.clone());

        bench.sync(&mut group, case.id("sync-memory"), MemoryStore::new());
        bench.tokio(&rt, &mut group, case.id("tokio-memory"), MemoryStore::new());

        bench.sync(&mut group, case.id("sync-sqlite"), normal(&sync));
        bench.tokio(&rt, &mut group, case.id("tokio-sqlite"), normal(&tokio));
    }

    // It can't be reset to the default for the other stores, so this one is the last
    group.sample_size(SLOW_SAMPLES);

    for case in cases {
        let (sync, tokio) = (database_dir(), database_dir());
        let bench = &case.bench;

        group.throughput(case.throughput.clone());

        bench.sync(&mut group, case.id("sync-sqlite-full"), full(&sync));
        bench.tokio(&rt, &mut group, case.id("tokio-sqlite-full"), full(&tokio));
    }

    group.finish();
}

/// Publishes a message and waits for its acknowledgement.
struct RoundTrip<'a> {
    message: PublishBuilder<'a>,
    qos: Qos,
}

impl Bench for RoundTrip<'_> {
    fn sync<T>(&self, group: &mut BenchmarkGroup<'_, WallTime>, id: BenchmarkId, store: T)
    where
        T: Store + Send,
    {
        let mut client = sync_client::connect_store(SYNC_ID, store).unwrap();

        group.bench_function(id, |b| {
            b.iter(|| sync_client::publish_acked(&mut client, self.message, self.qos));
        });

        sync_client::disconnect(&client);
    }

    fn tokio<T>(
        &self,
        rt: &Runtime,
        group: &mut BenchmarkGroup<'_, WallTime>,
        id: BenchmarkId,
        store: T,
    ) where
        T: AsyncStore,
    {
        let mut client = rt
            .block_on(tokio_client::connect_store(TOKIO_ID, store))
            .unwrap();

        group.bench_function(id, |b| {
            bench_async(b, rt, async |iters| {
                for _ in 0..iters {
                    tokio_client::publish_acked(&mut client, self.message, self.qos).await;
                }
            });
        });

        tokio_client::disconnect(rt, &client);
    }
}

/// Publishes many messages while receiving the acknowledgements, the default is 64 in flight.
struct Inflight;

impl Bench for Inflight {
    fn sync<T>(&self, group: &mut BenchmarkGroup<'_, WallTime>, id: BenchmarkId, store: T)
    where
        T: Store + Send,
    {
        let (mut reader, writer) = sync_client::connect_store(SYNC_ID, store).unwrap().split();

        group.bench_function(id, |b| {
            bench_batch(b, |iters| {
                sync_client::publish_inflight(&mut reader, &writer, iters);
            });
        });

        sync_client::disconnect(&writer);
    }

    fn tokio<T>(
        &self,
        rt: &Runtime,
        group: &mut BenchmarkGroup<'_, WallTime>,
        id: BenchmarkId,
        store: T,
    ) where
        T: AsyncStore,
    {
        let (mut reader, writer) = rt
            .block_on(tokio_client::connect_store(TOKIO_ID, store))
            .unwrap()
            .split();

        group.bench_function(id, |b| {
            bench_async(b, rt, async |iters| {
                tokio_client::publish_inflight(&mut reader, &writer, iters).await;
            });
        });

        tokio_client::disconnect(rt, &writer);
    }
}

fn round_trip(c: &mut Criterion) {
    let cases = [("qos1", Qos::AtLeastOnce), ("qos2", Qos::ExactlyOnce)].map(|(name, qos)| Case {
        parameter: Some(name.to_string()),
        throughput: Throughput::Elements(1),
        bench: RoundTrip {
            message: message(),
            qos,
        },
    });

    bench_group(c, "store round trip", &cases);
}

fn payload(c: &mut Criterion) {
    let payloads = PAYLOADS.map(|size| vec![42; size]);
    let cases = payloads.each_ref().map(|payload| Case {
        parameter: Some(payload.len().to_string()),
        throughput: Throughput::Bytes(payload.len() as u64),
        bench: RoundTrip {
            message: PublishBuilder::new("topic", payload),
            qos: Qos::AtLeastOnce,
        },
    });

    bench_group(c, "store payload", &cases);
}

fn inflight(c: &mut Criterion) {
    let case = Case {
        parameter: None,
        throughput: Throughput::Elements(1),
        bench: Inflight,
    };

    bench_group(c, "store inflight", &[case]);
}

criterion_group! {
    name = benches;
    config = crate::config();
    targets = round_trip, payload, inflight
}
