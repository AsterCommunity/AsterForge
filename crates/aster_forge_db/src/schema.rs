//! The names of the Forge-owned tables: tables, columns, indexes and constraints.
//!
//! The single source of every schema name Forge uses. The entities and stores of this crate use
//! them; `aster_forge_db_migration` uses them in its migration entries, so a renamed constant
//! fails to compile there instead of drifting. The DDL itself (types, lengths, defaults, index
//! columns) lives only in the migration entries; this module has names, nothing else. Products
//! never use it: they use the stores.

/// `aster_forge_runtime_leases`.
#[cfg(feature = "runtime-lease")]
pub mod runtime_leases {
    /// Runtime lease table name.
    pub const TABLE: &str = "aster_forge_runtime_leases";
    /// Runtime lease identifier column name.
    pub const ID: &str = "lease_id";
    /// Runtime lease owner column name.
    pub const OWNER_ID: &str = "owner_id";
    /// Runtime lease expiry column name.
    pub const EXPIRES_AT: &str = "expires_at";
    /// Runtime lease last-renewed column name.
    pub const LAST_RENEWED_AT: &str = "last_renewed_at";
    /// Runtime lease created-at column name.
    pub const CREATED_AT: &str = "created_at";
    /// Runtime lease updated-at column name.
    pub const UPDATED_AT: &str = "updated_at";
    /// Runtime lease generation (fencing token) column name.
    pub const GENERATION: &str = "generation";
    /// Every column, in table order.
    pub const COLUMNS: &[&str] = &[
        ID,
        OWNER_ID,
        EXPIRES_AT,
        LAST_RENEWED_AT,
        CREATED_AT,
        UPDATED_AT,
        GENERATION,
    ];
}

/// `aster_forge_scheduled_tasks`.
#[cfg(feature = "scheduled-task")]
pub mod scheduled_tasks {
    /// Scheduled task table name.
    pub const TABLE: &str = "aster_forge_scheduled_tasks";
    /// Stable row identifier column.
    pub const ID: &str = "task_id";
    /// Product namespace column.
    pub const NAMESPACE: &str = "namespace";
    /// Product task name column.
    pub const NAME: &str = "task_name";
    /// Operator-facing display name column.
    pub const DISPLAY_NAME: &str = "display_name";
    /// Next due timestamp column.
    pub const NEXT_RUN_AT: &str = "next_run_at";
    /// Current claim owner column.
    pub const CLAIM_OWNER_ID: &str = "claim_owner_id";
    /// Current claim expiry column.
    pub const CLAIM_EXPIRES_AT: &str = "claim_expires_at";
    /// Last claim timestamp column.
    pub const LAST_CLAIMED_AT: &str = "last_claimed_at";
    /// Last completion timestamp column.
    pub const LAST_FINISHED_AT: &str = "last_finished_at";
    /// Row creation timestamp column.
    pub const CREATED_AT: &str = "created_at";
    /// Row update timestamp column.
    pub const UPDATED_AT: &str = "updated_at";
    /// Unique index name for one task per namespace/name pair.
    pub const NAMESPACE_NAME_UNIQUE_INDEX: &str = "idx_aster_forge_scheduled_tasks_namespace_name";
    /// Index name for due-time claim scans.
    pub const NEXT_RUN_INDEX: &str = "idx_aster_forge_scheduled_tasks_next_run";
    /// Every column, in table order.
    pub const COLUMNS: &[&str] = &[
        ID,
        NAMESPACE,
        NAME,
        DISPLAY_NAME,
        NEXT_RUN_AT,
        CLAIM_OWNER_ID,
        CLAIM_EXPIRES_AT,
        LAST_CLAIMED_AT,
        LAST_FINISHED_AT,
        CREATED_AT,
        UPDATED_AT,
    ];
}

