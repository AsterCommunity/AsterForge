//! The legacy builders are frozen: their SQL on every backend is pinned, byte for byte, to what
//! they produced when products shipped migrations calling them (`tests/fixtures/legacy_schema.sql`).
//! Products' shipped migrations keep producing exactly those tables.

use aster_forge_db_migration::legacy;
use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
};

const GOLDEN: &str = include_str!("fixtures/legacy_schema.sql");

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

fn runtime_leases_and_scheduled_tasks(out: &mut String) {
    table!(
        out,
        "create_runtime_leases_table",
        legacy::create_runtime_leases_table
    );
    statement!(
        out,
        "drop_runtime_leases_table",
        legacy::drop_runtime_leases_table()
    );
    table!(
        out,
        "create_scheduled_tasks_table",
        legacy::create_scheduled_tasks_table
    );
    statement!(
        out,
        "drop_scheduled_tasks_table",
        legacy::drop_scheduled_tasks_table()
    );
    statement!(
        out,
        "create_scheduled_tasks_namespace_name_unique_index",
        legacy::create_scheduled_tasks_namespace_name_unique_index()
    );
    statement!(
        out,
        "create_scheduled_tasks_next_run_index",
        legacy::create_scheduled_tasks_next_run_index()
    );
}

fn mail_outbox(out: &mut String) {
    table!(
        out,
        "create_mail_outbox_table",
        legacy::create_mail_outbox_table
    );
    statement!(
        out,
        "drop_mail_outbox_table",
        legacy::drop_mail_outbox_table()
    );
    statement!(
        out,
        "create_mail_outbox_due_index",
        legacy::create_mail_outbox_due_index()
    );
    statement!(
        out,
        "create_mail_outbox_processing_index",
        legacy::create_mail_outbox_processing_index()
    );
    statement!(
        out,
        "create_mail_outbox_sent_at_index",
        legacy::create_mail_outbox_sent_at_index()
    );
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

fn system_config(out: &mut String) {
    table!(
        out,
        "create_system_config_table",
        legacy::create_system_config_table
    );
    statement!(
        out,
        "drop_system_config_table",
        legacy::drop_system_config_table()
    );
    statement!(
        out,
        "create_system_config_key_unique_index",
        legacy::create_system_config_key_unique_index()
    );
}

#[test]
fn legacy_builders_render_exactly_the_shipped_sql() {
    let mut rendered = String::new();
    runtime_leases_and_scheduled_tasks(&mut rendered);
    mail_outbox(&mut rendered);
    audit_logs(&mut rendered);
    system_config(&mut rendered);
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
    assert_eq!(legacy::create_audit_logs_query_indexes().len(), 5);
    for (constant, expected) in [
        (legacy::RUNTIME_LEASES_TABLE, "runtime_leases"),
        (legacy::SCHEDULED_TASKS_TABLE, "scheduled_tasks"),
        (legacy::MAIL_OUTBOX_TABLE, "mail_outbox"),
        (legacy::AUDIT_LOGS_TABLE, "audit_logs"),
        (legacy::SYSTEM_CONFIG_TABLE, "system_config"),
        (
            legacy::SCHEDULED_TASK_NEXT_RUN_INDEX,
            "idx_scheduled_tasks_next_run",
        ),
        (
            legacy::SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
            "idx_scheduled_tasks_namespace_name_unique",
        ),
        (
            legacy::SYSTEM_CONFIG_KEY_UNIQUE_INDEX,
            "idx_system_config_key_unique",
        ),
    ] {
        assert_eq!(constant, expected);
    }
}
