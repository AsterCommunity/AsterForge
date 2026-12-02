//! Database-backed audit log table and base store.
//!
//! Aster products share the same audit log storage shape: an actor id, stable
//! action wire value, target entity metadata, optional detail JSON, request
//! metadata, and creation timestamp. Products still own typed action enums,
//! detail schemas, presentation, retention policy, and authorization. This
//! module keeps the common `SeaORM` entity (`aster_forge_audit_logs`) and the
//! record/list/count/delete helpers in one place; the DDL lives in `aster_forge_db_migration`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aster_forge_utils::correlation::CorrelationId;
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, sea_query::Expr,
};

use crate::schema::audit_logs as names;

const AUDIT_LOG_ACTION_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_TYPE_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_NAME_MAX_BYTES: usize = 255;
const AUDIT_LOG_IP_ADDRESS_MAX_BYTES: usize = 128;
const AUDIT_LOG_USER_AGENT_MAX_BYTES: usize = 512;

/// The `audit_logs` entity. Crate-private: products record and read audit entries through
/// the functions and [`AuditLogDbStore`] in this module, never through rows.
mod entity {
    use sea_orm::entity::prelude::*;

    /// `SeaORM` model for `audit_logs` with product-neutral string action values.
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_audit_logs")]
    pub struct Model {
        /// Stable row id.
        #[sea_orm(primary_key)]
        pub id: i64,
        /// Actor user id. System events use `0`.
        #[sea_orm(default_value = 0)]
        pub user_id: i64,
        /// Stable action wire value.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub action: String,
        /// Target entity type.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub entity_type: String,
        /// Optional target entity id.
        pub entity_id: Option<i64>,
        /// Optional target entity display name.
        #[sea_orm(column_type = "String(StringLen::N(255))")]
        pub entity_name: Option<String>,
        /// Optional product-owned JSON detail payload.
        #[sea_orm(column_type = "Text")]
        pub details: Option<String>,
        /// Optional client IP.
        #[sea_orm(column_type = "String(StringLen::N(128))")]
        pub ip_address: Option<String>,
        /// Optional user-agent.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub user_agent: Option<String>,
        /// Row creation timestamp.
        pub created_at: DateTimeUtc,
        /// Optional correlation id shared with the other entries of the same event chain.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub correlation_id: Option<String>,
    }

    /// Audit log relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
pub(crate) use entity::{ActiveModel, Column, Entity, Model};

/// One stored audit entry, as products read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogEntry {
    /// Stable entry id.
    pub id: i64,
    /// Actor user id. System events use `0`.
    pub user_id: i64,
    /// Stable action wire value.
    pub action: String,
    /// Target entity type.
    pub entity_type: String,
    /// Optional target entity id.
    pub entity_id: Option<i64>,
    /// Optional target entity display name.
    pub entity_name: Option<String>,
    /// Optional product-owned JSON detail payload.
    pub details: Option<String>,
    /// Optional client IP.
    pub ip_address: Option<String>,
    /// Optional user-agent.
    pub user_agent: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Correlation id shared with the other entries of the same event chain. A stored value that
    /// is not a valid id is dropped with a warning.
    pub correlation_id: Option<CorrelationId>,
}

impl From<Model> for AuditLogEntry {
    fn from(row: Model) -> Self {
        let correlation_id = row.correlation_id.as_deref().and_then(|raw| {
            CorrelationId::parse(raw)
                .inspect_err(|error| {
                    tracing::warn!(
                        audit_log_id = row.id,
                        %error,
                        "ignoring a stored audit log correlation id that is not valid"
                    );
                })
                .ok()
        });
        Self {
            id: row.id,
            user_id: row.user_id,
            action: row.action,
            entity_type: row.entity_type,
            entity_id: row.entity_id,
            entity_name: row.entity_name,
            details: row.details,
            ip_address: row.ip_address,
            user_agent: row.user_agent,
            created_at: row.created_at,
            correlation_id,
        }
    }
}

