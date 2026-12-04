//! The `aster_forge_audit_logs` table and its store (feature `store`).
//!
//! Aster products share one audit log shape: an actor id, a stable action wire value, target
//! entity metadata, optional detail JSON, request metadata and a creation timestamp. Products own
//! typed action enums, detail schemas, presentation, retention policy and authorization; this
//! module owns the table and the product-neutral write, count, query and delete operations.
//!
//! [`AuditLogStore`] is a `ForgeStore`: it is built only from a `ForgeReady` whose verified set
//! contains the table (`run_product_migrations` with `aster_forge_audit::migrations()` extended, or a
//! `SchemaPreflight` requiring the store). The entity is crate-private: products use the store.

use aster_forge_db::DbError;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, SubsecRound, Utc};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, sea_query::Expr,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The audit domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.audit/<entry>`) and [`AuditLogStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");

const AUDIT_LOG_ACTION_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_TYPE_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_NAME_MAX_BYTES: usize = 255;
/// `MySQL`'s `TEXT` holds 65,535 bytes. The limit applies on every backend, so all three accept
/// the same records and `MySQL` never truncates one.
const AUDIT_LOG_DETAILS_MAX_BYTES: usize = 65_535;
/// The earliest `created_at` every backend stores, in microseconds since the epoch:
/// 1000-01-01T00:00:00Z, where `MySQL`'s `datetime(6)` starts.
const AUDIT_LOG_CREATED_AT_MIN_MICROS: i64 = -30_610_224_000_000_000;
/// The latest `created_at` every backend stores, in microseconds since the epoch:
/// 9999-12-31T23:59:59.999999Z, where `MySQL`'s `datetime(6)` ends.
const AUDIT_LOG_CREATED_AT_MAX_MICROS: i64 = 253_402_300_799_999_999;
/// The finest `created_at` precision every backend stores: microseconds (`MySQL`'s
/// `datetime(6)`, `PostgreSQL`'s `timestamptz`). `SQLite` would keep nanoseconds, so the store
/// truncates to this on every backend and all three hold, and return, the same value.
const AUDIT_LOG_CREATED_AT_SUBSEC_DIGITS: u16 = 6;
const AUDIT_LOG_IP_ADDRESS_MAX_BYTES: usize = 128;
const AUDIT_LOG_USER_AGENT_MAX_BYTES: usize = 512;

/// The value of an [`AuditLogCreate`] that [`AuditLogStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AuditLogField {
    /// The actor user id.
    UserId,
    /// The action wire value.
    Action,
    /// The target entity type.
    EntityType,
    /// The target entity display name.
    EntityName,
    /// The product-owned JSON detail payload.
    Details,
    /// The client IP.
    IpAddress,
    /// The user-agent.
    UserAgent,
    /// The creation timestamp.
    CreatedAt,
}

impl std::fmt::Display for AuditLogField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UserId => "audit log user id",
            Self::Action => "audit log action",
            Self::EntityType => "audit log entity type",
            Self::EntityName => "audit log entity name",
            Self::Details => "audit log details",
            Self::IpAddress => "audit log ip address",
            Self::UserAgent => "audit log user agent",
            Self::CreatedAt => "audit log created at",
        })
    }
}

/// Why an [`AuditLogField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AuditLogFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than the column holds.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The id is negative; system events use `0`.
    Negative,
    /// The text contains a NUL character, which `PostgreSQL` cannot store in a text column.
    ContainsNul,
    /// The timestamp lies outside 1000-01-01 to 9999-12-31 (UTC), the range every backend
    /// stores.
    OutOfRange,
}

impl std::fmt::Display for AuditLogFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::Negative => formatter.write_str("must be non-negative"),
            Self::ContainsNul => formatter.write_str("must not contain NUL characters"),
            Self::OutOfRange => {
                formatter.write_str("must lie between 1000-01-01 and 9999-12-31 (UTC)")
            }
        }
    }
}

