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
    /// The domain that owns this table: the name of its migration set and the prefix of its
    /// migration entries. TODO(RFC-0001): moves to `aster_forge_runtime` with the table.
    pub const DOMAIN: aster_forge_utils::reverse_dns::ReverseDns =
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.runtime");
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
    /// The domain that owns this table: the name of its migration set and the prefix of its
    /// migration entries. TODO(RFC-0001): moves to `aster_forge_tasks` with the table.
    pub const DOMAIN: aster_forge_utils::reverse_dns::ReverseDns =
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.tasks");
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
    /// The domain that owns this table: the name of its migration set and the prefix of its
    /// migration entries. TODO(RFC-0001): moves to `aster_forge_mail` with the table.
    pub const DOMAIN: aster_forge_utils::reverse_dns::ReverseDns =
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.mail");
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
    /// Index name for due-row dispatch scans.
    pub const DUE_INDEX: &str = "idx_aster_forge_mail_outbox_due";
    /// Index name for stale-processing recovery scans.
    pub const PROCESSING_INDEX: &str = "idx_aster_forge_mail_outbox_processing";
    /// Index name for sent-row retention scans.
    pub const SENT_AT_INDEX: &str = "idx_aster_forge_mail_outbox_sent_at";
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
    ];
}

/// `aster_forge_audit_logs`.
#[cfg(feature = "audit-log")]
pub mod audit_logs {
    /// The domain that owns this table: the name of its migration set and the prefix of its
    /// migration entries. TODO(RFC-0001): moves to `aster_forge_audit` with the table.
    pub const DOMAIN: aster_forge_utils::reverse_dns::ReverseDns =
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.audit");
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
    ];
}

/// `aster_forge_system_config`.
#[cfg(feature = "system-config")]
pub mod system_config {
    /// The domain that owns this table: the name of its migration set and the prefix of its
    /// migration entries. TODO(RFC-0001): moves to `aster_forge_config` with the table.
    pub const DOMAIN: aster_forge_utils::reverse_dns::ReverseDns =
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.config");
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
    /// The name resolves to something other than a table: a view, or (on `SQLite`) a temporary
    /// or earlier-attached object that shadows the table. Migrations do not fix this.
    NotATable(&'static str),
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
            Self::NotATable(table) => write!(
                formatter,
                "`{table}` resolves to a view or another object that is not a table"
            ),
            Self::Columns { table, columns } => {
                write!(formatter, "columns {columns:?} of table `{table}`")
            }
        }
    }
}

pub use aster_forge_utils::reverse_dns::ReverseDns;

/// Name and columns of one Forge table, read from its entity (never listed by hand).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableSpec {
    table: &'static str,
    columns: Vec<&'static str>,
}

impl TableSpec {
    /// The table `E` maps, with every column of `E` in declaration order.
    #[must_use]
    pub fn of<E: sea_orm::EntityTrait>() -> Self {
        use sea_orm::{IdenStatic, Iterable};
        Self {
            table: E::default().table_name(),
            columns: E::Column::iter().map(|column| column.as_str()).collect(),
        }
    }

    /// The table name.
    #[must_use]
    pub const fn table(&self) -> &'static str {
        self.table
    }

    /// The columns, in the entity's declaration order.
    #[must_use]
    pub fn columns(&self) -> &[&'static str] {
        &self.columns
    }
}

/// Proof that the tables of a set of [`TableSpec`]s were found on a connection, with every
/// column. Only [`verify`] creates one (directly, or through [`SchemaPreflight::run`] and
/// `aster_forge_db_migration::run_product_migrations`); stores are then built from it with
/// [`ForgeStore::connect`], without querying the database again.
///
/// Nothing outside this module can build it (its fields are private):
///
/// ```compile_fail,E0451
/// fn forge(db: sea_orm::DatabaseConnection) -> aster_forge_db::schema::ForgeReady {
///     aster_forge_db::schema::ForgeReady { db, tables: Vec::new() }
/// }
/// ```
#[derive(Debug)]
pub struct ForgeReady {
    db: sea_orm::DatabaseConnection,
    tables: Vec<TableSpec>,
}

impl ForgeReady {
    /// The verified tables, in check order.
    #[must_use]
    pub fn tables(&self) -> &[TableSpec] {
        &self.tables
    }

    /// What of `required` the verified set lacks: tables it does not contain, and columns it
    /// did not check.
    fn unverified(&self, required: &[TableSpec]) -> Vec<SchemaGap> {
        let mut unverified = Vec::new();
        for spec in required {
            let mut verified = self
                .tables
                .iter()
                .filter(|verified| verified.table == spec.table)
                .peekable();
            if verified.peek().is_none() {
                unverified.push(SchemaGap::Table(spec.table));
                continue;
            }
            let checked: Vec<&'static str> = verified
                .flat_map(|verified| verified.columns.iter().copied())
                .collect();
            let columns: Vec<&'static str> = spec
                .columns
                .iter()
                .copied()
                .filter(|column| !checked.contains(column))
                .collect();
            if !columns.is_empty() {
                unverified.push(SchemaGap::Columns {
                    table: spec.table,
                    columns,
                });
            }
        }
        unverified
    }
}

