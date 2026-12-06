//! What the macros expand to. Not an API: nothing outside this crate names this module, and
//! its contents change without notice.
//!
//! Only the items the expansions name are re-exported; `tracing` itself is not. `tracing`'s own
//! macros refer to their crate through `$crate`, so a crate calling logging's macros needs no
//! `tracing` dependency.

pub use tracing::field::{Empty, debug, display};
pub use tracing::metadata::Kind;
pub use tracing::{Level, enabled, event, span};

pub use crate::span::{tracing_span, wrap_span};

/// Whether `name` may name a field: it is not in [`DENIED`](crate::fields::DENIED). `name` is
/// what `stringify!` gives, which keeps a raw identifier's `r#`; `r#token` is the identifier
/// `token`, so the prefix is dropped before comparing.
#[must_use]
pub const fn name_is_allowed(name: &str) -> bool {
    let ([b'r', b'#', name @ ..] | name) = name.as_bytes();
    let denied = crate::fields::DENIED;
    let mut index = 0;
    while index < denied.len() {
        if bytes_equal(denied[index].as_bytes(), name) {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether `message` is a plain literal: no `{` or `}`, so no placeholder or inline capture.
#[must_use]
pub const fn message_is_plain(message: &str) -> bool {
    let bytes = message.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' || bytes[index] == b'}' {
            return false;
        }
        index += 1;
    }
    true
}

const fn bytes_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}