/// Errors returned by [`AuditLogStore`] and the [`crate::AuditWriter`] built on it.
///
/// `Display` never shows record values or driver text: [`Self::InvalidEntry`] names the field and
/// the rule, and [`Self::Database`] keeps the driver error as its `source()`.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuditLogStoreError {
    /// A request value was refused before the database was touched. Retrying the same request
    /// fails the same way.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: AuditLogField,
        /// Why it was refused.
        problem: AuditLogFieldProblem,
    },
    /// A database operation failed. The `DbError` (its `source()`) carries Forge's
    /// classification: retryable or not, commit outcome unknown, driver error kind.
    #[error("the audit log database operation failed")]
    Database(#[from] DbError),
}

impl AuditLogStoreError {
    const fn invalid(field: AuditLogField, problem: AuditLogFieldProblem) -> Self {
        Self::InvalidEntry { field, problem }
    }
}

type Result<T> = std::result::Result<T, AuditLogStoreError>;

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
    /// Row creation timestamp. Stored at microsecond precision, the finest every backend keeps;
    /// finer digits are truncated, the same way on every backend.
    pub created_at: DateTime<Utc>,
}

impl AuditLogCreate {
    /// Validates deterministic field constraints without allocating models or performing I/O.
    ///
    /// # Errors
    /// [`AuditLogStoreError::InvalidEntry`] naming the first field, in declaration order, that
    /// violates the shared schema contract.
    pub fn validate(&self) -> Result<()> {
        validate_create(self)
            .map_err(|(field, problem)| AuditLogStoreError::invalid(field, problem))
    }

    /// The first field that violates the shared schema contract, and why.
    pub(crate) fn invalid_field(&self) -> Option<(AuditLogField, AuditLogFieldProblem)> {
        validate_create(self).err()
    }

    /// The request exactly as every backend stores it: validated, with `created_at` truncated to
    /// microseconds.
    fn into_stored(mut self) -> Result<StoredAuditLog> {
        self.validate()?;
        // Validated first: the range check keeps the truncation far from chrono's limits.
        self.created_at = self
            .created_at
            .trunc_subsecs(AUDIT_LOG_CREATED_AT_SUBSEC_DIGITS);
        Ok(StoredAuditLog(self))
    }
}

/// An [`AuditLogCreate`] that passed validation and holds the values the row will hold, so the
/// entry built from it equals a later read of the row on every backend.
#[derive(Clone)]
struct StoredAuditLog(AuditLogCreate);

