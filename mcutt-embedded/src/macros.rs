//! The [`Debug`](core::fmt::Debug) implementations.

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

pub(crate) use impl_debug;