/// Product-neutral request to insert one audit log row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogCreate {
    /// Actor user id. System events use `0`.
    pub user_id: i64,
    /// Stable action wire value.
    pub action: String,
    /// Target entity type.
    pub entity_type: String,
    /// Optional target entity id.
    pub entity_id: Option<i64>,
    /// Optional target entity display name.
    pub entity_name: Option<String>,
    /// Optional product-owned JSON detail payload.
    pub details: Option<String>,
    /// Optional client IP.
    pub ip_address: Option<String>,
    /// Optional user-agent.
    pub user_agent: Option<String>,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Optional correlation id shared with the other entries of the same event chain, for
    /// example a request entry and the mail entries written when its mail is delivered.
    pub correlation_id: Option<CorrelationId>,
}

/// Product-neutral cursor query for audit logs sorted by `(created_at, id)` descending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogQuery<'a> {
    /// Optional actor user id filter.
    pub user_id: Option<i64>,
    /// Optional action wire value filter.
    pub action: Option<&'a str>,
    /// Optional entity type wire value filter.
    pub entity_type: Option<&'a str>,
    /// Optional entity id filter.
    pub entity_id: Option<i64>,
    /// Optional correlation id filter (parsed at the boundary, so a malformed id cannot reach
    /// the query).
    pub correlation_id: Option<&'a CorrelationId>,
    /// Optional inclusive lower created-at bound.
    pub after: Option<DateTime<Utc>>,
    /// Optional inclusive upper created-at bound.
    pub before: Option<DateTime<Utc>>,
    /// Requested page size. Clamped to `1..=200`.
    pub limit: u64,
    /// Cursor from the previous page, encoded as `(created_at, id)`.
    pub cursor: Option<(DateTime<Utc>, i64)>,
}

/// Result of an audit log cursor query.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditLogCursorSlice {
    /// Current page items.
    pub items: Vec<AuditLogEntry>,
    /// Total rows matching the filters before cursor slicing.
    pub total: u64,
    /// Whether another page exists after this slice.
    pub has_more: bool,
}

impl AuditLogCursorSlice {
    fn from_overfetch(rows: Vec<Model>, total: u64, limit: u64) -> crate::Result<Self> {
        let mut items: Vec<AuditLogEntry> = rows.into_iter().map(AuditLogEntry::from).collect();
        let item_count = u64::try_from(items.len()).map_err(|_| {
            crate::DbError::non_retryable("audit log cursor item count is too large")
        })?;
        let has_more = item_count > limit;
        if has_more {
            let target_len = usize::try_from(limit).map_err(|_| {
                crate::DbError::non_retryable("audit log cursor limit is too large")
            })?;
            items.truncate(target_len);
        }
        Ok(Self {
            items,
            total,
            has_more,
        })
    }
}

impl AuditLogCreate {
    /// Validates deterministic field constraints without allocating models or performing I/O.
    ///
    /// # Errors
    /// Returns a non-retryable error when a record violates the shared schema contract.
    pub fn validate(&self) -> crate::Result<()> {
        validate_create(self)
    }

    /// Converts the request into a validated active model.
    pub(crate) fn into_active_model(self) -> crate::Result<ActiveModel> {
        self.validate()?;
        Ok(ActiveModel {
            id: sea_orm::ActiveValue::default(),
            user_id: Set(self.user_id),
            action: Set(self.action),
            entity_type: Set(self.entity_type),
            entity_id: Set(self.entity_id),
            entity_name: Set(self.entity_name),
            details: Set(self.details),
            ip_address: Set(self.ip_address),
            user_agent: Set(self.user_agent),
            created_at: Set(self.created_at),
            correlation_id: Set(self.correlation_id.map(CorrelationId::into_string)),
        })
    }
}

/// SeaORM-backed audit log store.
///
/// [`Self::verify_schema`] checks that `audit_logs` has every Forge column. The store's write and
/// query methods run it once; products that write through the buffered writer or the free
/// functions call it (or [`verify_audit_log_schema`]) at startup to fail fast.
///
/// The store and the free functions are the only way products touch `audit_logs`: they record
/// entries and read [`AuditLogEntry`] values, and never build rows or run SQL on the table.
#[derive(Debug, Clone)]
pub struct AuditLogDbStore {
    db: DatabaseConnection,
    schema_verified: Arc<AtomicBool>,
}

