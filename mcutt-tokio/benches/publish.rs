//! Benchmarks to send packets.
//!
//! They need a broker without TLS on `127.0.0.1`. Use `task bench` to start it and run all the
//! benchmarks, or `cargo bench -p mcutt-tokio --bench publish` if it's already running.
//!
//! The broker of `task bench` logs every packet, so the ones that wait for its answers are slower
//! than without the logs.
//!
//! A different broker should have `set_tcp_nodelay true`. It's not the default of `mosquitto`, and
//! without it the answers can wait about 40 ms for a delayed ACK.

use std::hint::black_box;
use std::num::NonZero;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mcutt_tokio::mcutt_packets::v3::Qos;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::{Client, Options, Receiver, Sender};
use tokio::task::JoinSet;

use self::common::{PAYLOADS, bench_async, connect, disconnect, runtime};

mod common;

const CLIENT_ID: &str = "mcutt-tokio-bench";

/// Returns the smallest message, the same one of the benchmark in `mcutt-sync`.
fn message() -> PublishBuilder<'static> {
    PublishBuilder::new("topic", &[42])
}

fn packet(c: &mut Criterion) {
    let rt = runtime();
    let client = rt.block_on(connect(CLIENT_ID, Options::new())).unwrap();

    c.bench_function("tokio publish packet", |b| {
        bench_async(b, &rt, async |iters| {
            for _ in 0..iters {
                client.publish(black_box(message())).await.unwrap();
            }
        });
    });

    disconnect(&rt, &client);
}

fn payload(c: &mut Criterion) {
    let rt = runtime();
    let client = rt.block_on(connect(CLIENT_ID, Options::new())).unwrap();

    let mut group = c.benchmark_group("tokio publish payload");

    for size in PAYLOADS {
        let payload = vec![42; size];
        let publish = PublishBuilder::new("topic", &payload);

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::from_parameter(size), |b| {
            bench_async(b, &rt, async |iters| {
                for _ in 0..iters {
                    client.publish(black_box(publish)).await.unwrap();
                }
            });
        });
    }

    group.finish();
    disconnect(&rt, &client);
}

/// Publishes a message and waits until it's completely acknowledged.
async fn publish_acked(client: &mut Client, qos: Qos) {
    let pkid = client.reserve_pkid().unwrap();
    let qos = match qos {
        Qos::AtMostOnce => unreachable!("it's never acknowledged"),
        Qos::AtLeastOnce => PublishQos::AtLeastOnce { pkid, dup: false },
        Qos::ExactlyOnce => PublishQos::ExactlyOnce { pkid, dup: false },
    };

    client.publish(black_box(message()).qos(qos)).await.unwrap();

    loop {
        let acked = match client.recv().await.unwrap() {
            Packet::PubAck(ack) => ack.pkid().read(),
            Packet::PubComp(comp) => comp.pkid().read(),
            // The client responds to the PUBREC
            _ => continue,
        };

        assert_eq!(acked, pkid);

        return;
    }
}

fn round_trip(c: &mut Criterion) {
    let rt = runtime();
    let mut client = rt.block_on(connect(CLIENT_ID, Options::new())).unwrap();

    let mut group = c.benchmark_group("tokio publish round trip");
    group.throughput(Throughput::Elements(1));

    for (name, qos) in [("qos1", Qos::AtLeastOnce), ("qos2", Qos::ExactlyOnce)] {
        group.bench_function(name, |b| {
            bench_async(b, &rt, async |iters| {
                for _ in 0..iters {
                    publish_acked(&mut client, qos).await;
                }
            });
        });
    }

    group.finish();
    disconnect(&rt, &client);
}

fn inflight(c: &mut Criterion) {
    let rt = runtime();

    let mut group = c.benchmark_group("tokio publish inflight");
    group.throughput(Throughput::Elements(1));

    for max in [1, 16, 64] {
        let options = Options::new().max_inflight(NonZero::new(max).unwrap());
        let client = rt.block_on(connect(CLIENT_ID, options)).unwrap();
        let (mut reader, writer) = client.split();

        group.bench_function(BenchmarkId::from_parameter(max), |b| {
            bench_async(b, &rt, async |iters| {
                let writer = writer.clone();
                let send = tokio::spawn(async move {
                    for _ in 0..iters {
                        let pkid = writer.reserve_pkid().unwrap();
                        let qos = PublishQos::AtLeastOnce { pkid, dup: false };

                        writer.publish(black_box(message()).qos(qos)).await.unwrap();
                    }
                });

                let mut acked = 0;
                while acked < iters {
                    if let Packet::PubAck(_) = reader.recv().await.unwrap() {
                        acked += 1;
                    }
                }

                send.await.unwrap();
            });
        });

        disconnect(&rt, &writer);
    }

    group.finish();
}

fn writers(c: &mut Criterion) {
    let rt = runtime();
    let client = rt.block_on(connect(CLIENT_ID, Options::new())).unwrap();
    let (_reader, writer) = client.split();

    let mut group = c.benchmark_group("tokio publish writers");
    group.throughput(Throughput::Elements(1));

    for tasks in [1, 4, 16] {
        group.bench_function(BenchmarkId::from_parameter(tasks), |b| {
            bench_async(b, &rt, async |iters| {
                let mut set = JoinSet::new();

                for task in 0..tasks {
                    let writer = writer.clone();
                    // The first tasks send the remainder
                    let count = iters / tasks + u64::from(task < iters % tasks);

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
    disconnect(&rt, &writer);
}

criterion_group!(benches, packet, payload, round_trip, inflight, writers);
criterion_main!(benches);
