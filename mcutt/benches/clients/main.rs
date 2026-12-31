//! Benchmarks of the clients, each group has the results of all of them for the same feature.
//!
//! They need the broker started by `task bench`, that also creates its certificates. The arguments are
//! passed to criterion: use `task bench -- publish` to run only a part of them.
//!
//! The broker of `task bench` logs every packet, so the benchmarks that wait for its answers are slower
//! than without the logs.
//!
//! For a more precise comparison, use a longer time: `task bench -- --measurement-time 5`.
//!
//! A different broker should have `set_tcp_nodelay true`. It's not the default of `mosquitto`, and
//! without it the answers can wait about 40 ms for a delayed ACK.

use std::time::Duration;

use criterion::{Criterion, criterion_main};

/// Time for each benchmark, there are too many of them for the defaults of criterion.
///
/// They can still be changed with the arguments, for a more precise comparison.
fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
}

mod common;
mod publish;
mod receive;
mod store;

criterion_main!(publish::benches, receive::benches, store::benches);
