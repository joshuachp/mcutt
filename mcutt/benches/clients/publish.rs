//! Benchmarks to send packets.
//!
//! The `sync-tls` and `tokio-tls` ones use TLS, to compare its cost for the same payload.

use std::hint::black_box;
use std::num::NonZero;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group};
use mcutt::mcutt_packets::v3::Qos;
use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt::mcutt_sync::{Options, Sender as _};
use mcutt::mcutt_tokio::Sender as _;
use tokio::task::JoinSet;

use crate::common::sync_client::bench_batch;
use crate::common::tokio_client::{bench_async, runtime};
use crate::common::{MAX_SEND, PAYLOADS, message, sync_client, tokio_client};

const SYNC_ID: &str = "mcutt-bench-sync";
const SYNC_TLS_ID: &str = "mcutt-bench-sync-tls";
const TOKIO_ID: &str = "mcutt-bench-tokio";
const TOKIO_TLS_ID: &str = "mcutt-bench-tokio-tls";

fn packet(c: &mut Criterion) {
    let rt = runtime();
    let sync = sync_client::connect(SYNC_ID, Options::new()).unwrap();
    let tokio = rt
        .block_on(tokio_client::connect(TOKIO_ID, Options::new()))
        .unwrap();

    let mut group = c.benchmark_group("publish packet");

    group.bench_function("sync", |b| {
        b.iter(|| sync.publish(black_box(message())).unwrap());
    });

    group.bench_function("tokio", |b| {
        bench_async(b, &rt, async |iters| {
            for _ in 0..iters {
                tokio.publish(black_box(message())).await.unwrap();
            }
        });
    });

    group.finish();
    sync_client::disconnect(&sync);
    tokio_client::disconnect(&rt, &tokio);
}

fn payload(c: &mut Criterion) {
    let rt = runtime();
    // The biggest payload is over the default with the headers
    let options = Options::new().max_send_size(MAX_SEND);
    let sync = sync_client::connect(SYNC_ID, options).unwrap();
    let sync_tls = sync_client::connect_tls(SYNC_TLS_ID, options).unwrap();
    let tokio = rt
        .block_on(tokio_client::connect(TOKIO_ID, options))
        .unwrap();
    let tokio_tls = rt
        .block_on(tokio_client::connect_tls(TOKIO_TLS_ID, options))
        .unwrap();

    let mut group = c.benchmark_group("publish payload");

    for size in PAYLOADS {
        let payload = vec![42; size];
        let publish = PublishBuilder::new("topic", &payload);

        group.throughput(Throughput::Bytes(size as u64));

        for (name, client) in [("sync", &sync), ("sync-tls", &sync_tls)] {
            group.bench_function(BenchmarkId::new(name, size), |b| {
                b.iter(|| client.publish(black_box(publish)).unwrap());
            });
        }

        for (name, client) in [("tokio", &tokio), ("tokio-tls", &tokio_tls)] {
            group.bench_function(BenchmarkId::new(name, size), |b| {
                bench_async(b, &rt, async |iters| {
                    for _ in 0..iters {
                        client.publish(black_box(publish)).await.unwrap();
                    }
                });
            });
        }
    }

    group.finish();

    for client in [&sync, &sync_tls] {
        sync_client::disconnect(client);
    }
    for client in [&tokio, &tokio_tls] {
        tokio_client::disconnect(&rt, client);
    }
}

fn round_trip(c: &mut Criterion) {
    let rt = runtime();
    let mut sync = sync_client::connect(SYNC_ID, Options::new()).unwrap();
    let mut tokio = rt
        .block_on(tokio_client::connect(TOKIO_ID, Options::new()))
        .unwrap();

    let mut group = c.benchmark_group("publish round trip");
    group.throughput(Throughput::Elements(1));

    for (name, qos) in [("qos1", Qos::AtLeastOnce), ("qos2", Qos::ExactlyOnce)] {
        group.bench_function(BenchmarkId::new("sync", name), |b| {
            b.iter(|| sync_client::publish_acked(&mut sync, message(), qos));
        });

        group.bench_function(BenchmarkId::new("tokio", name), |b| {
            bench_async(b, &rt, async |iters| {
                for _ in 0..iters {
                    tokio_client::publish_acked(&mut tokio, message(), qos).await;
                }
            });
        });
    }

    group.finish();
    sync_client::disconnect(&sync);
    tokio_client::disconnect(&rt, &tokio);
}

fn inflight(c: &mut Criterion) {
    let rt = runtime();

    let mut group = c.benchmark_group("publish inflight");
    group.throughput(Throughput::Elements(1));

    for max in [1, 16, 64] {
        let options = Options::new().max_inflight(NonZero::new(max).unwrap());

        let (mut reader, writer) = sync_client::connect(SYNC_ID, options).unwrap().split();
        group.bench_function(BenchmarkId::new("sync", max), |b| {
            bench_batch(b, |iters| {
                sync_client::publish_inflight(&mut reader, &writer, iters);
            });
        });
        sync_client::disconnect(&writer);

        let (mut reader, writer) = rt
            .block_on(tokio_client::connect(TOKIO_ID, options))
            .unwrap()
            .split();
        group.bench_function(BenchmarkId::new("tokio", max), |b| {
            bench_async(b, &rt, async |iters| {
                tokio_client::publish_inflight(&mut reader, &writer, iters).await;
            });
        });
        tokio_client::disconnect(&rt, &writer);
    }

    group.finish();
}

/// Returns the messages sent by one of the writers, the first ones send the remainder.
fn writer_count(iters: u64, writers: u64, index: u64) -> u64 {
    iters / writers + u64::from(index < iters % writers)
}

fn writers(c: &mut Criterion) {
    let rt = runtime();
    let (_sync_reader, sync) = sync_client::connect(SYNC_ID, Options::new())
        .unwrap()
        .split();
    let (_tokio_reader, tokio) = rt
        .block_on(tokio_client::connect(TOKIO_ID, Options::new()))
        .unwrap()
        .split();

    let mut group = c.benchmark_group("publish writers");
    group.throughput(Throughput::Elements(1));

    for writers in [1, 4, 16] {
        // Each writer is a thread
        group.bench_function(BenchmarkId::new("sync", writers), |b| {
            bench_batch(b, |iters| {
                // It panics if one of the threads did
                std::thread::scope(|s| {
                    for index in 0..writers {
                        let writer = sync.clone();
                        let count = writer_count(iters, writers, index);

                        s.spawn(move || {
                            for _ in 0..count {
                                writer.publish(black_box(message())).unwrap();
                            }
                        });
                    }
                });
            });
        });

        // Each writer is a task
        group.bench_function(BenchmarkId::new("tokio", writers), |b| {
            bench_async(b, &rt, async |iters| {
                let mut set = JoinSet::new();

                for index in 0..writers {
                    let writer = tokio.clone();
                    let count = writer_count(iters, writers, index);

                    set.spawn(async move {
                        for _ in 0..count {
                            writer.publish(black_box(message())).await.unwrap();
                        }
                    });
                }

                // It panics if one of the tasks did
                set.join_all().await;
            });
        });
    }

    group.finish();
    sync_client::disconnect(&sync);
    tokio_client::disconnect(&rt, &tokio);
}

criterion_group! {
    name = benches;
    config = crate::config();
    targets = packet, payload, round_trip, inflight, writers
}
