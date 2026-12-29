//! Setup shared by the benchmarks.

// Each benchmark uses only some of the helpers
#![allow(dead_code)]

use std::time::Instant;

use criterion::Bencher;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::{BrokerUrl, Client, ClientBuilder, MemoryStore, Options, Sender, TlsChosen};
use tokio::runtime::Runtime;

pub const BROKER: &str = "mqtt://127.0.0.1";

/// Sizes of the payloads, they are less than the default limit for a packet.
pub const PAYLOADS: [usize; 3] = [16, 1024, 64 * 1024];

/// Creates the runtime used by all the benchmarks of a target.
pub fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Connects to the broker without TLS.
pub async fn connect(client_id: &str, options: Options) -> eyre::Result<Client> {
    let builder = Client::builder(client_id)
        .store(MemoryStore::new())
        .without_tls()
        .options(options);

    connect_with(builder, BROKER).await
}

/// Connects with a clean session, and without the keep alive.
///
/// Many benchmarks never call `recv`, so the client wouldn't send the PINGREQ while it's idle and the
/// broker would close the connection.
pub async fn connect_with(
    builder: ClientBuilder<MemoryStore, TlsChosen>,
    broker: &str,
) -> eyre::Result<Client> {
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

/// Closes the connection of a benchmark.
pub fn disconnect<S>(rt: &Runtime, sender: &S)
where
    S: Sender,
{
    rt.block_on(sender.disconnect()).expect("disconnect");
}
