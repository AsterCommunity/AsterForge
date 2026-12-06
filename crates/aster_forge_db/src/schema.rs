//! The schema mechanism of Forge-owned tables: verified store construction (`ForgeStore`,
//! `ForgeReady`, `SchemaPreflight`) and the schema gaps a check reports.
//!
//! `aster_forge_db` owns no table (RFC 0001): each table, with its entity, names and migration
//! entries, lives in the domain crate that owns it. Products never use the tables directly: they
//! use the stores.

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

use std::sync::Arc;

use aster_forge_logging::Instrument as _;
use aster_forge_utils::time::Clock;

use crate::clock::StoreClock;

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
/// It also carries the clock every store built from it reads, as a
/// [`StoreClock`] (#286): [`SystemClock`](aster_forge_utils::time::SystemClock) unless [`Self::with_clock`]
/// set the product's own. Set it once, before connecting any store; a clone keeps the clock it
/// was cloned with.
///
/// Nothing outside this module can build it (its fields are private):
///
/// ```compile_fail,E0451
/// fn forge(db: sea_orm::DatabaseConnection) -> aster_forge_db::schema::ForgeReady {
///     aster_forge_db::schema::ForgeReady { db, tables: Vec::new() }
/// }
/// ```
#[derive(Clone, Debug)]
pub struct ForgeReady {
    db: sea_orm::DatabaseConnection,
    tables: Vec<TableSpec>,
    clock: StoreClock,
}

impl ForgeReady {
    /// The same proof, with `clock` as the clock of every store built from it (a test's
    /// `ManualClock`, or a product's own [`Clock`]). The stores read it only after their locks
    /// ([`StoreClock`]); the product keeps its own handle for its own
    /// reads.
    ///
    /// ```ignore
    /// let ready = run_product_migrations::<Migrator>(&db, forge, &lock)
    ///     .await?
    ///     .with_clock(clock.clone());
    /// let tokens = VerificationTokenStore::connect_with(&ready, code_hash_key)?;
    /// ```
    #[must_use]
    pub fn with_clock(self, clock: Arc<dyn Clock>) -> Self {
        Self {
            clock: StoreClock::new(clock),
            ..self
        }
    }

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
/// assembled over another one, and the [`ForgeReady`]'s clock, the only one a store reads.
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
    clock: StoreClock,
    store: std::marker::PhantomData<fn() -> S>,
}

impl<S> Verified<S> {
    const fn new(db: sea_orm::DatabaseConnection, clock: StoreClock) -> Self {
        Self {
            db,
            clock,
            store: std::marker::PhantomData,
        }
    }

    /// The verified connection and the store's clock, for the store to keep. A store that reads
    /// no time drops the clock (`let (db, _clock) = proof.into_parts();`); one that does keeps
    /// it and reads it only through [`StoreClock::now`] after a
    /// lock, never through a clock parameter of its methods.
    #[must_use]
    pub fn into_parts(self) -> (sea_orm::DatabaseConnection, StoreClock) {
        (self.db, self.clock)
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
/// impl ForgeStore for AuditLogStore {
///     const DOMAIN: ReverseDns = DOMAIN;
///     type Config = ();
///     fn tables() -> Vec<TableSpec> {
///         vec![TableSpec::of::<entity::Entity>()]
///     }
///     fn assemble(proof: Verified<Self>, (): ()) -> Self {
///         let (db, _clock) = proof.into_parts();
///         Self { db }
///     }
/// }
///
/// let audit = AuditLogStore::connect(&ready)?;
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
            Ok(Self::assemble(
                Verified::new(ready.db.clone(), ready.clock.clone()),
                config,
            ))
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
    let span = aster_forge_logging::span!(DEBUG, "schema_verify", tables = tables.len());
    check(db, tables).instrument(span).await
}

/// [`verify`], inside its span.
async fn check(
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
    aster_forge_logging::debug!(tables = merged.len(), gaps = gaps.len(), "schema verified");
    if gaps.is_empty() {
        Ok(ForgeReady {
            db: db.clone(),
            tables: merged,
            clock: StoreClock::system(),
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
///     .require::<MailOutboxStore>()
///     .require::<AuditLogStore>()
///     .run()
///     .await?;
/// let mail = MailOutboxStore::connect(&ready)?;
/// let audit = AuditLogStore::connect(&ready)?;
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
        TableKind::Missing => {
            aster_forge_logging::trace!(table, result = "missing_table", "table checked");
            return Ok(Some(SchemaGap::Table(table)));
        }
        TableKind::NotATable => {
            aster_forge_logging::trace!(table, result = "not_a_table", "table checked");
            return Ok(Some(SchemaGap::NotATable(table)));
        }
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
    aster_forge_logging::trace!(
        table,
        result = if missing.is_empty() {
            "complete"
        } else {
            "missing_columns"
        },
        missing = missing.len(),
        "table checked"
    );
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

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
