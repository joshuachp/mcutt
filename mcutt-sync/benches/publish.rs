use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, criterion_group, criterion_main};
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_sync::{BrokerUrl, Client, MemoryStore};

fn connect() -> eyre::Result<Client> {
    let broker: BrokerUrl = "mqtt://127.0.0.1".parse()?;

    let keep_alive = KeepAlive::try_from(Duration::from_secs(30))?;

    let mut client = Client::builder("mcutt-bench")
        .store(MemoryStore::new())
        .without_tls()
        .clean_session()
        .keep_alive(keep_alive)
        .build()?;

    let _connack = client.connect(&broker)?.error_for_code()?;

    Ok(client)
}

pub fn publish(c: &mut Criterion) {
    let client = connect().unwrap();

    let publish = PublishBuilder::new("topic", &[42]);

    c.bench_function("publish packet", |b| {
        b.iter(|| client.publish(black_box(publish)))
    });
}

criterion_group!(benches, publish);
criterion_main!(benches);
