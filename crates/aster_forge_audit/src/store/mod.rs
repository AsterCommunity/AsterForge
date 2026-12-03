//! The `aster_forge_audit_logs` table and its store (feature `store`).
//!
//! Aster products share one audit log shape: an actor id, a stable action wire value, target
//! entity metadata, optional detail JSON, request metadata and a creation timestamp. Products own
//! typed action enums, detail schemas, presentation, retention policy and authorization; this
//! module owns the table and the product-neutral write, count, query and delete operations.
//!
//! [`AuditLogStore`] is a `ForgeStore`: it is built only from a `ForgeReady` whose verified set
//! contains the table (`run_product_migrations` with [`crate::migrations()`] extended, or a
//! `SchemaPreflight` requiring the store). The entity is crate-private: products use the store.

use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, sea_query::Expr,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The audit domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.audit/<entry>`) and [`AuditLogStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");

const AUDIT_LOG_ACTION_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_TYPE_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_NAME_MAX_BYTES: usize = 255;
const AUDIT_LOG_IP_ADDRESS_MAX_BYTES: usize = 128;
const AUDIT_LOG_USER_AGENT_MAX_BYTES: usize = 512;

/// One stored audit log row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditLogEntry {
    /// Stable row id.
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
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl From<Model> for AuditLogEntry {
    fn from(model: Model) -> Self {
        Self {
            id: model.id,
            user_id: model.user_id,
            action: model.action,
            entity_type: model.entity_type,
            entity_id: model.entity_id,
            entity_name: model.entity_name,
            details: model.details,
            ip_address: model.ip_address,
            user_agent: model.user_agent,
            created_at: model.created_at,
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
}

impl AuditLogCreate {
    /// Validates deterministic field constraints without allocating models or performing I/O.
    ///
    /// # Errors
    /// Returns a non-retryable error when a record violates the shared schema contract.
    pub fn validate(&self) -> aster_forge_db::Result<()> {
        validate_create(self)
    }

    /// Converts the request into a validated active model.
    fn into_active_model(self) -> aster_forge_db::Result<ActiveModel> {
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
        })
    }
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogCursorSlice {
    /// Current page items.
    pub items: Vec<AuditLogEntry>,
    /// Total rows matching the filters before cursor slicing.
    pub total: u64,
    /// Whether another page exists after this slice.
    pub has_more: bool,
}

impl AuditLogCursorSlice {
    fn from_overfetch(items: Vec<Model>, total: u64, limit: u64) -> aster_forge_db::Result<Self> {
        let mut items: Vec<AuditLogEntry> = items.into_iter().map(AuditLogEntry::from).collect();
        let item_count = u64::try_from(items.len()).map_err(|_| {
            aster_forge_db::DbError::non_retryable("audit log cursor item count is too large")
        })?;
        let has_more = item_count > limit;
        if has_more {
            let target_len = usize::try_from(limit).map_err(|_| {
                aster_forge_db::DbError::non_retryable("audit log cursor limit is too large")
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

/// The audit log store, over the connection of the `ForgeReady` it was connected from. Build it
/// once at startup with `AuditLogStore::connect(&ready)` and clone it (clones share the pool).
///
/// Writes that must commit atomically with product data use the `_in` variants, which take the
/// product's transaction. Everything else runs on the store's connection.
///
/// The entity and its row types stay inside this crate; products cannot name them:
///
/// ```compile_fail,E0603
/// let _ = aster_forge_audit::store::entity::Entity;
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_audit::Entity;
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_audit::Model) {}
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_audit::ActiveModel) {}
/// ```
///
/// ```compile_fail,E0412
/// fn column(_: aster_forge_audit::Column) {}
/// ```
///
/// Nor can a store be built over an unverified connection:
///
/// ```compile_fail,E0451
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_audit::AuditLogStore {
///     aster_forge_audit::AuditLogStore { db }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AuditLogStore {
    db: DatabaseConnection,
}

impl ForgeStore for AuditLogStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        Self {
            db: proof.into_connection(),
        }
    }
}

impl AuditLogStore {
    /// The verified connection, for the writer's transactions.
    pub(crate) const fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Inserts one audit log row.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the database operation fails.
    pub async fn create(&self, request: AuditLogCreate) -> aster_forge_db::Result<AuditLogEntry> {
        create_row(&self.db, request).await
    }

    /// Inserts one audit log row in the product's transaction, so it commits or rolls back with
    /// the product's own writes.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the database operation fails.
    pub async fn create_in(
        &self,
        txn: &DatabaseTransaction,
        request: AuditLogCreate,
    ) -> aster_forge_db::Result<AuditLogEntry> {
        create_row(txn, request).await
    }

    /// Validates every request, then inserts them in one statement. Nothing is inserted when one
    /// is invalid; an empty batch does nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when a request is invalid or the database operation fails.
    pub async fn create_many(&self, requests: Vec<AuditLogCreate>) -> aster_forge_db::Result<()> {
        create_rows(&self.db, requests).await
    }

    /// [`Self::create_many`] in the product's transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when a request is invalid or the database operation fails.
    pub async fn create_many_in(
        &self,
        txn: &DatabaseTransaction,
        requests: Vec<AuditLogCreate>,
    ) -> aster_forge_db::Result<()> {
        create_rows(txn, requests).await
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
    ) -> aster_forge_db::Result<u64> {
        Entity::find()
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .count(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)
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
    ) -> aster_forge_db::Result<u64> {
        if actions.is_empty() {
            return Ok(0);
        }
        Entity::find()
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .filter(Column::Action.is_in(actions.iter().copied()))
            .count(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)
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
    ) -> aster_forge_db::Result<u64> {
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
            .one(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)?
            .unwrap_or(0);

        u64::try_from(count).map_err(|_| {
            aster_forge_db::DbError::non_retryable("distinct audit log user count is negative")
        })
    }

    /// Deletes rows created before the supplied cutoff and returns how many were deleted.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn delete_before(&self, before: DateTime<Utc>) -> aster_forge_db::Result<u64> {
        let result = Entity::delete_many()
            .filter(Column::CreatedAt.lt(before))
            .exec(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)?;
        Ok(result.rows_affected)
    }

    /// Finds audit logs with shared cursor filtering, newest first.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_with_filters_cursor(
        &self,
        query: AuditLogQuery<'_>,
    ) -> aster_forge_db::Result<AuditLogCursorSlice> {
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
        if let Some(after) = query.after {
            statement = statement.filter(Column::CreatedAt.gte(after));
        }
        if let Some(before) = query.before {
            statement = statement.filter(Column::CreatedAt.lte(before));
        }

        let total = statement
            .clone()
            .count(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)?;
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
            .all(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)?;
        AuditLogCursorSlice::from_overfetch(items, total, limit)
    }
}

