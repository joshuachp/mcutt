//! Macros of the crate used to log, it's not part of the public API.
//!
//! The crate is chosen by the features, it's the same for all the crates in a build. If more than one is
//! enabled, the first one below is used.
//!
//! The format string must be supported by all of them. The arguments can't be captured, like in
//! `{error}`, since `defmt` has no named ones.

#[cfg(feature = "defmt")]
pub use defmt;
#[cfg(feature = "log")]
pub use log;
#[cfg(feature = "tracing")]
pub use tracing;

core::cfg_select! {
    feature = "tracing" => {
        pub use tracing::{debug, error, info, trace, warn};
    }
    feature = "log" => {
        pub use log::{debug, error, info, trace, warn};
    }
    feature = "defmt" => {
        pub use defmt::{debug, error, info, trace, warn};
    }
    _ => {
        pub use crate::{
            __noop as debug, __noop as error, __noop as info, __noop as trace, __noop as warn,
        };
    }
}

/// Logs nothing, but the variables are always used.
#[doc(hidden)]
#[macro_export]
macro_rules! __noop {
    ($($arg:tt)+) => {{
        let _ = ::core::format_args!($($arg)+);
    }};
}