impl AuditLogDbStore {
    /// Creates an audit log store from a `SeaORM` database connection.
    #[must_use]
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            schema_verified: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the underlying database connection.
    #[must_use]
    pub const fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Verifies the `audit_logs` schema. A success is remembered for the store and its clones.
    ///
    /// # Errors
    ///
    /// Returns [`crate::DbError::SchemaOutdated`] with the missing table or columns, or a
    /// database error when the catalog query fails.
    pub async fn verify_schema(&self) -> crate::Result<()> {
        if self.schema_verified.load(Ordering::Acquire) {
            return Ok(());
        }
        verify_audit_log_schema(&self.db).await?;
        self.schema_verified.store(true, Ordering::Release);
        Ok(())
    }

    /// Records one audit entry.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid request or when the database operation fails.
    pub async fn record(&self, request: AuditLogCreate) -> crate::Result<AuditLogEntry> {
        self.verify_schema().await?;
        record_audit_log(&self.db, request).await
    }

    /// Records several audit entries in one statement.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid request or when the database operation fails.
    pub async fn record_many(&self, requests: Vec<AuditLogCreate>) -> crate::Result<()> {
        self.verify_schema().await?;
        record_audit_logs(&self.db, requests).await
    }

    /// Lists one offset page; see [`find_audit_logs_page`].
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_page(
        &self,
        filters: &AuditLogFilters,
        order: AuditLogOrder,
        limit: u64,
        offset: u64,
    ) -> crate::Result<AuditLogPage> {
        self.verify_schema().await?;
        find_audit_logs_page(&self.db, filters, order, limit, offset).await
    }

    /// Counts rows created in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_created_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> crate::Result<u64> {
        count_audit_logs_created_between(&self.db, start, end).await
    }

    /// Counts rows for any of the supplied action wire values in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_created_between_with_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        actions: &[&str],
    ) -> crate::Result<u64> {
        count_audit_logs_created_between_with_actions(&self.db, start, end, actions).await
    }

    /// Deletes rows created before the supplied cutoff.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn delete_before(&self, before: DateTime<Utc>) -> crate::Result<u64> {
        delete_audit_logs_before(&self.db, before).await
    }

    /// Finds audit logs with shared cursor filtering.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_with_filters_cursor(
        &self,
        query: AuditLogQuery<'_>,
    ) -> crate::Result<AuditLogCursorSlice> {
        self.verify_schema().await?;
        find_audit_logs_with_filters_cursor(&self.db, query).await
    }

    /// Counts distinct positive user ids for any supplied action wire value in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_distinct_users_created_between_with_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        actions: &[&str],
    ) -> crate::Result<u64> {
        count_distinct_audit_log_users_created_between_with_actions(&self.db, start, end, actions)
            .await
    }
}

/// Verifies that `audit_logs` has every Forge column, on any connection.
///
/// # Errors
///
/// Returns [`crate::DbError::SchemaOutdated`] with the missing table or columns, or a database
/// error when the catalog query fails.
pub async fn verify_audit_log_schema<C>(db: &C) -> crate::Result<()>
where
    C: ConnectionTrait,
{
    match crate::schema::missing(db, names::TABLE, names::COLUMNS).await? {
        Some(gap) => Err(crate::DbError::SchemaOutdated(gap)),
        None => Ok(()),
    }
}

/// Records one audit entry on its own (autocommit).
///
/// # Errors
///
/// Returns an error for an invalid request or when the database operation fails.
pub async fn record_audit_log(
    db: &DatabaseConnection,
    request: AuditLogCreate,
) -> crate::Result<AuditLogEntry> {
    insert_one(db, request).await
}

/// Records one audit entry inside the caller's transaction, so it commits or rolls back with
/// the product change it describes.
///
/// # Errors
///
/// Returns an error for an invalid request or when the database operation fails.
pub async fn record_audit_log_in(
    txn: &DatabaseTransaction,
    request: AuditLogCreate,
) -> crate::Result<AuditLogEntry> {
    insert_one(txn, request).await
}

/// Records several audit entries in one statement (autocommit). An empty list does nothing.
///
/// # Errors
///
/// Returns an error for an invalid request or when the database operation fails; nothing is
/// written then.
pub async fn record_audit_logs(
    db: &DatabaseConnection,
    requests: Vec<AuditLogCreate>,
) -> crate::Result<()> {
    insert_many(db, requests).await
}

