//! Windows-only CFAPI FFI: the native calls and the callback connection.
//!
//! Every `unsafe` call into CFAPI lives under this module. The portable models it fills
//! (snapshots, requests, sessions) live in [`crate::connection`] and compile on every platform.

pub(crate) mod calls;
pub(crate) mod connection;
