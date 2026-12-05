//! The arithmetic at its boundaries; `tests/bind_limit.rs` proves the limits against real
//! backends.

use std::num::NonZeroUsize;

use sea_orm::DatabaseBackend;

use super::{items_per_statement, max_bind_parameters};

fn width(parameters: usize) -> NonZeroUsize {
    NonZeroUsize::new(parameters).expect("non-zero")
}

#[test]
fn each_backend_has_its_documented_limit() {
    assert_eq!(max_bind_parameters(DatabaseBackend::Sqlite), 32_766);
    assert_eq!(max_bind_parameters(DatabaseBackend::Postgres), 65_535);
    assert_eq!(max_bind_parameters(DatabaseBackend::MySql), 65_535);
}

/// Items fill the limit without passing it: one-value items take the whole limit, wider items
/// round down, and an item at, or one past, the limit gets a statement of its own.
#[test]
fn items_never_exceed_the_limit_and_are_at_least_one() {
    for backend in [
        DatabaseBackend::Sqlite,
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
    ] {
        let limit = max_bind_parameters(backend);
        for parameters in [1, 2, 11, 12, 13, limit - 1, limit, limit + 1, usize::MAX] {
            let items = items_per_statement(backend, width(parameters)).get();
            if parameters <= limit {
                assert!(items * parameters <= limit, "{backend:?} {parameters}");
                assert!(
                    (items + 1) * parameters > limit,
                    "{backend:?} {parameters}: one more item would still fit"
                );
            } else {
                assert_eq!(items, 1, "{backend:?} {parameters}");
            }
        }
        assert_eq!(items_per_statement(backend, width(1)).get(), limit);
        assert_eq!(items_per_statement(backend, width(limit)).get(), 1);
    }
    assert_eq!(
        items_per_statement(DatabaseBackend::Sqlite, width(12)).get(),
        2_730
    );
    assert_eq!(
        items_per_statement(DatabaseBackend::Postgres, width(12)).get(),
        5_461
    );
}