impl StoredAuditLog {
    fn into_active_model(self) -> ActiveModel {
        let Self(request) = self;
        ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            user_id: Set(request.user_id),
            action: Set(request.action),
            entity_type: Set(request.entity_type),
            entity_id: Set(request.entity_id),
            entity_name: Set(request.entity_name),
            details: Set(request.details),
            ip_address: Set(request.ip_address),
            user_agent: Set(request.user_agent),
            created_at: Set(request.created_at),
        }
    }

    /// The row this request became under the id the insert reported.
    fn into_entry(self, id: i64) -> AuditLogEntry {
        let Self(request) = self;
        AuditLogEntry {
            id,
            user_id: request.user_id,
            action: request.action,
            entity_type: request.entity_type,
            entity_id: request.entity_id,
            entity_name: request.entity_name,
            details: request.details,
            ip_address: request.ip_address,
            user_agent: request.user_agent,
            created_at: request.created_at,
        }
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
    /// `limit` is the clamped page size (at most 200); the query fetched up to `limit + 1` rows.
    fn from_overfetch(items: Vec<Model>, total: u64, limit: u64) -> Self {
        let mut items: Vec<AuditLogEntry> = items.into_iter().map(AuditLogEntry::from).collect();
        // Both conversions are lossless for a clamped limit; saturating keeps them total.
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let has_more = items.len() > limit;
        items.truncate(limit);
        Self {
            items,
            total,
            has_more,
        }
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

    /// Inserts one audit log row and returns it.
    ///
    /// The insert is the only statement: the entry is built from the request and the id the
    /// insert reported (`RETURNING id` where the backend supports it, as `PostgreSQL` does, the
    /// driver's last insert id on `MySQL`), never read back, so no failure after the write can
    /// report a stored row as failed. A retryable error (lock timeout, deadlock) comes from the
    /// insert itself, which then wrote nothing. A lost response to the insert (a dropped
    /// connection) leaves the outcome unknown, as for any write; it is not classified retryable,
    /// and a caller that retries it anyway must check the table first. The entry equals what a
    /// later read returns, on every backend (`created_at` at microsecond precision).
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the insert fails.
    pub async fn create(&self, request: AuditLogCreate) -> Result<AuditLogEntry> {
        create_row(&self.db, request).await
    }

    /// Inserts one audit log row in the product's transaction, so it commits or rolls back with
    /// the product's own writes. Like [`Self::create`], one statement and no read-back.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the insert fails.
    pub async fn create_in(
        &self,
        txn: &impl InTransaction,
        request: AuditLogCreate,
    ) -> Result<AuditLogEntry> {
        create_row(txn, request).await
    }

    /// Validates every request, then inserts them in one statement. Nothing is inserted when one
    /// is invalid; an empty batch does nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when a request is invalid or the database operation fails.
    pub async fn create_many(&self, requests: Vec<AuditLogCreate>) -> Result<()> {
        create_rows(&self.db, requests).await
    }

    /// [`Self::create_many`] in the product's transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when a request is invalid or the database operation fails.
    pub async fn create_many_in(
        &self,
        txn: &impl InTransaction,
        requests: Vec<AuditLogCreate>,
    ) -> Result<()> {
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
    ) -> Result<u64> {
        Entity::find()
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .count(&self.db)
            .await
            .map_err(database)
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
    ) -> Result<u64> {
        if actions.is_empty() {
            return Ok(0);
        }
        Entity::find()
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .filter(Column::Action.is_in(actions.iter().copied()))
            .count(&self.db)
            .await
            .map_err(database)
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
    ) -> Result<u64> {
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
            .map_err(database)?
            .unwrap_or(0);

        // `COUNT(DISTINCT ..)` is never negative.
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Deletes rows created before the supplied cutoff and returns how many were deleted.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn delete_before(&self, before: DateTime<Utc>) -> Result<u64> {
        let result = Entity::delete_many()
            .filter(Column::CreatedAt.lt(before))
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected)
    }

    /// Finds audit logs with shared cursor filtering, newest first.
    ///
    /// The total and the page are read in one read-only snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`), so they describe the same committed
    /// state: a row written concurrently is in both or in neither.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_with_filters_cursor(
        &self,
        query: AuditLogQuery<'_>,
    ) -> Result<AuditLogCursorSlice> {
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
        let count = statement.clone();
        if let Some((created_at, id)) = query.cursor {
            statement = statement.filter(
                Condition::any().add(Column::CreatedAt.lt(created_at)).add(
                    Condition::all()
                        .add(Column::CreatedAt.eq(created_at))
                        .add(Column::Id.lt(id)),
                ),
            );
        }
        let page = statement
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .limit(limit.saturating_add(1));

        aster_forge_db::transaction::with_read_snapshot(&self.db, async |snapshot| {
            let total = count.count(snapshot).await.map_err(database)?;
            // Test hook: a write committed here must not reach the page read below.
            aster_forge_db::pause_point!("audit_log_cursor.after_count");
            let items = page.all(snapshot).await.map_err(database)?;
            Ok(AuditLogCursorSlice::from_overfetch(items, total, limit))
        })
        .await
    }
}

