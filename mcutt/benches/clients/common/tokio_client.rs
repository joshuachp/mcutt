//! Helpers for the tokio client.

use std::hint::black_box;
use std::time::Instant;

use criterion::Bencher;
use mcutt::mcutt_packets::v3::Qos;
use mcutt::mcutt_packets::v3::connect::KeepAlive;
use mcutt::mcutt_packets::v3::packet::Packet;
use mcutt::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt::mcutt_store::asynchronous::send::AsyncStore;
use mcutt::mcutt_tokio::{
    BrokerUrl, Client, ClientBuilder, MemoryStore, Options, ReaderHalf, Receiver, Sender,
    TlsChosen, WriterHalf,
};
use mcutt_test::qos1;
use tokio::runtime::Runtime;

use super::{BROKER, MAX_SEND, message, publish_qos};

/// Creates the runtime used by a benchmark.
pub fn runtime() -> Runtime {
    Runtime::new().expect("tokio runtime")
}

/// Connects to the broker without TLS.
pub async fn connect(client_id: &str, options: Options) -> eyre::Result<Client> {
    let builder = Client::builder(client_id)
        .store(MemoryStore::new())
        .without_tls()
        .options(options);

    connect_with(builder, BROKER).await
}

/// Connects to the broker with TLS.
pub async fn connect_tls(client_id: &str, options: Options) -> eyre::Result<Client> {
    let builder = Client::builder(client_id)
        .store(MemoryStore::new())
        .tls_config(super::tls::config()?)
        .options(options);

    connect_with(builder, super::tls::BROKER).await
}

/// Connects to the broker without TLS, using a store.
pub async fn connect_store<T>(client_id: &str, store: T) -> eyre::Result<Client<T>>
where
    T: AsyncStore,
{
    let builder = Client::builder(client_id)
        .store(store)
        .without_tls()
        .options(Options::new().max_send_size(MAX_SEND));

    connect_with(builder, BROKER).await
}

/// Connects with a clean session, and without the keep alive.
///
/// Many benchmarks never call `recv`, so the client wouldn't send the PINGREQ while it's idle and the
/// broker would close the connection.
async fn connect_with<T>(
    builder: ClientBuilder<T, TlsChosen>,
    broker: &str,
) -> eyre::Result<Client<T>>
where
    T: AsyncStore,
{
    let broker: BrokerUrl = broker.parse()?;

    let mut client = builder
        .clean_session()
        .keep_alive(KeepAlive::from(0))
        .build()?;

    client.connect(&broker).await?.error_for_code()?;

    Ok(client)
}

/// Measures a function that runs the number of iterations it's called with.
///
/// The runtime is entered once for each sample, so it's not part of the time of each iteration.
pub fn bench_async<F>(b: &mut Bencher<'_>, rt: &Runtime, mut f: F)
where
    F: AsyncFnMut(u64),
{
    b.iter_custom(|iters| {
        rt.block_on(async {
            let start = Instant::now();

            f(iters).await;

            start.elapsed()
        })
    });
}

/// Publishes a message and waits until it's completely acknowledged.
pub async fn publish_acked<T>(client: &mut Client<T>, message: PublishBuilder<'_>, qos: Qos)
where
    T: AsyncStore,
{
    let pkid = client.reserve_pkid().unwrap();
    let qos = publish_qos(qos, pkid);

    client.publish(black_box(message).qos(qos)).await.unwrap();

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

/// Publishes messages with QoS 1 from another task, while receiving their acknowledgements.
pub async fn publish_inflight<T>(reader: &mut ReaderHalf<T>, writer: &WriterHalf<T>, count: u64)
where
    T: AsyncStore,
{
    let writer = writer.clone();
    let send = tokio::spawn(async move {
        for _ in 0..count {
            let pkid = writer.reserve_pkid().unwrap();

            writer
                .publish(black_box(message()).qos(qos1(pkid)))
                .await
                .unwrap();
        }
    });

    let mut acked = 0;
    while acked < count {
        if let Packet::PubAck(_) = reader.recv().await.unwrap() {
            acked += 1;
        }
    }

    send.await.unwrap();
}

/// Closes the connection of a benchmark.
pub fn disconnect<S>(rt: &Runtime, sender: &S)
where
    S: Sender,
{
    rt.block_on(sender.disconnect()).expect("disconnect");
}
