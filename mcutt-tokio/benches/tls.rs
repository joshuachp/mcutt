//! Benchmarks to send packets using TLS, to compare with the `tokio publish payload` ones.
//!
//! They need the broker started by `task bench`, that also creates its certificates. If it's already
//! running use `cargo bench -p mcutt-tokio --features rustls --bench tls`.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use eyre::WrapErr;
use mcutt_test::tls::client_config;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::{Client, MemoryStore, Sender};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use self::common::{PAYLOADS, bench_async, connect_with, disconnect, runtime};

mod common;

/// The certificate is valid only for this name.
const BROKER: &str = "mqtts://localhost";
const AUTHORITY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/broker/certs/ca.crt");

async fn connect() -> eyre::Result<Client> {
    let authority = CertificateDer::from_pem_file(AUTHORITY).wrap_err_with(|| {
        format!("couldn't read the certificate {AUTHORITY}, create it with `task bench`")
    })?;

    let builder = Client::builder("mcutt-tokio-bench-tls")
        .store(MemoryStore::new())
        .tls_config(client_config(Some(authority)));

    connect_with(builder, BROKER).await
}

fn payload(c: &mut Criterion) {
    let rt = runtime();
    let client = rt.block_on(connect()).unwrap();

    let mut group = c.benchmark_group("tokio publish tls");

    for size in PAYLOADS {
        let payload = vec![42; size];
        let publish = PublishBuilder::new("topic", &payload);

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::from_parameter(size), |b| {
            bench_async(b, &rt, async |iters| {
                for _ in 0..iters {
                    client.publish(black_box(publish)).await.unwrap();
                }
            });
        });
    }

    group.finish();
    disconnect(&rt, &client);
}

criterion_group!(benches, payload);
criterion_main!(benches);