/// Records several audit entries inside the caller's transaction. An empty list does nothing.
///
/// # Errors
///
/// Returns an error for an invalid request or when the database operation fails.
pub async fn record_audit_logs_in(
    txn: &DatabaseTransaction,
    requests: Vec<AuditLogCreate>,
) -> crate::Result<()> {
    insert_many(txn, requests).await
}

async fn insert_one<C>(db: &C, request: AuditLogCreate) -> crate::Result<AuditLogEntry>
where
    C: ConnectionTrait,
{
    request
        .into_active_model()?
        .insert(db)
        .await
        .map(AuditLogEntry::from)
        .map_err(crate::DbError::from)
}

async fn insert_many<C>(db: &C, requests: Vec<AuditLogCreate>) -> crate::Result<()>
where
    C: ConnectionTrait,
{
    if requests.is_empty() {
        return Ok(());
    }
    let models = requests
        .into_iter()
        .map(AuditLogCreate::into_active_model)
        .collect::<crate::Result<Vec<_>>>()?;
    Entity::insert_many(models)
        .exec(db)
        .await
        .map_err(crate::DbError::from)?;
    Ok(())
}

/// Counts audit log rows created in `[start, end)`.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn count_audit_logs_created_between<C>(
    db: &C,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    Entity::find()
        .filter(Column::CreatedAt.gte(start))
        .filter(Column::CreatedAt.lt(end))
        .count(db)
        .await
        .map_err(crate::DbError::from)
}

/// Counts audit log rows for any of the supplied action wire values in `[start, end)`.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn count_audit_logs_created_between_with_actions<C>(
    db: &C,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    actions: &[&str],
) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    if actions.is_empty() {
        return Ok(0);
    }
    Entity::find()
        .filter(Column::CreatedAt.gte(start))
        .filter(Column::CreatedAt.lt(end))
        .filter(Column::Action.is_in(actions.iter().copied()))
        .count(db)
        .await
        .map_err(crate::DbError::from)
}

/// Counts distinct positive user ids for any supplied action wire value in `[start, end)`.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn count_distinct_audit_log_users_created_between_with_actions<C>(
    db: &C,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    actions: &[&str],
) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    if actions.is_empty() {
        return Ok(0);
    }
    let count = Entity::find()
        .select_only()
        .column_as(
            Expr::col(Column::UserId).count_distinct(),
            "distinct_user_count",
        )
        .filter(Column::CreatedAt.gte(start))
        .filter(Column::CreatedAt.lt(end))
        .filter(Column::Action.is_in(actions.iter().copied()))
        .filter(Column::UserId.gt(0))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(crate::DbError::from)?
        .unwrap_or(0);

    u64::try_from(count)
        .map_err(|_| crate::DbError::non_retryable("distinct audit log user count is negative"))
}

/// Finds audit logs with shared cursor filtering.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn find_audit_logs_with_filters_cursor<C>(
    db: &C,
    query: AuditLogQuery<'_>,
) -> crate::Result<AuditLogCursorSlice>
where
    C: ConnectionTrait,
{
    let mut statement = Entity::find();
    let limit = query.limit.clamp(1, 200);

    if let Some(user_id) = query.user_id {
        statement = statement.filter(Column::UserId.eq(user_id));
    }
    if let Some(action) = query.action {
        statement = statement.filter(Column::Action.eq(action));
    }
    if let Some(entity_type) = query.entity_type {
        statement = statement.filter(Column::EntityType.eq(entity_type));
    }
    if let Some(entity_id) = query.entity_id {
        statement = statement.filter(Column::EntityId.eq(entity_id));
    }
    if let Some(correlation_id) = query.correlation_id {
        statement = statement.filter(Column::CorrelationId.eq(correlation_id.as_str()));
    }
    if let Some(after) = query.after {
        statement = statement.filter(Column::CreatedAt.gte(after));
    }
    if let Some(before) = query.before {
        statement = statement.filter(Column::CreatedAt.lte(before));
    }

    let total = statement
        .clone()
        .count(db)
        .await
        .map_err(crate::DbError::from)?;
    if let Some((created_at, id)) = query.cursor {
        statement = statement.filter(
            Condition::any().add(Column::CreatedAt.lt(created_at)).add(
                Condition::all()
                    .add(Column::CreatedAt.eq(created_at))
                    .add(Column::Id.lt(id)),
            ),
        );
    }

    let items = statement
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .limit(limit.saturating_add(1))
        .all(db)
        .await
        .map_err(crate::DbError::from)?;
    AuditLogCursorSlice::from_overfetch(items, total, limit)
}

