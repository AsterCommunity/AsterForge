//! The canary of the raw column type entries in `clippy.toml`'s aster-automation managed block
//! (#713, aster-automation v0.1.8): sea-query's `ColumnDef` builders and sea-orm-migration's
//! `schema` shorthands, which call them.
//!
//! An entry that stops resolving (a sea-query or sea-orm-migration release that moves the method)
//! would refuse nothing. Each method is called here once, under its own `#[expect]`: an entry that
//! no longer resolves leaves its expectation unfulfilled, and clippy `--all-targets -D warnings`
//! fails.

use sea_orm_migration::prelude::{Alias, ColumnDef};
use sea_orm_migration::schema;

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
}

#[test]
fn every_short_text_shorthand_is_refused() {
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _char_len = schema::char_len(Alias::new("canary"), 1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _char_len_null = schema::char_len_null(Alias::new("canary"), 1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _char_len_uniq = schema::char_len_uniq(Alias::new("canary"), 1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _char = schema::char(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _char_null = schema::char_null(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _char_uniq = schema::char_uniq(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _string_len = schema::string_len(Alias::new("canary"), 1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _string_len_null = schema::string_len_null(Alias::new("canary"), 1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _string_len_uniq = schema::string_len_uniq(Alias::new("canary"), 1);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _string = schema::string(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _string_null = schema::string_null(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _string_uniq = schema::string_uniq(Alias::new("canary"));
}

#[test]
fn every_large_text_shorthand_is_refused() {
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _text = schema::text(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _text_null = schema::text_null(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _text_uniq = schema::text_uniq(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _json = schema::json(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _json_null = schema::json_null(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _json_uniq = schema::json_uniq(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _json_binary = schema::json_binary(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _json_binary_null = schema::json_binary_null(Alias::new("canary"));
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let _json_binary_uniq = schema::json_binary_uniq(Alias::new("canary"));
}
