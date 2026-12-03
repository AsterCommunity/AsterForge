//! The legacy `audit_logs` builders are frozen: their SQL on every backend is pinned, byte for
//! byte, to what they produced when products shipped migrations calling them
//! (`tests/fixtures/legacy_audit_logs.sql`, moved unchanged from `aster_forge_db_migration`).
//! Products' shipped migrations keep producing exactly that table.

use aster_forge_audit::legacy;
use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
};

const GOLDEN: &str = include_str!("fixtures/legacy_audit_logs.sql");

const BACKENDS: [(&str, DatabaseBackend); 3] = [
    ("postgres", DatabaseBackend::Postgres),
    ("mysql", DatabaseBackend::MySql),
    ("sqlite", DatabaseBackend::Sqlite),
];

macro_rules! render {
    ($label:expr, $statement:expr) => {
        match $label {
            "postgres" => $statement.to_string(PostgresQueryBuilder),
            "mysql" => $statement.to_string(MysqlQueryBuilder),
            _ => $statement.to_string(SqliteQueryBuilder),
        }
    };
}

/// A builder that takes the backend.
macro_rules! table {
    ($out:ident, $name:literal, $builder:expr) => {
        for (label, backend) in BACKENDS {
            let sql = render!(label, $builder(backend));
            $out.push_str(&format!("-- {} {label}\n{sql}\n", $name));
        }
    };
}

/// A statement rendered for every backend.
macro_rules! statement {
    ($out:ident, $name:literal, $statement:expr) => {
        for (label, _) in BACKENDS {
            let sql = render!(label, $statement);
            $out.push_str(&format!("-- {} {label}\n{sql}\n", $name));
        }
    };
}

fn audit_logs(out: &mut String) {
    table!(
        out,
        "create_audit_logs_table",
        legacy::create_audit_logs_table
    );
    statement!(
        out,
        "drop_audit_logs_table",
        legacy::drop_audit_logs_table()
    );
    statement!(
        out,
        "create_audit_logs_created_at_index",
        legacy::create_audit_logs_created_at_index()
    );
    statement!(
        out,
        "create_audit_logs_action_index",
        legacy::create_audit_logs_action_index()
    );
    statement!(
        out,
        "create_audit_logs_user_id_index",
        legacy::create_audit_logs_user_id_index()
    );
    statement!(
        out,
        "create_audit_logs_action_created_user_index",
        legacy::create_audit_logs_action_created_user_index()
    );
    statement!(
        out,
        "create_audit_logs_created_id_index",
        legacy::create_audit_logs_created_id_index()
    );
    statement!(
        out,
        "create_audit_logs_user_created_id_index",
        legacy::create_audit_logs_user_created_id_index()
    );
    statement!(
        out,
        "create_audit_logs_action_created_id_index",
        legacy::create_audit_logs_action_created_id_index()
    );
    statement!(
        out,
        "create_audit_logs_entity_type_created_id_index",
        legacy::create_audit_logs_entity_type_created_id_index()
    );
}

#[test]
fn legacy_builders_render_exactly_the_shipped_sql() {
    let mut rendered = String::new();
    audit_logs(&mut rendered);
    assert_eq!(rendered, GOLDEN);
}

#[test]
fn grouped_builders_and_names_are_the_shipped_ones() {
    let base: Vec<String> = legacy::create_audit_logs_base_indexes()
        .iter()
        .map(|index| index.to_string(PostgresQueryBuilder))
        .collect();
    assert_eq!(
        base,
        [
            legacy::create_audit_logs_created_at_index(),
            legacy::create_audit_logs_action_index(),
            legacy::create_audit_logs_user_id_index(),
        ]
        .iter()
        .map(|index| index.to_string(PostgresQueryBuilder))
        .collect::<Vec<_>>()
    );
    let query: Vec<String> = legacy::create_audit_logs_query_indexes()
        .iter()
        .map(|index| index.to_string(PostgresQueryBuilder))
        .collect();
    assert_eq!(
        query,
        [
            legacy::create_audit_logs_action_created_user_index(),
            legacy::create_audit_logs_created_id_index(),
            legacy::create_audit_logs_user_created_id_index(),
            legacy::create_audit_logs_action_created_id_index(),
            legacy::create_audit_logs_entity_type_created_id_index(),
        ]
        .iter()
        .map(|index| index.to_string(PostgresQueryBuilder))
        .collect::<Vec<_>>()
    );
    assert_eq!(legacy::AUDIT_LOGS_TABLE, "audit_logs");
    let import = legacy::import();
    assert_eq!(import.source(), "audit_logs");
    assert_eq!(import.target(), "aster_forge_audit_logs");
}
