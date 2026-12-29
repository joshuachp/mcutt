//! Logging, if it's enabled, and the [`Debug`](core::fmt::Debug) implementations.

macro_rules! debug {
    ($($arg:tt)*) => {{
        #[cfg(feature = "log")]
        log::debug!($($arg)*);
        // The variables are always used
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)*);
    }};
}

macro_rules! warning {
    ($($arg:tt)*) => {{
        #[cfg(feature = "log")]
        log::warn!($($arg)*);
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)*);
    }};
}

/// Implements [`Debug`](core::fmt::Debug) without the buffers and the socket, that could not implement it.
macro_rules! impl_debug {
    ($([$($generics:tt)*] $name:literal $ty:ty;)*) => {$(
        impl<$($generics)*> core::fmt::Debug for $ty {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.debug_struct($name).finish_non_exhaustive()
            }
        }
    )*};
}

pub(crate) use {debug, impl_debug, warning};
