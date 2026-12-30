//! Benchmarks of the clients, each group has the results of all of them for the same feature.
//!
//! They need the broker started by `task bench`, that also creates its certificates. The arguments are
//! passed to criterion: use `task bench -- publish` to run only a part of them.
//!
//! The broker of `task bench` logs every packet, so the benchmarks that wait for its answers are slower
//! than without the logs.
//!
//! A different broker should have `set_tcp_nodelay true`. It's not the default of `mosquitto`, and
//! without it the answers can wait about 40 ms for a delayed ACK.

use criterion::criterion_main;

mod common;
mod publish;
mod receive;
mod store;

criterion_main!(publish::benches, receive::benches, store::benches);
