//! Logging with the crate chosen by the features.

/// Logs a warning with `tracing`, `log` or none of them.
///
/// The arguments are the fields for `tracing`, the message, and the format of the fields for `log`.
///
/// The `tracing` crate needs an allocator, also without the standard library.
macro_rules! warning {
    ([$($field:tt)*], $msg:literal, $format:literal) => {{
        #[cfg(feature = "tracing")]
        tracing::warn!($($field)* $msg);
        #[cfg(feature = "log")]
        log::warn!("{} {}", $msg, format_args!($format));
        // The variables are always used
        #[cfg(not(any(feature = "tracing", feature = "log")))]
        let _ = format_args!($format);
    }};
}

pub(crate) use warning;
