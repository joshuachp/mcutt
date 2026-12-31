# mcutt-session

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-session.svg
[crates.io]: https://crates.io/crates/mcutt-session
[docs.rs]: https://img.shields.io/docsrs/mcutt-session
[docs]: https://docs.rs/mcutt-session/latest/mcutt_session/

State of an MQTT connection, shared by the clients of [`mcutt`][mcutt].

Most applications should use the [`mcutt`][mcutt] crate instead of this one.

## Features

- No I/O, the clients read and write the socket
- State of the session, the send buffer, and the responses to the broker
- Traits to send and receive, implemented by the clients
- Parsing of the `mqtt://` and `mqtts://` URLs
- Limits, detection of dead connections and backoff
- State of the TLS sessions, with the `rustls` feature
- `no_std` without the `rustls` feature, the allocator is optional
- Logs with [tracing](https://docs.rs/tracing), [log](https://docs.rs/log) or
  [defmt](https://docs.rs/defmt), with the features with the same name

See the [main README][support] for the supported versions of the protocol.

## Links

- [Documentation of this crate][docs]
- [Documentation of `mcutt`](https://docs.rs/mcutt/latest/mcutt/)
- [Repository][mcutt]

[mcutt]: https://github.com/joshuachp/mcutt
[support]: https://github.com/joshuachp/mcutt#support

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at your
option.

[apache]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-APACHE
[mit]: https://github.com/joshuachp/mcutt/blob/main/LICENSE-MIT
