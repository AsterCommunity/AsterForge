//! The `read_*` helpers: a typed value from a runtime configuration lookup, or the default when
//! the stored value is invalid, logged once per key per load (#294).

use super::{
    parse_bool_like_value, parse_bounded_u8, parse_bounded_u64, parse_finite_f32,
    parse_non_negative_u64, parse_positive_i32, parse_positive_u32, parse_positive_u64,
};
use crate::ConfigValueLookup;

/// Reads a positive `u64` from a runtime configuration lookup.
pub fn read_positive_u64<L>(lookup: &L, key: &str, default: u64) -> u64
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_positive_u64(&raw) {
                value
            } else {
                report_refused(lookup, key, "not_positive_integer", None);
                default
            }
        }
        None => default,
    }
}

/// Reads a positive `u32` from a runtime configuration lookup.
pub fn read_positive_u32<L>(lookup: &L, key: &str, default: u32) -> u32
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_positive_u32(&raw) {
                value
            } else {
                report_refused(lookup, key, "not_positive_integer", None);
                default
            }
        }
        None => default,
    }
}

/// Reads a non-negative `u64` from a runtime configuration lookup.
pub fn read_non_negative_u64<L>(lookup: &L, key: &str, default: u64) -> u64
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_non_negative_u64(&raw) {
                value
            } else {
                report_refused(lookup, key, "not_non_negative_integer", None);
                default
            }
        }
        None => default,
    }
}

/// Reads a `u64` within an inclusive range from a runtime configuration lookup.
pub fn read_bounded_u64<L>(lookup: &L, key: &str, default: u64, min: u64, max: u64) -> u64
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_bounded_u64(&raw, min, max) {
                value
            } else {
                report_refused(lookup, key, "out_of_range", Some((min, max)));
                default
            }
        }
        None => default,
    }
}

/// Reads a bounded `u8` from a runtime configuration lookup.
pub fn read_bounded_u8<L>(lookup: &L, key: &str, default: u8, min: u8, max: u8) -> u8
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_bounded_u8(&raw, min, max) {
                value
            } else {
                report_refused(
                    lookup,
                    key,
                    "out_of_range",
                    Some((u64::from(min), u64::from(max))),
                );
                default
            }
        }
        None => default,
    }
}

/// Reads a positive `i32` from a runtime configuration lookup.
pub fn read_positive_i32<L>(lookup: &L, key: &str, default: i32) -> i32
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_positive_i32(&raw) {
                value
            } else {
                report_refused(lookup, key, "not_positive_integer", None);
                default
            }
        }
        None => default,
    }
}

/// Reads a finite `f32` from a runtime configuration lookup.
pub fn read_finite_f32<L>(lookup: &L, key: &str, default: f32) -> f32
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_finite_f32(&raw) {
                value
            } else {
                report_refused(lookup, key, "not_finite_number", None);
                default
            }
        }
        None => default,
    }
}

/// Reads a bool-like value from a runtime configuration lookup.
pub fn read_bool<L>(lookup: &L, key: &str, default: bool) -> bool
where
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        Some(raw) => {
            if let Some(value) = parse_bool_like_value(&raw) {
                value
            } else {
                report_refused(lookup, key, "not_boolean", None);
                default
            }
        }
        None => default,
    }
}

/// Reads a positive `usize` from a runtime configuration lookup.
pub fn read_positive_usize<L>(lookup: &L, key: &str, default: usize) -> usize
where
    L: ConfigValueLookup + ?Sized,
{
    let default_u64 = u64::try_from(default).unwrap_or(u64::MAX);
    if let Ok(value) = usize::try_from(read_positive_u64(lookup, key, default_u64)) {
        value
    } else {
        report_refused(lookup, key, "exceeds_usize", None);
        default
    }
}

/// A reader refused the stored value of `key` and used its default: WARN at the first refusal of
/// the key since the lookup was loaded, DEBUG at every other read
/// ([`ConfigValueLookup::first_refusal`]). `reason` says which rule the value broke; `bounds`
/// are a range rule's limits. Never the value.
fn report_refused<L>(lookup: &L, key: &str, reason: &'static str, bounds: Option<(u64, u64)>)
where
    L: ConfigValueLookup + ?Sized,
{
    let (min, max) = (bounds.map(|(min, _)| min), bounds.map(|(_, max)| max));
    if lookup.first_refusal(key) {
        aster_forge_logging::warn!(
            key,
            reason,
            min,
            max,
            "invalid runtime config; using default"
        );
    } else {
        aster_forge_logging::debug!(
            key,
            reason,
            min,
            max,
            "invalid runtime config; using default"
        );
    }
}