/// Proof, for store `S`, that its tables are part of a [`ForgeReady`] set. Only
/// [`ForgeStore::connect`] creates one; it carries the verified connection, so a store cannot be
/// assembled over another one.
///
/// Nothing outside this module can build it (its fields are private):
///
/// ```compile_fail,E0451
/// fn forge(db: sea_orm::DatabaseConnection) -> aster_forge_db::schema::Verified<()> {
///     aster_forge_db::schema::Verified { db, store: std::marker::PhantomData }
/// }
/// ```
pub struct Verified<S> {
    db: sea_orm::DatabaseConnection,
    store: std::marker::PhantomData<fn() -> S>,
}

impl<S> Verified<S> {
    const fn new(db: sea_orm::DatabaseConnection) -> Self {
        Self {
            db,
            store: std::marker::PhantomData,
        }
    }

    /// The verified connection, for the store to keep.
    #[must_use]
    pub fn into_connection(self) -> sea_orm::DatabaseConnection {
        self.db
    }
}

/// A store over Forge-owned tables. It is built only by [`Self::connect_with`] (or
/// [`Self::connect`] when it has no configuration), which needs a [`ForgeReady`] whose verified
/// set contains every column of [`Self::tables`], and hands [`Self::assemble`] a [`Verified`]
/// proof. Holding a store therefore proves its tables were checked: store methods never check
/// the schema again, and no store keeps a "verified" flag.
///
/// Inputs a store cannot work without (a hashing key, a registry) are its [`Self::Config`],
/// passed at construction, so a store never exists half-configured; stores without such inputs
/// use `Config = ()` and the short [`Self::connect`].
///
/// ```ignore
/// impl ForgeStore for AuditLogDbStore {
///     const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");
///     type Config = ();
///     fn tables() -> Vec<TableSpec> {
///         vec![TableSpec::of::<entity::Entity>()]
///     }
///     fn assemble(proof: Verified<Self>, (): ()) -> Self {
///         Self { db: proof.into_connection() }
///     }
/// }
///
/// let audit = AuditLogDbStore::connect(&ready)?;
/// let tokens = VerificationTokenStore::connect_with(&ready, code_hash_key)?;
/// ```
///
/// A store cannot be connected without a [`ForgeReady`]:
///
/// ```compile_fail,E0308
/// use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// struct Store;
/// impl ForgeStore for Store {
///     const DOMAIN: ReverseDns = ReverseDns::new("com.example.doc");
///     type Config = ();
///     fn tables() -> Vec<TableSpec> {
///         Vec::new()
///     }
///     fn assemble(proof: Verified<Self>, (): ()) -> Self {
///         drop(proof);
///         Self
///     }
/// }
///
/// fn build(db: &sea_orm::DatabaseConnection) {
///     let _ = Store::connect(db);
/// }
/// ```
///
/// A store with a configuration cannot skip it through the short form:
///
/// ```compile_fail,E0271
/// use aster_forge_db::schema::{ForgeReady, ForgeStore, TableSpec, Verified};
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// struct Keyed(u8);
/// impl ForgeStore for Keyed {
///     const DOMAIN: ReverseDns = ReverseDns::new("com.example.keyed");
///     type Config = u8;
///     fn tables() -> Vec<TableSpec> {
///         Vec::new()
///     }
///     fn assemble(proof: Verified<Self>, key: u8) -> Self {
///         drop(proof);
///         Self(key)
///     }
/// }
///
/// fn build(ready: &ForgeReady) {
///     let _ = Keyed::connect(ready);
/// }
/// ```
pub trait ForgeStore: Sized {
    /// The domain that owns the store's tables and their migrations, as reverse DNS
    /// (`com.astercosm.forge.audit`): the prefix of its migration entries, named in
    /// [`StoreNotReady`]. The domain crate defines the constant once and its store and migration
    /// set both refer to it.
    const DOMAIN: ReverseDns;

    /// Inputs the store cannot work without, passed at construction; `()` when there are none.
    type Config;

    /// The tables the store reads and writes, in check order.
    fn tables() -> Vec<TableSpec>;

    /// Builds the store from the proof that its tables were checked, and its configuration.
    fn assemble(proof: Verified<Self>, config: Self::Config) -> Self;

    /// Builds the store over `ready`'s connection with `config`. It does not query the
    /// database: it only checks that every column of [`Self::tables`] is in `ready`'s verified
    /// set. Build each store once at startup and reuse or clone it (clones share the pool), never
    /// per request.
    ///
    /// # Errors
    ///
    /// [`StoreNotReady`] naming the store, its domain and every table or column the verified
    /// set lacks.
    fn connect_with(ready: &ForgeReady, config: Self::Config) -> Result<Self, StoreNotReady> {
        let unverified = ready.unverified(&Self::tables());
        if unverified.is_empty() {
            Ok(Self::assemble(Verified::new(ready.db.clone()), config))
        } else {
            Err(StoreNotReady {
                store: std::any::type_name::<Self>(),
                domain: Self::DOMAIN.clone(),
                unverified,
            })
        }
    }

