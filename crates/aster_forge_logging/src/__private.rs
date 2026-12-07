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

/// Runs before every callsite the macros expand to. With test support compiled in, it registers
/// the capture's peer dispatchers before the callsite's first registration (see
/// `test_support::register_peer_dispatchers`); otherwise it is empty.
#[inline]
pub fn prepare_callsite() {
    #[cfg(any(test, feature = "test-support"))]
    crate::test_support::register_peer_dispatchers();
}

/// Whether `name` may name a field: it is not in [`DENIED`](crate::fields::DENIED). `name` is
/// what `stringify!` gives, which keeps a raw identifier's `r#`; `r#token` is the identifier
/// `token`, so the prefix is dropped before comparing.
#[must_use]
pub const fn name_is_allowed(name: &str) -> bool {
    !contains(crate::fields::DENIED, unraw(name))
}

/// The compile error for a field named by an [`ALIASES`](crate::fields::ALIASES) entry, or `""`
/// when `name` is no alias.
#[must_use]
pub const fn alias_refusal(name: &str) -> &'static str {
    let name = unraw(name);
    let aliases = crate::fields::ALIASES;
    let mut index = 0;
    while index < aliases.len() {
        if bytes_equal(aliases[index].name().as_bytes(), name) {
            return aliases[index].refusal();
        }
        index += 1;
    }
    ""
}

/// Whether `name` may name a field by its unit: it does not end with one of
/// [`REFUSED_DURATION_SUFFIXES`](crate::fields::REFUSED_DURATION_SUFFIXES).
#[must_use]
pub const fn duration_unit_is_allowed(name: &str) -> bool {
    let name = unraw(name);
    let suffixes = crate::fields::REFUSED_DURATION_SUFFIXES;
    let mut index = 0;
    while index < suffixes.len() {
        if ends_with(name, suffixes[index].as_bytes()) {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether `name` may record a `Debug` value (`name = ?value`, `?name`): it is not in
/// [`CLASSIFICATIONS`](crate::fields::CLASSIFICATIONS).
#[must_use]
pub const fn debug_is_allowed(name: &str) -> bool {
    !contains(crate::fields::CLASSIFICATIONS, unraw(name))
}

/// The identifier `stringify!` spelled, without a raw identifier's `r#`.
const fn unraw(name: &str) -> &[u8] {
    let ([b'r', b'#', name @ ..] | name) = name.as_bytes();
    name
}

const fn contains(list: &[&str], name: &[u8]) -> bool {
    let mut index = 0;
    while index < list.len() {
        if bytes_equal(list[index].as_bytes(), name) {
            return true;
        }
        index += 1;
    }
    false
}

const fn ends_with(name: &[u8], suffix: &[u8]) -> bool {
    if name.len() < suffix.len() {
        return false;
    }
    let (_, tail) = name.split_at(name.len() - suffix.len());
    bytes_equal(tail, suffix)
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