/// Deletes audit log rows created before the supplied cutoff.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn delete_audit_logs_before<C>(db: &C, before: DateTime<Utc>) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    let result = Entity::delete_many()
        .filter(Column::CreatedAt.lt(before))
        .exec(db)
        .await
        .map_err(crate::DbError::from)?;
    Ok(result.rows_affected)
}

fn validate_create(request: &AuditLogCreate) -> crate::Result<()> {
    if request.user_id < 0 {
        return Err(crate::DbError::non_retryable(
            "audit log user id must be non-negative",
        ));
    }
    validate_non_empty("audit log action", &request.action)?;
    validate_max_len(
        "audit log action",
        &request.action,
        AUDIT_LOG_ACTION_MAX_BYTES,
    )?;
    validate_non_empty("audit log entity type", &request.entity_type)?;
    validate_max_len(
        "audit log entity type",
        &request.entity_type,
        AUDIT_LOG_ENTITY_TYPE_MAX_BYTES,
    )?;
    if let Some(value) = &request.entity_name {
        validate_max_len(
            "audit log entity name",
            value,
            AUDIT_LOG_ENTITY_NAME_MAX_BYTES,
        )?;
    }
    if let Some(value) = &request.ip_address {
        validate_max_len(
            "audit log ip address",
            value,
            AUDIT_LOG_IP_ADDRESS_MAX_BYTES,
        )?;
    }
    if let Some(value) = &request.user_agent {
        validate_max_len(
            "audit log user agent",
            value,
            AUDIT_LOG_USER_AGENT_MAX_BYTES,
        )?;
    }
    Ok(())
}

fn validate_non_empty(name: &str, value: &str) -> crate::Result<()> {
    if value.trim().is_empty() {
        return Err(crate::DbError::non_retryable(format!(
            "{name} cannot be empty"
        )));
    }
    Ok(())
}

fn validate_max_len(name: &str, value: &str, max_len: usize) -> crate::Result<()> {
    if value.len() > max_len {
        return Err(crate::DbError::non_retryable(format!(
            "{name} must be at most {max_len} bytes",
        )));
    }
    Ok(())
}

/// Test support: the entity's create statement, for the schema-equals-entity check in
/// `aster_forge_db_migration`. The entity itself stays crate-private.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[must_use]
pub fn entity_create_statement(
    backend: sea_orm::DatabaseBackend,
) -> sea_orm::sea_query::TableCreateStatement {
    sea_orm::Schema::new(backend).create_table_from_entity(Entity)
}

