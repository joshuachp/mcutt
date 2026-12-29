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
one that uses [tokio](https://tokio.rs). They share the same API.

## Features

- Sync and tokio clients, that can be split to send and receive from different threads or tasks
- QoS 0, 1 and 2, the application acknowledges the messages after processing them
- Persistent sessions, the messages not acknowledged are sent again after a reconnection
- Pluggable store for the messages not acknowledged, in memory or in an SQLite database
- Keep alive, and detection of dead connections
- Explicit reconnection, with a helper for the backoff
- TLS using [rustls](https://docs.rs/rustls)
- Will message, username and password
- Limits for the messages in flight and for the size of the packets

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
| `no_std` client              | Planned   |

[specification]: https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html

## Documentation

The full documentation is on [docs.rs][docs], with the examples of each client, how to use TLS and the
Cargo features.

There are also complete examples to run, that reconnect when the connection is lost:

- [Sync client](https://github.com/joshuachp/mcutt/tree/main/mcutt-sync/examples)
- [Tokio client](https://github.com/joshuachp/mcutt/tree/main/mcutt-tokio/examples)

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at your
option.

[apache]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-APACHE
[mit]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-MIT
