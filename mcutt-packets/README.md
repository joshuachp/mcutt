# mcutt-packets

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-packets.svg
[crates.io]: https://crates.io/crates/mcutt-packets
[docs.rs]: https://img.shields.io/docsrs/mcutt-packets
[docs]: https://docs.rs/mcutt-packets/latest/mcutt_packets/

Encoding and decoding of the MQTT packets, for the [`mcutt`][mcutt] client library.

It doesn't open any connection, so it can also be used by itself with another transport.

## Features

- Encoding and decoding of all the MQTT packets
- Builders for the packets sent by a client
- `no_std`, without the default `std` feature. The allocator is optional, with the `alloc` feature
- `Format` of [defmt](https://docs.rs/defmt) for the packets, with the `defmt` feature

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
