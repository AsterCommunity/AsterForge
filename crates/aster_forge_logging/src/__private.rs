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
    !contains(crate::fields::DENIED, unraw(name))
}

/// The compile error for a field named by an [`ALIASES`](crate::fields::ALIASES) entry, or `""`
/// when `name` is no alias.
#[must_use]
pub const fn alias_refusal(name: &str) -> &'static str {
    let name = unraw(name);
    let mut aliases = crate::fields::ALIASES;
    while let [alias, rest @ ..] = aliases {
        if bytes_equal(alias.name().as_bytes(), name) {
            return alias.refusal();
        }
        aliases = rest;
    }
    ""
}

/// Whether `name` may name a field by its unit: it does not end with one of
/// [`REFUSED_DURATION_SUFFIXES`](crate::fields::REFUSED_DURATION_SUFFIXES).
#[must_use]
pub const fn duration_unit_is_allowed(name: &str) -> bool {
    let name = unraw(name);
    let mut suffixes = crate::fields::REFUSED_DURATION_SUFFIXES;
    while let [suffix, rest @ ..] = suffixes {
        if ends_with(name, suffix.as_bytes()) {
            return false;
        }
        suffixes = rest;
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
    let mut list = list;
    while let [entry, rest @ ..] = list {
        if bytes_equal(entry.as_bytes(), name) {
            return true;
        }
        list = rest;
    }
    false
}

const fn ends_with(name: &[u8], suffix: &[u8]) -> bool {
    match name.split_at_checked(name.len().saturating_sub(suffix.len())) {
        Some((_, tail)) => bytes_equal(tail, suffix),
        None => false,
    }
}

/// Whether `message` is a plain literal: no `{` or `}`, so no placeholder or inline capture.
#[must_use]
pub const fn message_is_plain(message: &str) -> bool {
    let mut bytes = message.as_bytes();
    while let [byte, rest @ ..] = bytes {
        if *byte == b'{' || *byte == b'}' {
            return false;
        }
        bytes = rest;
    }
    true
}

const fn bytes_equal(left: &[u8], right: &[u8]) -> bool {
    let (mut left, mut right) = (left, right);
    loop {
        match (left, right) {
            ([], []) => return true,
            ([left_byte, left_rest @ ..], [right_byte, right_rest @ ..]) => {
                if *left_byte != *right_byte {
                    return false;
                }
                (left, right) = (left_rest, right_rest);
            }
            ([], [_, ..]) | ([_, ..], []) => return false,
        }
    }
}