mod export;
pub use export::{
    AuditLogExportSnapshot, AuditLogFilters, AuditLogOrder, AuditLogPage, AuditLogSort,
    audit_log_export_snapshot, find_audit_log_export_page, find_audit_logs_page,
};

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use sea_orm::{ConnectionTrait, EntityTrait};

    use super::{AuditLogCreate, AuditLogDbStore, AuditLogQuery, Entity, record_audit_logs};
    use crate::DatabaseErrorKind;

    async fn sqlite_store() -> AuditLogDbStore {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("audit log test database should connect");
        crate::schema::create_test_table(&db, Entity, &[]).await;
        AuditLogDbStore::new(db)
    }

    fn create_request(created_at: chrono::DateTime<Utc>, action: &str) -> AuditLogCreate {
        AuditLogCreate {
            user_id: 42,
            action: action.to_string(),
            entity_type: "system".to_string(),
            entity_id: Some(7),
            entity_name: Some("server".to_string()),
            details: Some(r#"{"ok":true}"#.to_string()),
            ip_address: Some("127.0.0.1".to_string()),
            user_agent: Some("test".to_string()),
            created_at,
            correlation_id: None,
        }
    }

    #[tokio::test]
    async fn record_audit_logs_preserves_driver_error_classification() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("audit log test database should connect");
        crate::schema::create_test_table(&db, Entity, &[]).await;

        // A product-side unique index stands in for any constraint the insert can violate.
        db.execute_unprepared(
            "CREATE UNIQUE INDEX audit_logs_unique_action ON aster_forge_audit_logs (action)",
        )
        .await
        .expect("unique index should create");

        record_audit_logs(&db, vec![create_request(Utc::now(), "audit.test")])
            .await
            .expect("first insert should succeed");
        let error = record_audit_logs(&db, vec![create_request(Utc::now(), "audit.test")])
            .await
            .expect_err("re-inserting the same action must violate the unique index");

        // The helper must keep the driver-native classification (unique violation)
        // instead of flattening the error into an unclassified operation failure.
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::UniqueConstraint)
        );
    }

    #[test]
    fn the_entity_uses_the_schema_names() {
        use crate::schema::audit_logs as names;
        crate::schema::assert_entity_names(Entity, names::TABLE, names::COLUMNS);
    }

    #[tokio::test]
    async fn audit_log_store_creates_counts_and_deletes_rows() {
        let store = sqlite_store().await;
        let now = Utc::now();

        let created = store
            .record(create_request(now, "server_shutdown"))
            .await
            .expect("audit log row should insert");
        assert_eq!(created.user_id, 42);
        assert_eq!(created.action, "server_shutdown");

        let count = store
            .count_created_between(now - Duration::seconds(1), now + Duration::seconds(1))
            .await
            .expect("audit log count should succeed");
        assert_eq!(count, 1);

        let action_count = store
            .count_created_between_with_actions(
                now - Duration::seconds(1),
                now + Duration::seconds(1),
                &["server_shutdown"],
            )
            .await
            .expect("audit log action count should succeed");
        assert_eq!(action_count, 1);

        let deleted = store
            .delete_before(now + Duration::seconds(1))
            .await
            .expect("audit log delete should succeed");
        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn audit_log_store_filters_cursor_pages_and_counts_distinct_users() {
        let store = sqlite_store().await;
        let base = Utc::now();

        store
            .record_many(vec![
                AuditLogCreate {
                    user_id: 1,
                    created_at: base - Duration::seconds(3),
                    ..create_request(base - Duration::seconds(3), "user_login")
                },
                AuditLogCreate {
                    user_id: 1,
                    created_at: base - Duration::seconds(2),
                    ..create_request(base - Duration::seconds(2), "user_login")
                },
                AuditLogCreate {
                    user_id: 2,
                    entity_type: "profile".to_string(),
                    created_at: base - Duration::seconds(1),
                    ..create_request(base - Duration::seconds(1), "profile_update")
                },
                AuditLogCreate {
                    user_id: 0,
                    created_at: base,
                    ..create_request(base, "user_login")
                },
            ])
            .await
            .expect("audit query fixtures should insert");

        let first_page = store
            .find_with_filters_cursor(AuditLogQuery {
                user_id: None,
                action: Some("user_login"),
                entity_type: None,
                entity_id: None,
                correlation_id: None,
                after: Some(base - Duration::seconds(10)),
                before: Some(base + Duration::seconds(1)),
                limit: 2,
                cursor: None,
            })
            .await
            .expect("first audit log page should query");
        assert_eq!(first_page.total, 3);
        assert!(first_page.has_more);
        assert_eq!(first_page.items.len(), 2);
        assert_eq!(first_page.items[0].user_id, 0);

        let cursor = first_page
            .items
            .last()
            .map(|item| (item.created_at, item.id))
            .expect("first page should have a cursor item");
        let second_page = store
            .find_with_filters_cursor(AuditLogQuery {
                user_id: None,
                action: Some("user_login"),
                entity_type: None,
                entity_id: None,
                correlation_id: None,
                after: Some(base - Duration::seconds(10)),
                before: Some(base + Duration::seconds(1)),
                limit: 2,
                cursor: Some(cursor),
            })
            .await
            .expect("second audit log page should query");
        assert!(!second_page.has_more);
        assert_eq!(second_page.items.len(), 1);

        let distinct = store
            .count_distinct_users_created_between_with_actions(
                base - Duration::seconds(10),
                base + Duration::seconds(1),
                &["user_login", "profile_update"],
            )
            .await
            .expect("distinct user count should query");
        assert_eq!(distinct, 2);
    }

    #[tokio::test]
    async fn audit_log_store_rejects_invalid_create_values() {
        let store = sqlite_store().await;
        let error = store
            .record(AuditLogCreate {
                action: String::new(),
                ..create_request(Utc::now(), "server_shutdown")
            })
            .await
            .expect_err("empty action should be rejected");
        assert!(error.to_string().contains("audit log action"));
    }

    #[tokio::test]
    async fn audit_log_record_many_accepts_an_empty_batch() {
        let store = sqlite_store().await;
        store
            .record_many(Vec::new())
            .await
            .expect("empty batch should be accepted");
        let rows = Entity::find()
            .all(&store.db)
            .await
            .expect("audit log rows should query");
        assert_eq!(rows, Vec::new());
    }

    #[tokio::test]
    async fn audit_log_create_many_requests_validates_and_inserts_batch() {
        let store = sqlite_store().await;
        let now = Utc::now();

        store
            .record_many(vec![
                create_request(now, "server_start"),
                create_request(now, "server_shutdown"),
            ])
            .await
            .expect("request batch insert should succeed");

        let count = store
            .count_created_between(now - Duration::seconds(1), now + Duration::seconds(1))
            .await
            .expect("audit log count should succeed");
        assert_eq!(count, 2);

        let error = store
            .record_many(vec![AuditLogCreate {
                action: " ".to_string(),
                ..create_request(now, "server_shutdown")
            }])
            .await
            .expect_err("invalid request batch should be rejected");
        assert!(error.to_string().contains("audit log action"));
    }

    #[tokio::test]
    async fn correlation_id_round_trips_and_filters_cursor_queries() {
        let store = sqlite_store().await;
        let now = Utc::now();
        let correlation = aster_forge_utils::correlation::CorrelationId::parse("req-9").unwrap();
        store
            .record_many(vec![
                AuditLogCreate {
                    correlation_id: Some(correlation.clone()),
                    ..create_request(now, "user_request_password_reset")
                },
                AuditLogCreate {
                    user_id: 0,
                    ip_address: None,
                    user_agent: None,
                    correlation_id: Some(correlation.clone()),
                    ..create_request(now + Duration::seconds(5), "mail_send")
                },
                create_request(now, "mail_send"),
            ])
            .await
            .unwrap();
        let linked = store
            .find_with_filters_cursor(AuditLogQuery {
                user_id: None,
                action: None,
                entity_type: None,
                entity_id: None,
                correlation_id: Some(&correlation),
                after: None,
                before: None,
                limit: 10,
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(linked.total, 2);
        let actions: Vec<_> = linked
            .items
            .iter()
            .map(|item| item.action.as_str())
            .collect();
        assert_eq!(actions, ["mail_send", "user_request_password_reset"]);
        assert!(
            linked
                .items
                .iter()
                .all(|item| item.correlation_id.as_ref() == Some(&correlation))
        );
        // The mail entry carries only the link, not the request's client data.
        assert_eq!(linked.items[0].ip_address, None);
    }

    #[tokio::test]
    async fn schema_check_names_the_missing_table_and_columns() {
        use crate::SchemaGap;
        use crate::schema::audit_logs as names;
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let store = AuditLogDbStore::new(db.clone());
        let missing_table = store.verify_schema().await.expect_err("no table");
        assert!(missing_table.is_schema_outdated());
        assert!(matches!(
            missing_table,
            crate::DbError::SchemaOutdated(SchemaGap::Table(names::TABLE))
        ));
        // A table without the correlation column, like one created before it existed.
        db.execute_unprepared(
            "CREATE TABLE aster_forge_audit_logs (id integer PRIMARY KEY, user_id bigint, \
             action varchar(64), entity_type varchar(64), entity_id bigint, \
             entity_name varchar(255), details text, ip_address varchar(128), \
             user_agent varchar(512), created_at timestamp)",
        )
        .await
        .unwrap();
        let error = store
            .record(create_request(Utc::now(), "audit.test"))
            .await
            .expect_err("the table lacks correlation_id");
        let crate::DbError::SchemaOutdated(gap) = &error else {
            panic!("{error}");
        };
        assert_eq!(
            gap,
            &SchemaGap::Columns {
                table: names::TABLE,
                columns: vec![names::CORRELATION_ID],
            }
        );
        assert!(sqlite_store().await.verify_schema().await.is_ok());
    }
}
