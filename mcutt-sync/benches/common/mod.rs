//! Setup shared by the benchmarks.

// Each benchmark uses only some of the helpers
#![allow(dead_code)]

use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::{BrokerUrl, Client, ClientBuilder, MemoryStore, Options, Sender, TlsChosen};

pub const BROKER: &str = "mqtt://127.0.0.1";

/// Sizes of the payloads, they are less than the default limit for a packet.
pub const PAYLOADS: [usize; 3] = [16, 1024, 64 * 1024];

/// Connects to the broker without TLS.
pub fn connect(client_id: &str, options: Options) -> eyre::Result<Client> {
    let builder = Client::builder(client_id)
        .store(MemoryStore::new())
        .without_tls()
        .options(options);

    connect_with(builder, BROKER)
}

/// Connects with a clean session, and without the keep alive.
///
/// Many benchmarks never call `recv`, so the client wouldn't send the PINGREQ while it's idle and the
/// broker would close the connection.
pub fn connect_with(
    builder: ClientBuilder<MemoryStore, TlsChosen>,
    broker: &str,
) -> eyre::Result<Client> {
    let broker: BrokerUrl = broker.parse()?;

    let mut client = builder
        .clean_session()
        .keep_alive(KeepAlive::from(0))
        .build()?;

    client.connect(&broker)?.error_for_code()?;

    Ok(client)
}

/// Closes the connection of a benchmark.
pub fn disconnect<S>(sender: &S)
where
    S: Sender,
{
    sender.disconnect().expect("disconnect");
}
