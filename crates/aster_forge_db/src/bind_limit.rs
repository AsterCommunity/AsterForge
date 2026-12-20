//! The bind-parameter limit of one statement on each backend, and how many items of a given width
//! fit under it.
//!
//! A statement that binds more values than its backend accepts fails as a whole, before it does
//! anything: a multi-row `INSERT` or an `IN (..)` list built from an unbounded batch must be split
//! into statements of at most [`items_per_statement`] items. Forge's batching stores use this one
//! helper; don't hard-code a limit elsewhere — a backend-limit literal outside this file fails
//! `scripts/ci/check-bind-limits.py` (#902), whose `EXEMPT` table signs the value-size caps and
//! port ranges that legitimately use the same numbers.

use std::num::NonZeroUsize;

use sea_orm::DatabaseBackend;

/// The most values one statement may bind on `backend`:
///
/// - `SQLite`: 32,766, the default `SQLITE_MAX_VARIABLE_NUMBER` since `SQLite` 3.32.0. A build may
///   raise it; Forge never relies on that.
/// - `PostgreSQL`: 65,535, the 16-bit parameter count of the extended query protocol.
/// - `MySQL`: 65,535, the most placeholders a prepared statement takes.
///
/// A backend sea-orm adds later gets `SQLite`'s limit, the smallest known one.
#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
pub const fn max_bind_parameters(backend: DatabaseBackend) -> usize {
    match backend {
        DatabaseBackend::Postgres | DatabaseBackend::MySql => 65_535,
        _ => 32_766,
    }
}

/// How many items binding `parameters_per_item` values each fit in one statement on `backend`
/// (one row of a multi-row `INSERT` binds one value per column it sets; one `IN (..)` element
/// binds one value).
///
/// At least one: an item cannot be split, so an item wider than the whole limit gets a statement
/// of its own, which the backend then refuses.
#[must_use]
pub const fn items_per_statement(
    backend: DatabaseBackend,
    parameters_per_item: NonZeroUsize,
) -> NonZeroUsize {
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "the divisor is a NonZeroUsize, and the `Div<NonZeroUsize>` impl is not const"
    )]
    let items = max_bind_parameters(backend) / parameters_per_item.get();
    match NonZeroUsize::new(items) {
        Some(items) => items,
        None => NonZeroUsize::MIN,
    }
}

#[cfg(test)]
mod tests;
