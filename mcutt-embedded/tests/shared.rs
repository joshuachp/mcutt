//! Runs the tests shared by the async clients, see the `async` directory of `mcutt-test`.

mod common;
#[path = "../../mcutt-test/async/mod.rs"]
mod shared;

use mcutt_embedded as client;
