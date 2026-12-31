# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0](https://github.com/joshuachp/mcutt/compare/mcutt-store-v0.3.0...mcutt-store-v0.4.0) - 2026-12-31

### Added

- _(store)_ make the store asynchronous for both tokio and embedded clients
- _(embedded)_ add a store using sequential store

### Changed

- _(session)_ make the session more robust and the rules explicit
- _(buffer)_ [**breaking**] add a different buffer and share more of the code
- _(log)_ [**breaking**] centralize the logs and add defmt support

## [0.3.0](https://github.com/joshuachp/mcutt/compare/mcutt-store-v0.2.0...mcutt-store-v0.3.0) - 2026-12-29

### Added

- _(embedded)_ add an embedded mqtt client
- _(store)_ add support for an sqlite store