    /// [`Self::connect_with`] for a store without configuration (`Config = ()`).
    ///
    /// # Errors
    ///
    /// As [`Self::connect_with`].
    fn connect(ready: &ForgeReady) -> Result<Self, StoreNotReady>
    where
        Self: ForgeStore<Config = ()>,
    {
        Self::connect_with(ready, ())
    }
}

/// A store's tables were not part of the verified set it was connected from: the domain that
/// owns them was not verified (for products, its migrations were not extended).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreNotReady {
    store: &'static str,
    domain: ReverseDns,
    unverified: Vec<SchemaGap>,
}

impl StoreNotReady {
    /// The store's type name.
    #[must_use]
    pub const fn store(&self) -> &'static str {
        self.store
    }

    /// The domain that owns the store's tables ([`ForgeStore::DOMAIN`]).
    #[must_use]
    pub const fn domain(&self) -> &ReverseDns {
        &self.domain
    }

    /// The tables or columns the store needs that the verified set lacks, in the store's order.
    #[must_use]
    pub fn unverified(&self) -> &[SchemaGap] {
        &self.unverified
    }
}

impl std::fmt::Display for StoreNotReady {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "store {} (domain `{}`) requires ",
            self.store, self.domain
        )?;
        write_gaps(formatter, &self.unverified)?;
        let verb = if self.unverified.len() == 1 {
            "was"
        } else {
            "were"
        };
        write!(
            formatter,
            ", which {verb} not verified — extend `{}`'s migrations, or require the store in the \
             schema preflight",
            self.domain
        )
    }
}

impl std::error::Error for StoreNotReady {}

/// The database lacks Forge-owned schema: every missing table or column of the verified set,
/// in check order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaOutdated {
    gaps: Vec<SchemaGap>,
}

impl SchemaOutdated {
    /// The gaps, in check order; never empty.
    #[must_use]
    pub fn gaps(&self) -> &[SchemaGap] {
        &self.gaps
    }
}

