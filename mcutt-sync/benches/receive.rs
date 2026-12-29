//! Benchmarks to receive packets.
//!
//! They need a broker without TLS on `127.0.0.1`. Use `task bench` to start it and run all the
//! benchmarks, or `cargo bench -p mcutt-sync --bench receive` if it's already running.
//!
//! The messages are published by another client, so the time includes sending them and the broker.
//! It's useful to find regressions, but it's not the time of only `recv`. The broker of `task bench`
//! also logs every packet, it's faster without the logs.
//!
//! Each batch is sent before receiving it, while in `mcutt-tokio` it's done concurrently. So the
//! results of the two clients are not completely comparable.
//!
//! A different broker should have `set_tcp_nodelay true`. It's not the default of `mosquitto`, and
//! without it the answers can wait about 40 ms for a delayed ACK.

use std::hint::black_box;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_sync::{Options, ReaderHalf, Receiver, Sender, WriterHalf};

use self::common::{PAYLOADS, connect, disconnect};

mod common;

const TOPIC: &str = "mcutt/bench/sync/receive";

/// Messages sent before waiting for all of them to be received.
///
/// The broker drops the messages if there are too many in the queue of a client.
const BATCH: u64 = 64;

/// Timeout for a sample, otherwise the benchmark would wait forever for a message that was dropped.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Closes the connection after the timeout, so `recv` returns an error.
///
/// It's stopped when the returned value is dropped.
fn watchdog(writer: &WriterHalf) -> mpsc::Sender<()> {
    let (tx, rx) = mpsc::channel();
    let writer = writer.clone();

    std::thread::spawn(move || {
        if rx.recv_timeout(TIMEOUT) == Err(RecvTimeoutError::Timeout) {
            eprintln!("some messages were not received, the broker dropped them");

            disconnect(&writer);
        }
    });

    tx
}

/// Connects the client that receives the messages.
fn subscriber(qos: RequestedQos) -> eyre::Result<(ReaderHalf, WriterHalf)> {
    let mut client = connect("mcutt-sync-bench-subscriber", Options::new())?;

    client.subscribe(&[SubscribeFilter { topic: TOPIC, qos }])?;

    while !matches!(client.recv()?, Packet::SubAck(_)) {}

    Ok(client.split())
}

/// Connects the client that sends the messages, its acknowledgements are received by another thread.
fn publisher() -> eyre::Result<WriterHalf> {
    let client = connect("mcutt-sync-bench-publisher", Options::new())?;
    let (mut reader, writer) = client.split();

    // Until the connection is closed at the end of the benchmark
    std::thread::spawn(move || while reader.recv().is_ok() {});

    Ok(writer)
}

fn send(writer: &WriterHalf, payload: &[u8], acked: bool, count: u64) {
    for _ in 0..count {
        let mut publish = PublishBuilder::new(TOPIC, payload);

        if acked {
            let pkid = writer.reserve_pkid().unwrap();
            publish = publish.qos(PublishQos::AtLeastOnce { pkid, dup: false });
        }

        writer.publish(publish).unwrap();
    }
}

fn receive(reader: &mut ReaderHalf, writer: &WriterHalf, acked: bool, count: u64) {
    let mut received = 0;

    while received < count {
        let ack = match reader.recv().unwrap() {
            Packet::Publish(publish) => {
                black_box(publish.payload());
                received += 1;

                publish.ack()
            }
            _ => continue,
        };

        assert_eq!(ack.is_some(), acked);

        if let Some(ack) = ack {
            writer.ack(ack).unwrap();
        }
    }
}

fn bench(c: &mut Criterion, name: &str, requested: RequestedQos, acked: bool) {
    let (mut reader, writer) = subscriber(requested).unwrap();
    let publisher = publisher().unwrap();

    let mut group = c.benchmark_group(name);

    for size in PAYLOADS {
        let payload = vec![42; size];

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::from_parameter(size), |b| {
            b.iter_custom(|iters| {
                let _watchdog = watchdog(&writer);
                let mut left = iters;

                let start = Instant::now();

                while left > 0 {
                    let count = left.min(BATCH);
                    left -= count;

                    send(&publisher, &payload, acked, count);
                    receive(&mut reader, &writer, acked, count);
                }

                start.elapsed()
            });
        });
    }

    group.finish();
    disconnect(&publisher);
    disconnect(&writer);
}

fn qos0(c: &mut Criterion) {
    bench(c, "sync receive qos0", RequestedQos::AtMostOnce, false);
}

fn ack_qos1(c: &mut Criterion) {
    bench(c, "sync receive ack qos1", RequestedQos::AtLeastOnce, true);
}

criterion_group!(benches, qos0, ack_qos1);
criterion_main!(benches);
