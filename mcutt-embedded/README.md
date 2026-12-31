# mcutt-embedded

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-embedded.svg
[crates.io]: https://crates.io/crates/mcutt-embedded
[docs.rs]: https://img.shields.io/docsrs/mcutt-embedded
[docs]: https://docs.rs/mcutt-embedded/latest/mcutt_embedded/

Async MQTT client of the [`mcutt`][mcutt] library for embedded systems, that works without the standard
library and never allocates. It uses the [embassy](https://embassy.dev) timers, and any executor.

## Features

- QoS 0, 1 and 2, the application acknowledges the messages after processing them
- Generic over the network stack, with a trait to open the connections
- TCP using [embassy-net](https://docs.rs/embassy-net), with the `embassy-net` feature. It supports only
  IPv4
- TLS using [embedded-tls](https://docs.rs/embedded-tls), with the `embedded-tls` feature. It supports
  only TLS 1.3, and the application must provide the verifier for the certificates
- Can be split to send and receive at the same time, from the same task or from different ones
- Persistent sessions, the messages not acknowledged are sent again after a reconnection if the broker still
  has the session
- Store on a NOR flash with the `flash` feature, to also keep the messages after a restart. It uses
  the flashes that implement [embedded-storage](https://docs.rs/embedded-storage) or
  [embedded-storage-async](https://docs.rs/embedded-storage-async)
- Fixed size for the buffers and for the store of the messages, chosen by the application
- Keep alive, and detection of dead connections
- Explicit reconnection, with a helper for the backoff
- Will message, username and password
- Cancel safe receive, and no task needed only for the client
- Logs with [log](https://docs.rs/log) or [defmt](https://docs.rs/defmt), with the features with the same
  name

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
