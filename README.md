# mcutt

[![Build Status]][actions] [![Latest Version]][crates.io] [![docs.rs]][docs]
[![Code coverage]][codecov]

[Build Status]: https://img.shields.io/github/actions/workflow/status/joshuachp/mcutt/ci.yaml?branch=main
[actions]: https://github.com/joshuachp/mcutt/actions/workflows/ci.yaml?query=branch%3Amain
[Latest Version]: https://img.shields.io/crates/v/mcutt.svg
[crates.io]: https://crates.io/crates/mcutt
[docs.rs]: https://img.shields.io/docsrs/mcutt
[docs]: https://docs.rs/mcutt/latest/mcutt/
[Code coverage]: https://codecov.io/gh/joshuachp/mcutt/branch/main/graph/badge.svg
[codecov]: https://codecov.io/gh/joshuachp/mcutt

An MQTT client library for Rust. It has a sync client, that uses [mio](https://docs.rs/mio), and an async
one that uses [tokio](https://tokio.rs). They share the same API. There is also a similar client for
embedded systems, that uses [embassy](https://embassy.dev) and never allocates.

## Features

- Sync and tokio clients, that can be split to send and receive from different threads or tasks
- Client for embedded systems without an allocator, generic over the network stack
- QoS 0, 1 and 2, the application acknowledges the messages after processing them
- Persistent sessions, the messages not acknowledged are sent again after a reconnection if the broker still
  has the session
- Pluggable store for the messages not acknowledged, in memory, in an SQLite database, or on a NOR flash
  for the embedded client
- Keep alive, and detection of dead connections
- Explicit reconnection, with a helper for the backoff
- TLS using [rustls](https://docs.rs/rustls), or [embedded-tls](https://docs.rs/embedded-tls) for the
  embedded client
- Will message, username and password
- Limits for the messages in flight and for the size of the packets
- Buffer for the packets to send, the ones of many threads or tasks are written together
- Logs with [tracing](https://docs.rs/tracing) or [log](https://docs.rs/log), and
  [defmt](https://docs.rs/defmt) for the embedded client

## Usage

Each client has its own crate. The sync and tokio ones are also in the `mcutt` crate, enabled by a feature:

| Client   | Feature            | Crate                                            |
| -------- | ------------------ | ------------------------------------------------ |
| Sync     | `sync` _(default)_ | [mcutt-sync](https://docs.rs/mcutt-sync)         |
| Tokio    | `tokio`            | [mcutt-tokio](https://docs.rs/mcutt-tokio)       |
| Embedded | -                  | [mcutt-embedded](https://docs.rs/mcutt-embedded) |

```sh
# Sync client
cargo add mcutt
# Tokio client
cargo add mcutt --no-default-features --features tokio,tracing
# Embedded client, with the TCP sockets of embassy-net
cargo add mcutt-embedded --features embassy-net
```

Add the `rustls` feature to use TLS with the sync and tokio clients, or the `embedded-tls` one of
`mcutt-embedded`. The `sqlite` feature enables the store in an SQLite database.

The sync and tokio clients use `tracing` for the logs by default. Without the default features there are
none, unless `tracing` or `log` is enabled. See the documentation for all the
[feature flags](https://docs.rs/mcutt/latest/mcutt/#feature-flags). The embedded client has the `log` and
`defmt` features.

The minimum supported Rust version is 1.95.

## Support

| Support                      | Status    |
| ---------------------------- | --------- |
| [MQTT v3.1.1][specification] | Supported |
| MQTT v5                      | Planned   |
| TCP                          | Supported |
| TLS                          | Supported |
| WebSocket                    | Planned   |
| Proxy                        | Planned   |
| `no_std` packets             | Supported |
| `no_std` client              | Supported |

[specification]: https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html

## Documentation

The full documentation is on [docs.rs][docs], with the examples of each client, how to use TLS and the
Cargo features.

There are also complete examples for each client, that show how to reconnect when the connection is lost:

- [Sync and tokio clients](https://github.com/joshuachp/mcutt/tree/main/mcutt/examples), to run with a broker
- [Embedded client](https://docs.rs/mcutt-embedded), in the documentation of its crate

The `sync-full` and `tokio-full` examples send and receive at the same time, using all the QoS, a will and
the authentication. Run more than one, also of different clients, to exchange messages between them.

The `sync-mtls` and `tokio-mtls` examples use mutual TLS, to authenticate the client with a certificate.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at your
option.

[apache]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-APACHE
[mit]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-MIT