impl std::fmt::Display for SchemaOutdated {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the database lacks Forge-owned schema: ")?;
        write_gaps(formatter, &self.gaps)?;
        if self
            .gaps
            .iter()
            .any(|gap| !matches!(gap, SchemaGap::NotATable(_)))
        {
            formatter.write_str(" (run the Forge migrations)")?;
        }
        if self
            .gaps
            .iter()
            .any(|gap| matches!(gap, SchemaGap::NotATable(_)))
        {
            formatter.write_str(
                " (a same-named object shadows a table: check the current database, the search \
                 path and same-named views or temporary objects)",
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for SchemaOutdated {}

fn write_gaps(formatter: &mut std::fmt::Formatter<'_>, gaps: &[SchemaGap]) -> std::fmt::Result {
    for (index, gap) in gaps.iter().enumerate() {
        if index > 0 {
            formatter.write_str("; ")?;
        }
        write!(formatter, "{gap}")?;
    }
    Ok(())
}

/// Why [`verify`] produced no [`ForgeReady`].
#[derive(Debug, thiserror::Error)]
pub enum SchemaCheckError {
    /// Tables or columns are missing; the Forge migrations have not run.
    #[error(transparent)]
    SchemaOutdated(#[from] SchemaOutdated),
    /// The catalog query failed. The message stays generic; the driver error is the source.
    #[error("the Forge schema check could not read the database catalog")]
    Catalog(#[source] crate::DbError),
}

/// Checks every table of `tables`, with every column, on `db` and returns the proof for `db`.
/// This is the only way to build a [`ForgeReady`], and the proof is always for the pool that was
/// checked.
///
/// Specs of one table are merged and the table is read once, so the proof for it comes from one
/// catalog observation. Tables resolve exactly as the stores' unqualified SQL resolves them. The
/// check runs on one pooled session and stands for the whole pool, so every session must resolve
/// unqualified table names alike: configure a `PostgreSQL` search path or a `MySQL` database for
/// the pool (connection URL or options), never with `SET` / `USE` on one session.
///
/// # Errors
///
/// [`SchemaCheckError::SchemaOutdated`] listing every missing table and column, in the order the
/// tables first appear in `tables`, or [`SchemaCheckError::Catalog`] when a catalog query fails.
pub async fn verify(
    db: &sea_orm::DatabaseConnection,
    tables: Vec<TableSpec>,
) -> Result<ForgeReady, SchemaCheckError> {
    let mut merged: Vec<TableSpec> = Vec::with_capacity(tables.len());
    for spec in tables {
        if let Some(existing) = merged.iter_mut().find(|table| table.table == spec.table) {
            for column in spec.columns {
                if !existing.columns.contains(&column) {
                    existing.columns.push(column);
                }
            }
        } else {
            merged.push(spec);
        }
    }
    let mut gaps = Vec::new();
    for spec in &merged {
        if let Some(gap) = missing(db, spec.table, &spec.columns)
            .await
            .map_err(SchemaCheckError::Catalog)?
        {
            gaps.push(gap);
        }
    }
    if gaps.is_empty() {
        Ok(ForgeReady {
            db: db.clone(),
            tables: merged,
        })
    } else {
        Err(SchemaOutdated { gaps }.into())
    }
}

/// The schema check for a runtime that runs no migrations: it verifies every table of the
/// required stores and returns the [`ForgeReady`] they are then connected from. Products that
/// run migrations get theirs from `aster_forge_db_migration::run_product_migrations`.
///
/// ```ignore
/// let ready = SchemaPreflight::new(&db)
///     .require::<MailOutboxDbStore>()
///     .require::<AuditLogDbStore>()
///     .run()
///     .await?;
/// let mail = MailOutboxDbStore::connect(&ready)?;
/// let audit = AuditLogDbStore::connect(&ready)?;
/// ```
#[must_use = "the check runs in `run`"]
pub struct SchemaPreflight<'db> {
    db: &'db sea_orm::DatabaseConnection,
    stores: Vec<RequiredStore>,
}

/// One store a [`SchemaPreflight`] checks.
struct RequiredStore {
    id: std::any::TypeId,
    name: &'static str,
    tables: Vec<TableSpec>,
}

impl<'db> SchemaPreflight<'db> {
    /// No store yet, on `db`.
    pub const fn new(db: &'db sea_orm::DatabaseConnection) -> Self {
        Self {
            db,
            stores: Vec::new(),
        }
    }

    /// Adds store `S` to the check.
    pub fn require<S: ForgeStore + 'static>(mut self) -> Self {
        self.stores.push(RequiredStore {
            id: std::any::TypeId::of::<S>(),
            name: std::any::type_name::<S>(),
            tables: S::tables(),
        });
        self
    }

    /// Verifies every required store's tables, in the order the stores were required.
    ///
    /// # Errors
    ///
    /// [`SchemaPreflightError::DuplicateStore`] when a store was required twice (before any
    /// catalog query), otherwise [`SchemaPreflightError::Check`] with every missing table and
    /// column of every store, or the catalog failure.
    pub async fn run(self) -> Result<ForgeReady, SchemaPreflightError> {
        for (index, store) in self.stores.iter().enumerate() {
            if self.stores[..index]
                .iter()
                .any(|earlier| earlier.id == store.id)
            {
                return Err(SchemaPreflightError::DuplicateStore(store.name));
            }
        }
        let tables = self
            .stores
            .into_iter()
            .flat_map(|store| store.tables)
            .collect();
        Ok(verify(self.db, tables).await?)
    }
}

/// Why a [`SchemaPreflight`] produced no [`ForgeReady`].
#[derive(Debug, thiserror::Error)]
pub enum SchemaPreflightError {
    /// The same store was required twice; the preflight is assembled wrong.
    #[error("the schema preflight requires store `{0}` twice")]
    DuplicateStore(&'static str),
    /// The schema check failed.
    #[error(transparent)]
    Check(#[from] SchemaCheckError),
}

/// Checks that `table` exists with every column in `columns`, resolving the table exactly as
/// unqualified SQL does: the connection's `search_path` on `PostgreSQL`, the current database on
/// `MySQL`, the main schema on `SQLite`. One catalog query.
///
/// # Errors
///
/// Returns the catalog query's error.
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
        // `table_xinfo` also lists hidden columns, so generated columns count.
        _ => "SELECT name FROM pragma_table_xinfo(?)",
    };
    match table_kind(db, backend, table).await? {
        TableKind::Table => {}
        TableKind::Missing => return Ok(Some(SchemaGap::Table(table))),
        TableKind::NotATable => return Ok(Some(SchemaGap::NotATable(table))),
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

/// What unqualified SQL resolves a table name to, independently of its columns (a table can
/// have none). A view, index, sequence or virtual table of that name is not a table: a store
/// writes rows.
enum TableKind {
    /// An ordinary (or partitioned) table.
    Table,
    /// Nothing.
    Missing,
    /// A view or another object that is not a table.
    NotATable,
}

async fn table_kind<C: sea_orm::ConnectionTrait>(
    db: &C,
    backend: sea_orm::DatabaseBackend,
    table: &'static str,
) -> crate::Result<TableKind> {
    use sea_orm::{DatabaseBackend, Statement};
    let sql = match backend {
        // Resolved through the search path; `r` and `p` are ordinary and partitioned tables.
        DatabaseBackend::Postgres => {
            "SELECT CAST(CASE WHEN relkind IN ('r', 'p') THEN 1 ELSE 0 END AS BIGINT) \
             FROM pg_class WHERE oid = to_regclass($1::text)"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(CASE WHEN table_type = 'BASE TABLE' THEN 1 ELSE 0 END AS SIGNED) \
             FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?"
        }
        // The object unqualified SQL resolves: `temp` first, then `main`, then attached schemas
        // in attach order.
        _ => {
            "SELECT CAST(t.type = 'table' AS INTEGER) FROM pragma_table_list(?) AS t \
             JOIN pragma_database_list AS d ON d.name = t.schema \
             ORDER BY CASE t.schema WHEN 'temp' THEN 0 WHEN 'main' THEN 1 ELSE 2 END, d.seq \
             LIMIT 1"
        }
    };
    let is_table = db
        .query_one_raw(Statement::from_sql_and_values(backend, sql, [table.into()]))
        .await
        .map_err(crate::DbError::from)?
        .map(|row| row.try_get_by_index::<i64>(0))
        .transpose()
        .map_err(crate::DbError::from)?;
    Ok(match is_table {
        None => TableKind::Missing,
        Some(0) => TableKind::NotATable,
        Some(_) => TableKind::Table,
    })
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

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

    use aster_forge_utils::reverse_dns::ReverseDns;

    use super::{
        ForgeReady, ForgeStore, SchemaCheckError, SchemaGap, SchemaOutdated, SchemaPreflight,
        SchemaPreflightError, StoreNotReady, TableSpec, Verified, verify,
    };

    mod tokens {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_tokens")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            pub purpose: String,
            pub holder: Option<String>,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// The same table as `tokens`, without `holder`: a narrower verified set.
    mod tokens_narrow {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_tokens")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            pub purpose: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    mod cooldowns {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_cooldowns")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            pub available_at: i64,
            pub holder: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// A store over one table, with a required construction input.
    #[derive(Debug)]
    struct Tokens {
        db: DatabaseConnection,
        limit: u8,
    }

    impl ForgeStore for Tokens {
        const DOMAIN: ReverseDns = ReverseDns::new("com.example.tokens");
        type Config = u8;

        fn tables() -> Vec<TableSpec> {
            vec![TableSpec::of::<tokens::Entity>()]
        }

        fn assemble(proof: Verified<Self>, limit: u8) -> Self {
            Self {
                db: proof.into_connection(),
                limit,
            }
        }
    }

    /// A store over two tables, checked in that order.
    #[derive(Debug)]
    struct Cooldowns;

    impl ForgeStore for Cooldowns {
        const DOMAIN: ReverseDns = ReverseDns::new("com.example.cooldowns");
        type Config = ();

        fn tables() -> Vec<TableSpec> {
            vec![
                TableSpec::of::<cooldowns::Entity>(),
                TableSpec::of::<tokens::Entity>(),
            ]
        }

        fn assemble(proof: Verified<Self>, (): ()) -> Self {
            drop(proof.into_connection());
            Self
        }
    }

    const TOKENS: &str =
        "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text, holder text)";
    const COOLDOWNS: &str =
        "CREATE TABLE t_cooldowns (id integer PRIMARY KEY, available_at integer, holder text)";

    async fn memory() -> DatabaseConnection {
        Database::connect("sqlite::memory:").await.unwrap()
    }

    async fn execute(db: &DatabaseConnection, sql: &str) {
        db.execute_unprepared(sql).await.unwrap();
    }

    fn check_gaps(error: SchemaCheckError) -> SchemaOutdated {
        match error {
            SchemaCheckError::SchemaOutdated(outdated) => outdated,
            SchemaCheckError::Catalog(error) => panic!("catalog error: {error}"),
        }
    }

    fn preflight_gaps(error: SchemaPreflightError) -> SchemaOutdated {
        match error {
            SchemaPreflightError::Check(error) => check_gaps(error),
            SchemaPreflightError::DuplicateStore(name) => panic!("duplicate store {name}"),
        }
    }

    fn columns(table: &'static str, columns: &[&'static str]) -> SchemaGap {
        SchemaGap::Columns {
            table,
            columns: columns.to_vec(),
        }
    }

    async fn ready_for(db: &DatabaseConnection, tables: Vec<TableSpec>) -> ForgeReady {
        verify(db, tables).await.expect("the tables match")
    }

    #[test]
    fn table_specs_read_names_from_the_entity() {
        let spec = TableSpec::of::<tokens::Entity>();
        assert_eq!(spec.table(), "t_tokens");
        assert_eq!(spec.columns(), ["id", "purpose", "holder"]);
        let tables: Vec<&str> = Cooldowns::tables().iter().map(TableSpec::table).collect();
        assert_eq!(tables, ["t_cooldowns", "t_tokens"]);
    }

    /// Zero sets: an empty verification is ready, verifies nothing, and connects no store.
    #[tokio::test]
    async fn an_empty_verification_is_ready_but_connects_no_store() {
        let db = memory().await;
        let ready = ready_for(&db, Vec::new()).await;
        assert!(ready.tables().is_empty());
        let error = Tokens::connect_with(&ready, 1).expect_err("t_tokens was not verified");
        assert_eq!(error.unverified(), [SchemaGap::Table("t_tokens")]);
    }

    /// A missing table, one missing column and several missing columns are each reported by
    /// name, in the order of the specs.
    #[tokio::test]
    async fn verification_reports_every_gap_in_check_order() {
        let db = memory().await;
        let error = verify(&db, Cooldowns::tables())
            .await
            .expect_err("no tables");
        assert_eq!(
            check_gaps(error).gaps(),
            [
                SchemaGap::Table("t_cooldowns"),
                SchemaGap::Table("t_tokens")
            ]
        );

        execute(
            &db,
            "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text)",
        )
        .await;
        execute(&db, "CREATE TABLE t_cooldowns (id integer PRIMARY KEY)").await;
        let error = verify(&db, Cooldowns::tables())
            .await
            .expect_err("missing columns");
        let outdated = check_gaps(error);
        assert_eq!(
            outdated.gaps(),
            [
                columns("t_cooldowns", &["available_at", "holder"]),
                columns("t_tokens", &["holder"]),
            ]
        );
        assert_eq!(
            outdated.to_string(),
            "the database lacks Forge-owned schema: \
             columns [\"available_at\", \"holder\"] of table `t_cooldowns`; \
             columns [\"holder\"] of table `t_tokens` (run the Forge migrations)"
        );
    }

    /// Specs of one table are merged and the table is read once: one gap per table, with the
    /// union of the columns, and one merged spec in the verified set.
    #[tokio::test]
    async fn specs_of_one_table_are_merged_into_one_check() {
        let db = memory().await;
        let specs = || {
            vec![
                TableSpec::of::<tokens_narrow::Entity>(),
                TableSpec::of::<cooldowns::Entity>(),
                TableSpec::of::<tokens::Entity>(),
                TableSpec::of::<tokens::Entity>(),
            ]
        };
        let error = verify(&db, specs()).await.expect_err("no tables");
        assert_eq!(
            check_gaps(error).gaps(),
            [
                SchemaGap::Table("t_tokens"),
                SchemaGap::Table("t_cooldowns")
            ]
        );
        execute(
            &db,
            "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text)",
        )
        .await;
        execute(&db, COOLDOWNS).await;
        let error = verify(&db, specs()).await.expect_err("holder is missing");
        assert_eq!(check_gaps(error).gaps(), [columns("t_tokens", &["holder"])]);
        execute(&db, "ALTER TABLE t_tokens ADD COLUMN holder text").await;
        let ready = ready_for(&db, specs()).await;
        let tables: Vec<(&str, &[&str])> = ready
            .tables()
            .iter()
            .map(|spec| (spec.table(), spec.columns()))
            .collect();
        assert_eq!(
            tables,
            [
                ("t_tokens", &["id", "purpose", "holder"][..]),
                ("t_cooldowns", &["id", "available_at", "holder"][..]),
            ]
        );
    }

    /// Every store whose tables are in the verified set connects over the verified connection.
    #[tokio::test]
    async fn every_store_in_the_verified_set_connects() {
        let db = memory().await;
        execute(&db, TOKENS).await;
        execute(&db, COOLDOWNS).await;
        let ready = ready_for(&db, Cooldowns::tables()).await;
        let tokens = Tokens::connect_with(&ready, 1).expect("t_tokens is verified");
        Cooldowns::connect(&ready).expect("both tables are verified");
        tokens
            .db
            .execute_unprepared("INSERT INTO t_tokens (purpose) VALUES ('x')")
            .await
            .expect("the store uses the verified connection");
    }

    /// `connect_with` hands the configuration to `assemble`; a store with `Config = ()` uses the
    /// short `connect`.
    #[tokio::test]
    async fn connect_with_passes_the_configuration_and_connect_needs_none() {
        let db = memory().await;
        execute(&db, TOKENS).await;
        execute(&db, COOLDOWNS).await;
        let ready = ready_for(&db, Cooldowns::tables()).await;
        for limit in [0, 7, u8::MAX] {
            let tokens = Tokens::connect_with(&ready, limit).expect("t_tokens is verified");
            assert_eq!(tokens.limit, limit);
        }
        Cooldowns::connect(&ready).expect("no configuration");
        Cooldowns::connect_with(&ready, ()).expect("the long form works too");
    }

    /// `connect` checks the verified set in memory: with the pool closed, a store whose tables
    /// are in the set still connects, and one whose table is absent fails naming the store and
    /// that table, without a catalog error.
    #[tokio::test]
    async fn connect_checks_the_verified_set_without_touching_the_database() {
        let db = memory().await;
        execute(&db, TOKENS).await;
        let ready = ready_for(&db, Tokens::tables()).await;
        db.close().await.unwrap();

        Tokens::connect_with(&ready, 1).expect("no database access needed");
        let error = Cooldowns::connect(&ready).expect_err("t_cooldowns was not verified");
        assert!(error.store().ends_with("Cooldowns"), "{}", error.store());
        assert_eq!(error.domain().as_str(), "com.example.cooldowns");
        assert_eq!(error.unverified(), [SchemaGap::Table("t_cooldowns")]);
        assert_eq!(
            error.to_string(),
            format!(
                "store {} (domain `com.example.cooldowns`) requires table `t_cooldowns`, which \
                 was not verified — extend `com.example.cooldowns`'s migrations, or require the \
                 store in the schema preflight",
                std::any::type_name::<Cooldowns>()
            )
        );
    }

    /// Columns the verified set did not check are not ready, even when the table is.
    #[tokio::test]
    async fn columns_outside_the_verified_set_are_not_ready() {
        let db = memory().await;
        execute(&db, TOKENS).await;
        let ready = ready_for(&db, vec![TableSpec::of::<tokens_narrow::Entity>()]).await;
        assert_eq!(
            Tokens::connect_with(&ready, 1).expect_err("holder was not checked"),
            StoreNotReady {
                store: std::any::type_name::<Tokens>(),
                domain: ReverseDns::new("com.example.tokens"),
                unverified: vec![columns("t_tokens", &["holder"])],
            }
        );
    }

    /// A preflight with no store verifies nothing, even on an empty database.
    #[tokio::test]
    async fn an_empty_preflight_is_ready() {
        let ready = SchemaPreflight::new(&memory().await)
            .run()
            .await
            .expect("nothing to check");
        assert!(ready.tables().is_empty());
    }

    /// One store: its gaps, then a ready set it connects from.
    #[tokio::test]
    async fn a_one_store_preflight_verifies_that_store() {
        let db = memory().await;
        let error = SchemaPreflight::new(&db)
            .require::<Tokens>()
            .run()
            .await
            .expect_err("no table");
        assert_eq!(preflight_gaps(error).gaps(), [SchemaGap::Table("t_tokens")]);
        execute(&db, TOKENS).await;
        let ready = SchemaPreflight::new(&db)
            .require::<Tokens>()
            .run()
            .await
            .expect("the table matches the entity");
        Tokens::connect_with(&ready, 1).expect("tokens");
        Cooldowns::connect(&ready).expect_err("cooldowns was not required");
    }

    /// Several stores: one error with every gap of every store, in the order the stores were
    /// required (not by name), and a ready set once every table matches.
    #[tokio::test]
    async fn the_gaps_of_every_required_store_land_in_one_error_in_require_order() {
        let db = memory().await;
        execute(
            &db,
            "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text)",
        )
        .await;
        let error = SchemaPreflight::new(&db)
            .require::<Tokens>()
            .require::<Cooldowns>()
            .run()
            .await
            .expect_err("gaps in both stores");
        assert_eq!(
            preflight_gaps(error).gaps(),
            [
                columns("t_tokens", &["holder"]),
                SchemaGap::Table("t_cooldowns"),
            ]
        );
        let error = SchemaPreflight::new(&db)
            .require::<Cooldowns>()
            .require::<Tokens>()
            .run()
            .await
            .expect_err("gaps in both stores");
        assert_eq!(
            preflight_gaps(error).gaps(),
            [
                SchemaGap::Table("t_cooldowns"),
                columns("t_tokens", &["holder"]),
            ]
        );

        execute(&db, "ALTER TABLE t_tokens ADD COLUMN holder text").await;
        execute(&db, COOLDOWNS).await;
        let ready = SchemaPreflight::new(&db)
            .require::<Tokens>()
            .require::<Cooldowns>()
            .run()
            .await
            .expect("no gap left");
        Tokens::connect_with(&ready, 1).expect("tokens");
        Cooldowns::connect(&ready).expect("cooldowns");
    }

    /// Requiring a store twice is an assembly error, reported before any catalog query (the
    /// pool here is closed, so a query would fail with `Catalog`).
    #[tokio::test]
    async fn requiring_a_store_twice_fails_before_reading_the_catalog() {
        let db = memory().await;
        db.clone().close().await.unwrap();
        let error = SchemaPreflight::new(&db)
            .require::<Tokens>()
            .require::<Cooldowns>()
            .require::<Tokens>()
            .run()
            .await
            .expect_err("tokens twice");
        assert!(
            matches!(error, SchemaPreflightError::DuplicateStore(name) if name.ends_with("Tokens")),
            "{error:?}"
        );
        assert!(error.to_string().contains("twice"), "{error}");
    }

    /// A failed catalog query is not a schema gap, and its message does not carry driver text.
    #[tokio::test]
    async fn a_failed_catalog_query_is_reported_without_driver_text() {
        let db = memory().await;
        db.clone().close().await.unwrap();
        let error = verify(&db, Tokens::tables())
            .await
            .expect_err("closed pool");
        assert!(matches!(error, SchemaCheckError::Catalog(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            "the Forge schema check could not read the database catalog"
        );
        assert!(std::error::Error::source(&error).is_some());

        let error = SchemaPreflight::new(&db)
            .require::<Tokens>()
            .run()
            .await
            .expect_err("closed pool");
        assert!(
            matches!(
                error,
                SchemaPreflightError::Check(SchemaCheckError::Catalog(_))
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the Forge schema check could not read the database catalog"
        );
    }

    /// On `SQLite` the object unqualified SQL resolves must be a table: a same-named view is
    /// not, a temp table shadowing a main view is, and a temp view shadowing a main table is not.
    #[tokio::test]
    async fn sqlite_table_check_rejects_a_view_of_the_same_name() {
        let db = memory().await;
        execute(
            &db,
            "CREATE TABLE backing (id integer PRIMARY KEY, purpose text, holder text); \
             CREATE VIEW t_tokens AS SELECT id, purpose, holder FROM backing; \
             CREATE VIEW shadowed AS SELECT id FROM backing; \
             CREATE TEMP TABLE shadowed (a integer, b integer); \
             CREATE TABLE hidden (a integer, b integer); \
             CREATE TEMP VIEW hidden AS SELECT id AS a, purpose AS b FROM backing;",
        )
        .await;
        let error = verify(&db, Tokens::tables())
            .await
            .expect_err("a view is not the table");
        assert_eq!(check_gaps(error).gaps(), [SchemaGap::NotATable("t_tokens")]);
        assert_eq!(
            super::missing(&db, "shadowed", &["a", "b"]).await.unwrap(),
            None
        );
        assert_eq!(
            super::missing(&db, "hidden", &["a", "b"]).await.unwrap(),
            Some(SchemaGap::NotATable("hidden"))
        );
    }

    /// Without `temp` or `main` objects, unqualified SQL resolves the earliest attached schema:
    /// a view there hides a later table of the same name, and a table there wins over a later
    /// view.
    #[tokio::test]
    async fn sqlite_table_check_follows_the_attach_order() {
        let db = memory().await;
        execute(
            &db,
            "ATTACH DATABASE ':memory:' AS early; \
             ATTACH DATABASE ':memory:' AS late; \
             CREATE TABLE early.backing (id integer PRIMARY KEY, purpose text, holder text); \
             CREATE VIEW early.t_tokens AS SELECT id, purpose, holder FROM backing; \
             CREATE TABLE late.t_tokens (id integer PRIMARY KEY, purpose text, holder text); \
             CREATE TABLE early.t_cooldowns (id integer PRIMARY KEY, available_at integer, \
             holder text); \
             CREATE TABLE late.cooldown_backing (id integer PRIMARY KEY, available_at integer, \
             holder text); \
             CREATE VIEW late.t_cooldowns AS SELECT id, available_at, holder \
             FROM cooldown_backing;",
        )
        .await;
        let error = verify(&db, Tokens::tables())
            .await
            .expect_err("the earlier attached view is what the store would read");
        assert_eq!(check_gaps(error).gaps(), [SchemaGap::NotATable("t_tokens")]);
        assert_eq!(
            super::missing(&db, "t_cooldowns", &["id", "available_at", "holder"])
                .await
                .unwrap(),
            None,
            "the earlier attached table is what the store would read"
        );
    }

    /// A temporary view shadowing a migrated table is reported as shadowing, with advice to look
    /// at same-named objects, not to run the migrations again.
    #[tokio::test]
    async fn a_shadowing_view_is_reported_as_such() {
        let db = memory().await;
        execute(&db, TOKENS).await;
        execute(
            &db,
            "CREATE TEMP VIEW t_tokens AS SELECT 1 AS id, 'x' AS purpose, NULL AS holder",
        )
        .await;
        let outdated = check_gaps(
            verify(&db, Tokens::tables())
                .await
                .expect_err("the temp view shadows the table"),
        );
        assert_eq!(outdated.gaps(), [SchemaGap::NotATable("t_tokens")]);
        let message = outdated.to_string();
        assert_eq!(
            message,
            "the database lacks Forge-owned schema: `t_tokens` resolves to a view or another \
             object that is not a table (a same-named object shadows a table: check the current \
             database, the search path and same-named views or temporary objects)"
        );
        assert!(!message.contains("run the Forge migrations"), "{message}");

        // Together with a real gap, both hints appear.
        let outdated = check_gaps(
            verify(&db, Cooldowns::tables())
                .await
                .expect_err("cooldowns is missing too"),
        );
        assert_eq!(
            outdated.gaps(),
            [
                SchemaGap::Table("t_cooldowns"),
                SchemaGap::NotATable("t_tokens")
            ]
        );
        let message = outdated.to_string();
        assert!(message.contains("(run the Forge migrations)"), "{message}");
        assert!(message.contains("shadows a table"), "{message}");
    }

    /// `SQLite` generated columns are columns: present ones pass, missing ones are still gaps.
    #[tokio::test]
    async fn sqlite_generated_columns_count_as_present() {
        let db = memory().await;
        execute(
            &db,
            "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text, \
             holder text GENERATED ALWAYS AS (upper(purpose)) VIRTUAL)",
        )
        .await;
        ready_for(&db, Tokens::tables()).await;
        execute(
            &db,
            "CREATE TABLE t_cooldowns (id integer PRIMARY KEY, \
             holder text GENERATED ALWAYS AS ('x') STORED)",
        )
        .await;
        let error = verify(&db, Cooldowns::tables())
            .await
            .expect_err("available_at is missing");
        assert_eq!(
            check_gaps(error).gaps(),
            [columns("t_cooldowns", &["available_at"])]
        );
    }
}
