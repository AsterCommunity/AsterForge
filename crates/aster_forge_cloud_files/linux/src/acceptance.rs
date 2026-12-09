//! Durable acceptance of namespace changes before they are applied.
//!
//! [`namespace`] accepts the mutations of native file creation, and [`remote`] holds the values
//! that accept a durable remote namespace change. The writable overlay that later applies them
//! is [`crate::writeback`], whose own `namespace` and `remote` files do the applying.

pub(crate) mod namespace;
pub(crate) mod remote;
