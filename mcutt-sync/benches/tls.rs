//! Benchmarks to send packets using TLS, to compare with the `sync publish payload` ones.
//!
//! They need the broker started by `task bench`, that also creates its certificates. If it's already
//! running use `cargo bench -p mcutt-sync --features rustls --bench tls`.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use eyre::WrapErr;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_sync::{Client, MemoryStore};
use mcutt_test::tls::client_config;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use self::common::{PAYLOADS, connect_with, disconnect};

mod common;

/// The certificate is valid only for this name.
const BROKER: &str = "mqtts://localhost";
const AUTHORITY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/broker/certs/ca.crt");

fn connect() -> eyre::Result<Client> {
    let authority = CertificateDer::from_pem_file(AUTHORITY).wrap_err_with(|| {
        format!("couldn't read the certificate {AUTHORITY}, create it with `task bench`")
    })?;

    let builder = Client::builder("mcutt-sync-bench-tls")
        .store(MemoryStore::new())
        .tls_config(client_config(Some(authority)));

    connect_with(builder, BROKER)
}

fn payload(c: &mut Criterion) {
    let client = connect().unwrap();

    let mut group = c.benchmark_group("sync publish tls");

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

criterion_group!(benches, payload);
criterion_main!(benches);
