# mcutt-store

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-store.svg
[crates.io]: https://crates.io/crates/mcutt-store
[docs.rs]: https://img.shields.io/docsrs/mcutt-store
[docs]: https://docs.rs/mcutt-store/latest/mcutt_store/

Storage of the MQTT packets waiting for an acknowledgement, for the clients of [`mcutt`][mcutt].

Use it to write a store that keeps the packets when the application restarts. Otherwise, the
[`mcutt`][mcutt] crate is enough.

## Features

- `Store` trait, to implement a custom storage
- `MemoryStore`, that keeps the packets in memory
- `no_std` with an allocator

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