/// `aster_forge_mail_outbox`.
#[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
pub mod mail_outbox {
    /// Mail outbox table name.
    pub const TABLE: &str = "aster_forge_mail_outbox";
    /// Stable row id column.
    pub const ID: &str = "id";
    /// Template code column.
    pub const TEMPLATE_CODE: &str = "template_code";
    /// Recipient email address column.
    pub const TO_ADDRESS: &str = "to_address";
    /// Optional recipient display name column.
    pub const TO_NAME: &str = "to_name";
    /// Stored template payload JSON column.
    pub const PAYLOAD_JSON: &str = "payload_json";
    /// Dispatch status column.
    pub const STATUS: &str = "status";
    /// Delivery attempt count column.
    pub const ATTEMPT_COUNT: &str = "attempt_count";
    /// Next delivery attempt timestamp column.
    pub const NEXT_ATTEMPT_AT: &str = "next_attempt_at";
    /// Processing claim timestamp column.
    pub const PROCESSING_STARTED_AT: &str = "processing_started_at";
    /// Sent timestamp column.
    pub const SENT_AT: &str = "sent_at";
    /// Last delivery error column.
    pub const LAST_ERROR: &str = "last_error";
    /// Row creation timestamp column.
    pub const CREATED_AT: &str = "created_at";
    /// Row update timestamp column.
    pub const UPDATED_AT: &str = "updated_at";
    /// Supersede key column: SHA-256 hex of the template code and the normalized recipient, set
    /// for rows enqueued with a superseding policy.
    pub const SUPERSEDE_KEY: &str = "supersede_key";
    /// Correlation id column of the request that enqueued the row.
    pub const CORRELATION_ID: &str = "correlation_id";
    /// Random token written by each claim; outcome transitions match it.
    pub const CLAIM_TOKEN: &str = "claim_token";
    /// Index name for due-row dispatch scans.
    pub const DUE_INDEX: &str = "idx_aster_forge_mail_outbox_due";
    /// Index name for stale-processing recovery scans.
    pub const PROCESSING_INDEX: &str = "idx_aster_forge_mail_outbox_processing";
    /// Index name for sent-row retention scans.
    pub const SENT_AT_INDEX: &str = "idx_aster_forge_mail_outbox_sent_at";
    /// Index name for supersede lookups by key, newest id last.
    pub const SUPERSEDE_INDEX: &str = "idx_aster_forge_mail_outbox_supersede";
    /// Every column, in table order.
    pub const COLUMNS: &[&str] = &[
        ID,
        TEMPLATE_CODE,
        TO_ADDRESS,
        TO_NAME,
        PAYLOAD_JSON,
        STATUS,
        ATTEMPT_COUNT,
        NEXT_ATTEMPT_AT,
        PROCESSING_STARTED_AT,
        SENT_AT,
        LAST_ERROR,
        CREATED_AT,
        UPDATED_AT,
        SUPERSEDE_KEY,
        CORRELATION_ID,
        CLAIM_TOKEN,
    ];
}

/// `aster_forge_audit_logs`.
#[cfg(feature = "audit-log")]
pub mod audit_logs {
    /// Audit log table name.
    pub const TABLE: &str = "aster_forge_audit_logs";
    /// Stable row id column.
    pub const ID: &str = "id";
    /// Actor user id column. System events use `0`.
    pub const USER_ID: &str = "user_id";
    /// Stable action wire value column.
    pub const ACTION: &str = "action";
    /// Target entity type column.
    pub const ENTITY_TYPE: &str = "entity_type";
    /// Optional target entity id column.
    pub const ENTITY_ID: &str = "entity_id";
    /// Optional target entity display name column.
    pub const ENTITY_NAME: &str = "entity_name";
    /// Optional product-owned JSON detail column.
    pub const DETAILS: &str = "details";
    /// Optional client IP column.
    pub const IP_ADDRESS: &str = "ip_address";
    /// Optional user-agent column.
    pub const USER_AGENT: &str = "user_agent";
    /// Row creation timestamp column.
    pub const CREATED_AT: &str = "created_at";
    /// Correlation id column shared by the entries of one event chain.
    pub const CORRELATION_ID: &str = "correlation_id";
    /// Index name for created-at scans.
    pub const CREATED_AT_INDEX: &str = "idx_aster_forge_audit_logs_created_at";
    /// Index name for action filtering.
    pub const ACTION_INDEX: &str = "idx_aster_forge_audit_logs_action";
    /// Index name for user filtering.
    pub const USER_ID_INDEX: &str = "idx_aster_forge_audit_logs_user_id";
    /// Index name for action/time/user activity aggregation.
    pub const ACTION_CREATED_USER_INDEX: &str = "idx_aster_forge_audit_logs_action_created_user";
    /// Index name for cursor scans by created-at/id.
    pub const CREATED_ID_INDEX: &str = "idx_aster_forge_audit_logs_created_id";
    /// Index name for user cursor scans.
    pub const USER_CREATED_ID_INDEX: &str = "idx_aster_forge_audit_logs_user_created_id";
    /// Index name for action cursor scans.
    pub const ACTION_CREATED_ID_INDEX: &str = "idx_aster_forge_audit_logs_action_created_id";
    /// Index name for entity-type cursor scans.
    pub const ENTITY_TYPE_CREATED_ID_INDEX: &str =
        "idx_aster_forge_audit_logs_entity_type_created_id";
    /// Index name for correlation id cursor scans.
    pub const CORRELATION_CREATED_ID_INDEX: &str =
        "idx_aster_forge_audit_logs_correlation_created_id";
    /// Every column, in table order.
    pub const COLUMNS: &[&str] = &[
        ID,
        USER_ID,
        ACTION,
        ENTITY_TYPE,
        ENTITY_ID,
        ENTITY_NAME,
        DETAILS,
        IP_ADDRESS,
        USER_AGENT,
        CREATED_AT,
        CORRELATION_ID,
    ];
}

