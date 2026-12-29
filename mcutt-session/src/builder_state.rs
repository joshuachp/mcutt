//! States of the client builders, for the choices that must be made before building the client.

/// The store was not chosen yet, a client can't be built without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedsStore;