/// One `INSERT`, and the entry built from what it stored. `ActiveModel::insert` would read the
/// row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless sea-orm's
/// `sqlite-use-returning-for-3_35` happens to be unified in): a failure of that read after an
/// autocommitted insert reported a stored row as a retryable error, and the retry stored it twice.
async fn create_row<C>(db: &C, request: AuditLogCreate) -> Result<AuditLogEntry>
where
    C: ConnectionTrait,
{
    let stored = request.into_stored()?;
    let id = Entity::insert(stored.clone().into_active_model())
        .exec(db)
        .await
        .map_err(database)?
        .last_insert_id;
    // Test hook: the row is written (committed, outside a transaction). Nothing after this point
    // may touch the database, or its failure would report a stored row as failed.
    aster_forge_db::pause_point!("audit_log_create.after_insert");
    Ok(stored.into_entry(id))
}

/// Validates and inserts `requests` on `db`; the writer calls it in its own transaction on the
/// store's connection.
pub(crate) async fn create_rows<C>(db: &C, requests: Vec<AuditLogCreate>) -> Result<()>
where
    C: ConnectionTrait,
{
    if requests.is_empty() {
        return Ok(());
    }
    let models = requests
        .into_iter()
        .map(|request| request.into_stored().map(StoredAuditLog::into_active_model))
        .collect::<Result<Vec<_>>>()?;
    Entity::insert_many(models)
        .exec(db)
        .await
        .map_err(database)?;
    Ok(())
}

/// A driver error, classified by `DbError`.
fn database(error: sea_orm::DbErr) -> AuditLogStoreError {
    AuditLogStoreError::Database(DbError::from(error))
}

/// A field the shared schema refuses, and why.
type Invalid = (AuditLogField, AuditLogFieldProblem);

fn validate_create(request: &AuditLogCreate) -> std::result::Result<(), Invalid> {
    if request.user_id < 0 {
        return Err((AuditLogField::UserId, AuditLogFieldProblem::Negative));
    }
    validate_non_empty(AuditLogField::Action, &request.action)?;
    validate_text(
        AuditLogField::Action,
        &request.action,
        AUDIT_LOG_ACTION_MAX_BYTES,
    )?;
    validate_non_empty(AuditLogField::EntityType, &request.entity_type)?;
    validate_text(
        AuditLogField::EntityType,
        &request.entity_type,
        AUDIT_LOG_ENTITY_TYPE_MAX_BYTES,
    )?;
    if let Some(value) = &request.entity_name {
        validate_text(
            AuditLogField::EntityName,
            value,
            AUDIT_LOG_ENTITY_NAME_MAX_BYTES,
        )?;
    }
    if let Some(value) = &request.details {
        validate_text(AuditLogField::Details, value, AUDIT_LOG_DETAILS_MAX_BYTES)?;
    }
    if let Some(value) = &request.ip_address {
        validate_text(
            AuditLogField::IpAddress,
            value,
            AUDIT_LOG_IP_ADDRESS_MAX_BYTES,
        )?;
    }
    if let Some(value) = &request.user_agent {
        validate_text(
            AuditLogField::UserAgent,
            value,
            AUDIT_LOG_USER_AGENT_MAX_BYTES,
        )?;
    }
    if !(AUDIT_LOG_CREATED_AT_MIN_MICROS..=AUDIT_LOG_CREATED_AT_MAX_MICROS)
        .contains(&request.created_at.timestamp_micros())
    {
        return Err((AuditLogField::CreatedAt, AuditLogFieldProblem::OutOfRange));
    }
    Ok(())
}

fn validate_non_empty(field: AuditLogField, value: &str) -> std::result::Result<(), Invalid> {
    if value.trim().is_empty() {
        return Err((field, AuditLogFieldProblem::Empty));
    }
    Ok(())
}

/// Every stored string: no NUL (the same rule on every backend, since `PostgreSQL` refuses it in
/// text), and at most `max_bytes`.
fn validate_text(
    field: AuditLogField,
    value: &str,
    max_bytes: usize,
) -> std::result::Result<(), Invalid> {
    if value.contains('\0') {
        return Err((field, AuditLogFieldProblem::ContainsNul));
    }
    if value.len() > max_bytes {
        return Err((field, AuditLogFieldProblem::TooLong { max_bytes }));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
