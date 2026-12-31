//! Benchmarks to receive packets.
//!
//! The messages are published by another client of the same type, so the time includes sending them and
//! the broker. It's useful to find regressions, but it's not the time of only `recv`.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group};
use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt::mcutt_tokio::Options;

use crate::common::tokio_client::{self, bench_async, runtime};
use crate::common::{MAX_SEND, PAYLOADS, sync_client};

/// Messages sent before waiting for all of them to be received.
///
/// The broker drops the messages if there are too many in the queue of a client.
const BATCH: u64 = 64;

/// Returns the sizes of the batches to send all the messages.
fn batches(mut left: u64) -> impl Iterator<Item = u64> {
    std::iter::from_fn(move || {
        let count = left.min(BATCH);
        left -= count;

        (count > 0).then_some(count)
    })
}

mod sync_receive {
    //! The messages are sent by another thread, while receiving them.

    use std::hint::black_box;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use mcutt::mcutt_packets::v3::packet::Packet;
    use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
    use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
    use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
    use mcutt::mcutt_sync::{Options, ReaderHalf, Receiver, Sender, WriterHalf};
    use mcutt_test::qos1;

    use super::batches;
    use crate::common::sync_client::{connect, disconnect};

    const TOPIC: &str = "mcutt/bench/sync/receive";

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
    pub fn subscriber(qos: RequestedQos) -> eyre::Result<(ReaderHalf, WriterHalf)> {
        let mut client = connect("mcutt-bench-sync-subscriber", Options::new())?;

        client.subscribe(&[SubscribeFilter { topic: TOPIC, qos }])?;

        while !matches!(client.recv()?, Packet::SubAck(_)) {}

        Ok(client.split())
    }

    /// Connects the client that sends the messages, its acknowledgements are received by another thread.
    pub fn publisher() -> eyre::Result<WriterHalf> {
        let client = connect("mcutt-bench-sync-publisher", super::publisher_options())?;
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
                publish = publish.qos(qos1(pkid));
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

    /// Sends and receives all the messages.
    pub fn run(
        publisher: &WriterHalf,
        (reader, writer): (&mut ReaderHalf, &WriterHalf),
        payload: &[u8],
        acked: bool,
        iters: u64,
    ) -> Duration {
        let _watchdog = watchdog(writer);

        let start = Instant::now();

        // Only one thread for all the batches, to not measure its creation for each one
        std::thread::scope(|s| {
            // The thread exits when the sender is dropped, also if receiving panics
            let (tx, rx) = mpsc::channel();

            s.spawn(move || {
                for count in rx {
                    send(publisher, payload, acked, count);
                }
            });

            for count in batches(iters) {
                tx.send(count).unwrap();
                receive(reader, writer, acked, count);
            }
        });

        start.elapsed()
    }
}

mod tokio_receive {
    //! The messages are sent by the same task, while receiving them.

    use std::hint::black_box;
    use std::time::Duration;

    use mcutt::mcutt_packets::v3::packet::Packet;
    use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
    use mcutt::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
    use mcutt::mcutt_packets::v3::subscribe::topic::RequestedQos;
    use mcutt::mcutt_tokio::{Client, Options, Receiver, Sender, WriterHalf};
    use mcutt_test::qos1;

    use super::batches;
    use crate::common::tokio_client::connect;

    const TOPIC: &str = "mcutt/bench/tokio/receive";

    /// Timeout for a batch, otherwise the benchmark would wait forever for a message that was dropped.
    const TIMEOUT: Duration = Duration::from_secs(10);

    /// Connects the client that receives the messages.
    pub async fn subscriber(qos: RequestedQos) -> eyre::Result<Client> {
        let mut client = connect("mcutt-bench-tokio-subscriber", Options::new()).await?;

        client
            .subscribe(&[SubscribeFilter { topic: TOPIC, qos }])
            .await?;

        while !matches!(client.recv().await?, Packet::SubAck(_)) {}

        Ok(client)
    }

    /// Connects the client that sends the messages, its acknowledgements are received by another task.
    pub async fn publisher() -> eyre::Result<WriterHalf> {
        let client = connect("mcutt-bench-tokio-publisher", super::publisher_options()).await?;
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
                publish = publish.qos(qos1(pkid));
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

    /// Sends and receives all the messages.
    pub async fn run(
        publisher: &WriterHalf,
        subscriber: &mut Client,
        payload: &[u8],
        acked: bool,
        iters: u64,
    ) {
        for count in batches(iters) {
            let batch = async {
                tokio::join!(
                    send(publisher, payload, acked, count),
                    receive(subscriber, acked, count),
                )
            };

            tokio::time::timeout(TIMEOUT, batch)
                .await
                .expect("all the messages should be received, the broker dropped some");
        }
    }
}

/// The biggest payload doesn't fit in the default limit, because of the headers.
fn publisher_options() -> Options {
    Options::new().max_send_size(MAX_SEND)
}

fn bench(c: &mut Criterion, name: &str, requested: RequestedQos) {
    let acked = requested != RequestedQos::AtMostOnce;
    let rt = runtime();

    let (mut sync_reader, sync_writer) = sync_receive::subscriber(requested).unwrap();
    let sync_publisher = sync_receive::publisher().unwrap();
    let mut tokio_subscriber = rt.block_on(tokio_receive::subscriber(requested)).unwrap();
    let tokio_publisher = rt.block_on(tokio_receive::publisher()).unwrap();

    let mut group = c.benchmark_group(name);

    for size in PAYLOADS {
        let payload = vec![42; size];

        group.throughput(Throughput::Bytes(size as u64));

        group.bench_function(BenchmarkId::new("sync", size), |b| {
            b.iter_custom(|iters| {
                let subscriber = (&mut sync_reader, &sync_writer);

                sync_receive::run(&sync_publisher, subscriber, &payload, acked, iters)
            });
        });

        group.bench_function(BenchmarkId::new("tokio", size), |b| {
            bench_async(b, &rt, async |iters| {
                let subscriber = &mut tokio_subscriber;

                tokio_receive::run(&tokio_publisher, subscriber, &payload, acked, iters).await;
            });
        });
    }

    group.finish();
    sync_client::disconnect(&sync_publisher);
    sync_client::disconnect(&sync_writer);
    tokio_client::disconnect(&rt, &tokio_publisher);
    tokio_client::disconnect(&rt, &tokio_subscriber);
}

fn qos0(c: &mut Criterion) {
    bench(c, "receive qos0", RequestedQos::AtMostOnce);
}

fn ack_qos1(c: &mut Criterion) {
    bench(c, "receive ack qos1", RequestedQos::AtLeastOnce);
}

criterion_group! {
    name = benches;
    config = crate::config();
    targets = qos0, ack_qos1
}
