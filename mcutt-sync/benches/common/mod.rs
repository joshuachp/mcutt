//! Setup shared by the benchmarks.

// Each benchmark uses only some of the helpers
#![allow(dead_code)]

use std::hint::black_box;

use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_store::Store;
use mcutt_sync::{
    BrokerUrl, Client, ClientBuilder, MemoryStore, Options, Receiver, Sender, TlsChosen,
};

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
pub fn connect_with<T>(
    builder: ClientBuilder<T, TlsChosen>,
    broker: &str,
) -> eyre::Result<Client<T>>
where
    T: Store + Send,
{
    let broker: BrokerUrl = broker.parse()?;

    let mut client = builder
        .clean_session()
        .keep_alive(KeepAlive::from(0))
        .build()?;

    client.connect(&broker)?.error_for_code()?;

    Ok(client)
}

/// Publishes a message and waits until it's completely acknowledged.
pub fn publish_acked<T>(client: &mut Client<T>, message: PublishBuilder<'_>, qos: Qos)
where
    T: Store + Send,
{
    let pkid = client.reserve_pkid().unwrap();
    let qos = match qos {
        Qos::AtMostOnce => unreachable!("it's never acknowledged"),
        Qos::AtLeastOnce => PublishQos::AtLeastOnce { pkid, dup: false },
        Qos::ExactlyOnce => PublishQos::ExactlyOnce { pkid, dup: false },
    };

    client.publish(black_box(message).qos(qos)).unwrap();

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

/// Closes the connection of a benchmark.
pub fn disconnect<S>(sender: &S)
where
    S: Sender,
{
    sender.disconnect().expect("disconnect");
}
