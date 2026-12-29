//! Benchmarks to receive packets.
//!
//! They need a broker without TLS on `127.0.0.1`. Use `task bench` to start it and run all the
//! benchmarks, or `cargo bench -p mcutt-tokio --bench receive` if it's already running.
//!
//! The messages are published by another client, so the time includes sending them and the broker.
//! It's useful to find regressions, but it's not the time of only `recv`. The broker of `task bench`
//! also logs every packet, it's faster without the logs.
//!
//! A different broker should have `set_tcp_nodelay true`. It's not the default of `mosquitto`, and
//! without it the answers can wait about 40 ms for a delayed ACK.

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::{Client, Options, Receiver, Sender, WriterHalf};

use self::common::{PAYLOADS, bench_async, connect, disconnect, runtime};

mod common;

const TOPIC: &str = "mcutt/bench/tokio/receive";

/// Messages sent before waiting for all of them to be received.
///
/// The broker drops the messages if there are too many in the queue of a client.
const BATCH: u64 = 64;

/// Timeout for a batch, otherwise the benchmark would wait forever for a message that was dropped.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Connects the client that receives the messages.
async fn subscriber(qos: RequestedQos) -> eyre::Result<Client> {
    let mut client = connect("mcutt-tokio-bench-subscriber", Options::new()).await?;

    client
        .subscribe(&[SubscribeFilter { topic: TOPIC, qos }])
        .await?;

    while !matches!(client.recv().await?, Packet::SubAck(_)) {}

    Ok(client)
}

/// Connects the client that sends the messages, its acknowledgements are received by another task.
async fn publisher() -> eyre::Result<WriterHalf> {
    let client = connect("mcutt-tokio-bench-publisher", Options::new()).await?;
    let (mut reader, writer) = client.split();

    // Until the connection is closed at the end of the benchmark
    tokio::spawn(async move { while reader.recv().await.is_ok() {} });

    Ok(writer)
}

async fn send(writer: &WriterHalf, payload: &[u8], acked: bool, count: u64) {
    for _ in 0..count {
        let mut publish = PublishBuilder::new(TOPIC, payload);

        if acked {
            let pkid = writer.reserve_pkid().unwrap();
            publish = publish.qos(PublishQos::AtLeastOnce { pkid, dup: false });
        }

        writer.publish(publish).await.unwrap();
    }
}

async fn receive(client: &mut Client, acked: bool, count: u64) {
    let mut received = 0;

    while received < count {
        let ack = match client.recv().await.unwrap() {
            Packet::Publish(publish) => {
                black_box(publish.payload());
                received += 1;

                publish.ack()
            }
            _ => continue,
        };

        assert_eq!(ack.is_some(), acked);

        if let Some(ack) = ack {
            client.ack(ack).await.unwrap();
        }
    }
}

fn bench(c: &mut Criterion, name: &str, requested: RequestedQos, acked: bool) {
    let rt = runtime();
    let mut client = rt.block_on(subscriber(requested)).unwrap();
    let writer = rt.block_on(publisher()).unwrap();

    let mut group = c.benchmark_group(name);

    for size in PAYLOADS {
        let payload = vec![42; size];

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::from_parameter(size), |b| {
            bench_async(b, &rt, async |iters| {
                let mut left = iters;

                while left > 0 {
                    let count = left.min(BATCH);
                    left -= count;

                    let batch = async {
                        tokio::join!(
                            send(&writer, &payload, acked, count),
                            receive(&mut client, acked, count),
                        )
                    };

                    tokio::time::timeout(TIMEOUT, batch)
                        .await
                        .expect("all the messages should be received, the broker dropped some");
                }
            });
        });
    }

    group.finish();
    disconnect(&rt, &writer);
    disconnect(&rt, &client);
}

fn qos0(c: &mut Criterion) {
    bench(c, "tokio receive qos0", RequestedQos::AtMostOnce, false);
}

fn ack_qos1(c: &mut Criterion) {
    bench(c, "tokio receive ack qos1", RequestedQos::AtLeastOnce, true);
}

criterion_group!(benches, qos0, ack_qos1);
criterion_main!(benches);