/// `aster_forge_system_config`.
#[cfg(feature = "system-config")]
pub mod system_config {
    /// Shared system configuration table name.
    pub const TABLE: &str = "aster_forge_system_config";
    /// Stable row id column.
    pub const ID: &str = "id";
    /// Stable configuration key column.
    pub const KEY: &str = "key";
    /// Storage value column.
    pub const VALUE: &str = "value";
    /// Storage value type column.
    pub const VALUE_TYPE: &str = "value_type";
    /// Restart-required marker column.
    pub const REQUIRES_RESTART: &str = "requires_restart";
    /// Sensitive-value marker column.
    pub const IS_SENSITIVE: &str = "is_sensitive";
    /// System/custom source column.
    pub const SOURCE: &str = "source";
    /// Consumer visibility column.
    pub const VISIBILITY: &str = "visibility";
    /// Optional product namespace column.
    pub const NAMESPACE: &str = "namespace";
    /// Product category column.
    pub const CATEGORY: &str = "category";
    /// Product description column.
    pub const DESCRIPTION: &str = "description";
    /// Last update timestamp column.
    pub const UPDATED_AT: &str = "updated_at";
    /// Optional actor user id column.
    pub const UPDATED_BY: &str = "updated_by";
    /// Unique index name for configuration keys.
    pub const KEY_UNIQUE_INDEX: &str = "idx_aster_forge_system_config_key_unique";
    /// Every column, in table order.
    pub const COLUMNS: &[&str] = &[
        ID,
        KEY,
        VALUE,
        VALUE_TYPE,
        REQUIRES_RESTART,
        IS_SENSITIVE,
        SOURCE,
        VISIBILITY,
        NAMESPACE,
        CATEGORY,
        DESCRIPTION,
        UPDATED_AT,
        UPDATED_BY,
    ];
}

/// What part of a Forge-owned table's schema is missing, by name (from this module). A store
/// that checks its schema reports this; the migration entry that would provide it is known only
/// to `aster_forge_db_migration`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SchemaGap {
    /// The table does not exist (on the connection's search path or database).
    Table(&'static str),
    /// The table exists without these columns.
    Columns {
        /// The table.
        table: &'static str,
        /// The missing columns.
        columns: Vec<&'static str>,
    },
}

impl std::fmt::Display for SchemaGap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Table(table) => write!(formatter, "table `{table}`"),
            Self::Columns { table, columns } => {
                write!(formatter, "columns {columns:?} of table `{table}`")
            }
        }
    }
}

