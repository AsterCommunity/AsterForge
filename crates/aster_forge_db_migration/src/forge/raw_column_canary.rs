//! The canary of the Forge-local raw column type entries in `clippy.toml` (#713).
//!
//! Those entries carry `allow-invalid`, so one that stops resolving (a typo, or a sea-query
//! release that moves the method) would be dropped without a word. Each method is called here
//! once, under its own `#[expect]`: an entry that no longer resolves leaves its expectation
//! unfulfilled, and clippy `--all-targets -D warnings` fails.

use sea_orm_migration::prelude::{Alias, ColumnDef};

#[test]
fn every_raw_column_type_is_refused() {
    let mut column = ColumnDef::new(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.text();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.string();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.string_len(1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.char();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.char_len(1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.json();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    column.json_binary();
    // The last call decides the type: what the canary built is a `jsonb` column.
    assert!(matches!(
        column.get_column_type(),
        Some(sea_orm_migration::prelude::ColumnType::JsonBinary)
    ));
}