async fn create_row<C>(db: &C, request: AuditLogCreate) -> aster_forge_db::Result<AuditLogEntry>
where
    C: ConnectionTrait,
{
    request
        .into_active_model()?
        .insert(db)
        .await
        .map(AuditLogEntry::from)
        .map_err(aster_forge_db::DbError::from)
}

/// Validates and inserts `requests` on `db`; the writer calls it in its own transaction on the
/// store's connection.
pub(crate) async fn create_rows<C>(
    db: &C,
    requests: Vec<AuditLogCreate>,
) -> aster_forge_db::Result<()>
where
    C: ConnectionTrait,
{
    if requests.is_empty() {
        return Ok(());
    }
    let models = requests
        .into_iter()
        .map(AuditLogCreate::into_active_model)
        .collect::<aster_forge_db::Result<Vec<_>>>()?;
    Entity::insert_many(models)
        .exec(db)
        .await
        .map_err(aster_forge_db::DbError::from)?;
    Ok(())
}

fn validate_create(request: &AuditLogCreate) -> aster_forge_db::Result<()> {
    if request.user_id < 0 {
        return Err(aster_forge_db::DbError::non_retryable(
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

fn validate_non_empty(name: &str, value: &str) -> aster_forge_db::Result<()> {
    if value.trim().is_empty() {
        return Err(aster_forge_db::DbError::non_retryable(format!(
            "{name} cannot be empty"
        )));
    }
    Ok(())
}

fn validate_max_len(name: &str, value: &str, max_len: usize) -> aster_forge_db::Result<()> {
    if value.len() > max_len {
        return Err(aster_forge_db::DbError::non_retryable(format!(
            "{name} must be at most {max_len} bytes",
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