/// Checks that `table` exists with every column in `columns`, resolving the table exactly as
/// unqualified SQL does: the connection's `search_path` on `PostgreSQL`, the current database on
/// `MySQL`, the main schema on `SQLite`. One catalog query.
///
/// # Errors
///
/// Returns the catalog query's error.
#[cfg(any(
    feature = "runtime-lease",
    feature = "audit-log",
    feature = "mail-outbox",
    feature = "mail-outbox-native-tls"
))]
pub(crate) async fn missing<C: sea_orm::ConnectionTrait>(
    db: &C,
    table: &'static str,
    columns: &[&'static str],
) -> crate::Result<Option<SchemaGap>> {
    use sea_orm::{DatabaseBackend, Statement};
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT attname::text FROM pg_attribute WHERE attrelid = to_regclass($1::text) \
             AND attnum > 0 AND NOT attisdropped"
        }
        DatabaseBackend::MySql => {
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = ?"
        }
        _ => "SELECT name FROM pragma_table_info(?)",
    };
    if !table_exists(db, backend, table).await? {
        return Ok(Some(SchemaGap::Table(table)));
    }
    let present: Vec<String> = db
        .query_all_raw(Statement::from_sql_and_values(backend, sql, [table.into()]))
        .await
        .map_err(crate::DbError::from)?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect::<Result<_, _>>()
        .map_err(crate::DbError::from)?;
    // PostgreSQL folds only unquoted names; Forge's names are lower case, so they must match
    // exactly there. MySQL and SQLite compare column names case-insensitively.
    let exact = backend == DatabaseBackend::Postgres;
    let missing: Vec<&'static str> = columns
        .iter()
        .copied()
        .filter(|column| {
            !present.iter().any(|name| {
                if exact {
                    name == column
                } else {
                    name.eq_ignore_ascii_case(column)
                }
            })
        })
        .collect();
    Ok((!missing.is_empty()).then_some(SchemaGap::Columns {
        table,
        columns: missing,
    }))
}

/// Whether `table` resolves, independently of its columns (a table can have none).
#[cfg(any(
    feature = "runtime-lease",
    feature = "audit-log",
    feature = "mail-outbox",
    feature = "mail-outbox-native-tls"
))]
async fn table_exists<C: sea_orm::ConnectionTrait>(
    db: &C,
    backend: sea_orm::DatabaseBackend,
    table: &'static str,
) -> crate::Result<bool> {
    use sea_orm::{DatabaseBackend, Statement};
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT CAST(CASE WHEN to_regclass($1::text) IS NULL THEN 0 ELSE 1 END AS BIGINT)"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = ?"
        }
        // Resolved like the unqualified store SQL (`temp`, then `main`, then attached schemas);
        // a table always has a column.
        _ => "SELECT COUNT(*) FROM pragma_table_info(?)",
    };
    let count: i64 = db
        .query_one_raw(Statement::from_sql_and_values(backend, sql, [table.into()]))
        .await
        .map_err(crate::DbError::from)?
        .map(|row| row.try_get_by_index::<i64>(0))
        .transpose()
        .map_err(crate::DbError::from)?
        .unwrap_or(0);
    Ok(count > 0)
}

/// Test support: a table created from its entity, plus the named indexes a test relies on. The
/// real DDL is the migration entry's; a store test only needs a table the entity can use.
#[cfg(all(
    test,
    any(
        feature = "audit-log",
        feature = "mail-outbox",
        feature = "mail-outbox-native-tls",
        feature = "scheduled-task",
        feature = "system-config",
    )
))]
pub(crate) async fn create_test_table<E>(
    db: &sea_orm::DatabaseConnection,
    entity: E,
    indexes: &[(&str, &[&str], bool)],
) where
    E: sea_orm::EntityTrait,
{
    use sea_orm::ConnectionTrait;
    use sea_orm::sea_query::{Alias, Index};
    db.execute(&sea_orm::Schema::new(db.get_database_backend()).create_table_from_entity(entity))
        .await
        .expect("table from the entity");
    for (name, columns, unique) in indexes {
        let mut index = Index::create();
        index.name(*name).table(entity);
        for column in *columns {
            index.col(Alias::new(*column));
        }
        if *unique {
            index.unique();
        }
        db.execute(&index).await.expect("test index");
    }
}

/// Test support: the entity's table and columns are exactly the names of `schema`. `SeaORM` takes
/// the table name as a literal and the column names from the fields, so this closes the gap
/// between the entity and the constants the migrations use.
#[cfg(all(
    test,
    any(
        feature = "audit-log",
        feature = "mail-outbox",
        feature = "mail-outbox-native-tls",
        feature = "runtime-lease",
        feature = "scheduled-task",
        feature = "system-config",
    )
))]
pub(crate) fn assert_entity_names<E>(entity: E, table: &str, columns: &[&str])
where
    E: sea_orm::EntityTrait,
{
    use sea_orm::{IdenStatic, Iterable};
    assert_eq!(entity.table_name(), table, "entity table name");
    let mut from_entity: Vec<&str> = E::Column::iter().map(|column| column.as_str()).collect();
    let mut from_schema = columns.to_vec();
    from_entity.sort_unstable();
    from_schema.sort_unstable();
    assert_eq!(from_entity, from_schema, "entity columns of {table}");
}
