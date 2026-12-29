//! Benchmarks to send packets.
//!
//! They need a broker without TLS on `127.0.0.1`. Use `task bench` to start it and run all the
//! benchmarks, or `cargo bench -p mcutt-sync --bench publish` if it's already running.
//!
//! The broker of `task bench` logs every packet, so the ones that wait for its answers are slower
//! than without the logs.
//!
//! A different broker should have `set_tcp_nodelay true`. It's not the default of `mosquitto`, and
//! without it the answers can wait about 40 ms for a delayed ACK.

use std::hint::black_box;
use std::num::NonZero;
use std::time::Instant;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::{Client, Options, Receiver, Sender};

use self::common::{PAYLOADS, connect, disconnect};

mod common;

const CLIENT_ID: &str = "mcutt-sync-bench";

/// Returns the smallest message, the same one of the benchmark in `mcutt-tokio`.
fn message() -> PublishBuilder<'static> {
    PublishBuilder::new("topic", &[42])
}

fn packet(c: &mut Criterion) {
    let client = connect(CLIENT_ID, Options::new()).unwrap();

    c.bench_function("sync publish packet", |b| {
        b.iter(|| client.publish(black_box(message())).unwrap());
    });

    disconnect(&client);
}

fn payload(c: &mut Criterion) {
    let client = connect(CLIENT_ID, Options::new()).unwrap();

    let mut group = c.benchmark_group("sync publish payload");

    for size in PAYLOADS {
        let payload = vec![42; size];
        let publish = PublishBuilder::new("topic", &payload);

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::from_parameter(size), |b| {
            b.iter(|| client.publish(black_box(publish)).unwrap());
        });
    }

    group.finish();
    disconnect(&client);
}

/// Publishes a message and waits until it's completely acknowledged.
fn publish_acked(client: &mut Client, qos: Qos) {
    let pkid = client.reserve_pkid().unwrap();
    let qos = match qos {
        Qos::AtMostOnce => unreachable!("it's never acknowledged"),
        Qos::AtLeastOnce => PublishQos::AtLeastOnce { pkid, dup: false },
        Qos::ExactlyOnce => PublishQos::ExactlyOnce { pkid, dup: false },
    };

    client.publish(black_box(message()).qos(qos)).unwrap();

    loop {
        let acked = match client.recv().unwrap() {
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
    let mut client = connect(CLIENT_ID, Options::new()).unwrap();

    let mut group = c.benchmark_group("sync publish round trip");
    group.throughput(Throughput::Elements(1));

    for (name, qos) in [("qos1", Qos::AtLeastOnce), ("qos2", Qos::ExactlyOnce)] {
        group.bench_function(name, |b| {
            b.iter(|| publish_acked(&mut client, qos));
        });
    }

    group.finish();
    disconnect(&client);
}

fn inflight(c: &mut Criterion) {
    let mut group = c.benchmark_group("sync publish inflight");
    group.throughput(Throughput::Elements(1));

    for max in [1, 16, 64] {
        let options = Options::new().max_inflight(NonZero::new(max).unwrap());
        let client = connect(CLIENT_ID, options).unwrap();
        let (mut reader, writer) = client.split();

        group.bench_function(BenchmarkId::from_parameter(max), |b| {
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

    group.finish();
}

fn writers(c: &mut Criterion) {
    let client = connect(CLIENT_ID, Options::new()).unwrap();
    let (_reader, writer) = client.split();

    let mut group = c.benchmark_group("sync publish writers");
    group.throughput(Throughput::Elements(1));

    for threads in [1, 4, 16] {
        group.bench_function(BenchmarkId::from_parameter(threads), |b| {
            b.iter_custom(|iters| {
                let start = Instant::now();

                // It panics if one of the threads did
                std::thread::scope(|s| {
                    for thread in 0..threads {
                        let writer = writer.clone();
                        // The first threads send the remainder
                        let count = iters / threads + u64::from(thread < iters % threads);

                        s.spawn(move || {
                            for _ in 0..count {
                                writer.publish(black_box(message())).unwrap();
                            }
                        });
                    }
                });

                start.elapsed()
            });
        });
    }

    group.finish();
    disconnect(&writer);
}

criterion_group!(benches, packet, payload, round_trip, inflight, writers);
criterion_main!(benches);
