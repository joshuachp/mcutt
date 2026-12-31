# mcutt-store

[![Latest Version]][crates.io] [![docs.rs]][docs]

[Latest Version]: https://img.shields.io/crates/v/mcutt-store.svg
[crates.io]: https://crates.io/crates/mcutt-store
[docs.rs]: https://img.shields.io/docsrs/mcutt-store
[docs]: https://docs.rs/mcutt-store/latest/mcutt_store/

Storage of the MQTT packets waiting for an acknowledgement, for the clients of [`mcutt`][mcutt].

Use it to write a custom store. Otherwise, the [`mcutt`][mcutt] crate is enough, it has the features to
enable the stores of this one.

## Features

- `Store` trait, to implement a custom storage for the sync client
- `AsyncStore` and `Records` traits, to implement one for the async clients that never blocks them
- `MemoryStore`, that keeps the packets in memory, with the `alloc` feature
- `SqliteStore`, that keeps the packets in an SQLite database when the application restarts, with the
  `sqlite` feature
- `HeaplessStore`, that has a fixed size and never allocates, with the `heapless` feature
- The store on a NOR flash is in [`mcutt-embedded`](https://docs.rs/mcutt-embedded)
- Logs of the `SqliteStore` with [tracing](https://docs.rs/tracing) or [log](https://docs.rs/log)
- `Format` of [defmt](https://docs.rs/defmt) for the types, with the `defmt` feature
- `no_std` without the `sqlite` feature

The `sqlite` feature links the SQLite of the system, version 3.45.3 or later. Enable `vendored` to
compile it from source, and `bindgen` to generate its bindings while building.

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
