# mcutt-core

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-core.svg
[crates.io]: https://crates.io/crates/mcutt-core
[docs.rs]: https://img.shields.io/docsrs/mcutt-core
[docs]: https://docs.rs/mcutt-core/latest/mcutt_core/

Generic types and traits shared by the crates of [`mcutt`][mcutt], an MQTT client library.

Most applications should use the [`mcutt`][mcutt] crate instead of this one.

## Features

- Traits to encode and decode the packets, and their errors
- Lock-free circular buffer for the packets to send, that can be used without an allocator
- Traits for the state shared by the halves of a client, and to open the connections
- Slab to store values by index, with the `alloc` feature
- `no_std`, without the default `std` feature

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
