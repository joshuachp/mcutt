//! Benchmarks to compare the stores of the packets, with the messages that are acknowledged.
//!
//! They need a broker without TLS on `127.0.0.1`. Use `task bench` to start it and run all the
//! benchmarks, or `cargo bench -p mcutt-sync --bench store` if it's already running.
//!
//! Each benchmark is repeated with these stores:
//!
//! - `memory`: the packets are only in memory.
//! - `sqlite`: a database with the default settings, it doesn't wait for the disk.
//! - `sqlite-full`: a database with `synchronous` set to `FULL`, it waits for the disk on every change.
//!
//! The results depend on the disk with the target directory of Cargo, where the databases are created.
//! With a file system in memory, `sqlite-full` would not be slower.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use criterion::measurement::WallTime;
use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_store::{MemoryStore, SqliteStore, Store};
use mcutt_sync::{Client, Receiver, Sender};
use rusqlite::Connection;
use tempfile::TempDir;

use self::common::{BROKER, PAYLOADS, connect_with, disconnect, publish_acked};

mod common;

/// Returns the smallest message, the same one of the `publish` benchmarks.
fn message() -> PublishBuilder<'static> {
    PublishBuilder::new("topic", &[42])
}

/// Default number of samples of criterion.
const SAMPLES: usize = 100;
/// Samples for the store that waits for the disk, since each iteration is slow.
const SLOW_SAMPLES: usize = 10;

/// Directory for the databases of a benchmark, it's deleted when dropped.
struct Databases(TempDir);

impl Databases {
    fn new() -> Self {
        // Not in the default directory, it's often in memory
        Self(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// Creates a database with the default settings.
    fn normal(&self, name: &str) -> SqliteStore {
        SqliteStore::open(self.path(name)).unwrap()
    }

    /// Creates a database that waits for the disk on every change.
    fn full(&self, name: &str) -> SqliteStore {
        let conn = Connection::open(self.path(name)).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "synchronous", "FULL").unwrap();

        SqliteStore::from_connection(conn).unwrap()
    }
}

fn connect<T>(store: T) -> eyre::Result<Client<T>>
where
    T: Store + Send,
{
    let builder = Client::builder("mcutt-sync-bench-store")
        .store(store)
        .without_tls();

    connect_with(builder, BROKER)
}

fn bench_round_trip<T>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: BenchmarkId,
    store: T,
    message: PublishBuilder<'_>,
    qos: Qos,
) where
    T: Store + Send,
{
    let mut client = connect(store).unwrap();

    group.bench_function(id, |b| {
        b.iter(|| publish_acked(&mut client, message, qos));
    });

    disconnect(&client);
}

fn round_trip(c: &mut Criterion) {
    for (name, qos) in [("qos1", Qos::AtLeastOnce), ("qos2", Qos::ExactlyOnce)] {
        let databases = Databases::new();
        let mut group = c.benchmark_group(format!("sync store round trip {name}"));
        group.throughput(Throughput::Elements(1));

        let id = BenchmarkId::from_parameter("memory");
        bench_round_trip(&mut group, id, MemoryStore::new(), message(), qos);

        let id = BenchmarkId::from_parameter("sqlite");
        bench_round_trip(&mut group, id, databases.normal("normal"), message(), qos);

        group.sample_size(SLOW_SAMPLES);
        let id = BenchmarkId::from_parameter("sqlite-full");
        bench_round_trip(&mut group, id, databases.full("full"), message(), qos);

        group.finish();
    }
}

fn payload(c: &mut Criterion) {
    let databases = Databases::new();
    let qos = Qos::AtLeastOnce;

    let mut group = c.benchmark_group("sync store payload");

    for size in PAYLOADS {
        let payload = vec![42; size];
        let message = PublishBuilder::new("topic", &payload);

        group.throughput(Throughput::Bytes(size as u64));
        group.sample_size(SAMPLES);

        let id = BenchmarkId::new("memory", size);
        bench_round_trip(&mut group, id, MemoryStore::new(), message, qos);

        let id = BenchmarkId::new("sqlite", size);
        let store = databases.normal(&format!("normal-{size}"));
        bench_round_trip(&mut group, id, store, message, qos);

        group.sample_size(SLOW_SAMPLES);
        let id = BenchmarkId::new("sqlite-full", size);
        let store = databases.full(&format!("full-{size}"));
        bench_round_trip(&mut group, id, store, message, qos);
    }

    group.finish();
}

fn bench_inflight<T>(group: &mut BenchmarkGroup<'_, WallTime>, name: &str, store: T)
where
    T: Store + Send,
{
    // The default is 64 messages in flight
    let client = connect(store).unwrap();
    let (mut reader, writer) = client.split();

    group.bench_function(name, |b| {
        b.iter_custom(|iters| {
            let start = Instant::now();

            std::thread::scope(|s| {
                s.spawn(|| {
                    for _ in 0..iters {
                        let pkid = writer.reserve_pkid().unwrap();
                        let qos = PublishQos::AtLeastOnce { pkid, dup: false };

                        writer.publish(black_box(message()).qos(qos)).unwrap();
                    }
                });

                let mut acked = 0;
                while acked < iters {
                    if let Packet::PubAck(_) = reader.recv().unwrap() {
                        acked += 1;
                    }
                }
            });

            start.elapsed()
        });
    });

    disconnect(&writer);
}

fn inflight(c: &mut Criterion) {
    let databases = Databases::new();

    let mut group = c.benchmark_group("sync store inflight");
    group.throughput(Throughput::Elements(1));

    bench_inflight(&mut group, "memory", MemoryStore::new());
    bench_inflight(&mut group, "sqlite", databases.normal("normal"));

    group.sample_size(SLOW_SAMPLES);
    bench_inflight(&mut group, "sqlite-full", databases.full("full"));

    group.finish();
}

criterion_group!(benches, round_trip, payload, inflight);
criterion_main!(benches);
