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
/// when `name` is no alias or `module`'s crate is still exempt. `module` is the caller's
/// `module_path!()`.
#[must_use]
pub const fn alias_refusal(module: &str, name: &str) -> &'static str {
    let name = unraw(name);
    let aliases = crate::fields::ALIASES;
    let mut index = 0;
    while index < aliases.len() {
        if bytes_equal(aliases[index].name().as_bytes(), name) && !is_pending(module, name) {
            return aliases[index].refusal();
        }
        index += 1;
    }
    ""
}

/// Whether `name` may name a field by its unit: it does not end with one of
/// [`REFUSED_DURATION_SUFFIXES`](crate::fields::REFUSED_DURATION_SUFFIXES), or `module`'s crate is
/// still exempt for it.
#[must_use]
pub const fn duration_unit_is_allowed(module: &str, name: &str) -> bool {
    let name = unraw(name);
    let suffixes = crate::fields::REFUSED_DURATION_SUFFIXES;
    let mut index = 0;
    while index < suffixes.len() {
        if ends_with(name, suffixes[index].as_bytes()) && !is_pending(module, name) {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether `name` may record a `Debug` value (`name = ?value`, `?name`): it is not in
/// [`CLASSIFICATIONS`](crate::fields::CLASSIFICATIONS), or `module`'s crate is still exempt for it.
#[must_use]
pub const fn debug_is_allowed(module: &str, name: &str) -> bool {
    let name = unraw(name);
    !contains(crate::fields::CLASSIFICATIONS, name) || is_pending(module, name)
}

/// Whether `module`'s crate is exempt from the vocabulary checks for `name` (`fields::PENDING`).
const fn is_pending(module: &str, name: &[u8]) -> bool {
    is_listed(crate::fields::PENDING, module, name)
}

/// Whether `(crate of module, name)` is in `list`. The crate is compared exactly, so a crate
/// whose name merely extends a listed one is not exempt.
pub(crate) const fn is_listed(list: &[(&str, &str)], module: &str, name: &[u8]) -> bool {
    let krate = crate_of(module.as_bytes());
    let mut index = 0;
    while index < list.len() {
        let (listed_crate, listed_name) = list[index];
        if bytes_equal(listed_crate.as_bytes(), krate) && bytes_equal(listed_name.as_bytes(), name)
        {
            return true;
        }
        index += 1;
    }
    false
}

/// The crate of a `module_path!()`: everything before the first `::`.
const fn crate_of(module: &[u8]) -> &[u8] {
    let mut index = 0;
    while index + 1 < module.len() {
        if module[index] == b':' && module[index + 1] == b':' {
            let (krate, _) = module.split_at(index);
            return krate;
        }
        index += 1;
    }
    module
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
