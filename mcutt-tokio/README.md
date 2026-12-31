# mcutt-tokio

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-tokio.svg
[crates.io]: https://crates.io/crates/mcutt-tokio
[docs.rs]: https://img.shields.io/docsrs/mcutt-tokio
[docs]: https://docs.rs/mcutt-tokio/latest/mcutt_tokio/

Async MQTT client of the [`mcutt`][mcutt] library, using the [tokio](https://tokio.rs) sockets.

It's also available from the [`mcutt`][mcutt] crate, with the `tokio` feature.

## Features

- QoS 0, 1 and 2, the application acknowledges the messages after processing them
- Can be split to send and receive from different tasks
- Persistent sessions, the messages not acknowledged are sent again after a reconnection if the broker still
  has the session
- Pluggable store for the messages not acknowledged, in memory or in an SQLite database with the
  `sqlite` feature of [mcutt-store](https://docs.rs/mcutt-store). A slow store never blocks the other tasks
- Keep alive, and detection of dead connections
- Explicit reconnection, with a helper for the backoff
- TLS using [rustls](https://docs.rs/rustls), with the `rustls` feature
- Will message, username and password
- Limits for the messages in flight and for the size of the packets
- Buffer for the packets to send, the ones of many tasks are written together
- Cancel safe receive, and no task spawned by the client
- Logs with [tracing](https://docs.rs/tracing) by default, or with [log](https://docs.rs/log)

See the [main README][support] for the supported versions of the protocol.

## Links

- [Documentation of this crate][docs]
- [Examples](https://github.com/joshuachp/mcutt/tree/main/mcutt/examples)
- [Documentation of `mcutt`](https://docs.rs/mcutt/latest/mcutt/)
- [Repository][mcutt]

[mcutt]: https://github.com/joshuachp/mcutt
[support]: https://github.com/joshuachp/mcutt#support

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at your
option.

[apache]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-APACHE
[mit]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-MIT
