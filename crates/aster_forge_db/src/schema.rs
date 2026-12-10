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

mod catalog;

pub use aster_forge_utils::reverse_dns::ReverseDns;

use aster_forge_logging::Instrument as _;

use crate::clock::Clock;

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
/// It also carries the clock every store built from it reads, as a [`Clock`] (#286): the
/// process's own, which [`verify`], [`SchemaPreflight::new`] and `run_product_migrations` take as
/// an argument. There is no default clock and no way to swap it afterwards (#445): the product
/// builds one [`Clock`] at startup over its one time source (`SystemClock` in production, a
/// test's `ManualClock`), passes a clone here and keeps another for its own reads, so stores and
/// product read one source.
///
/// ```ignore
/// let time_source: Arc<dyn TimeSource> = Arc::new(SystemClock);
/// let clock = Clock::new(time_source.clone());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &lock, clock.clone()).await?;
/// let tokens = VerificationTokenStore::connect_with(&ready, token_keys)?;
/// ```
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
    clock: Clock,
    max_allowed_packet: Option<u64>,
}

impl ForgeReady {
    /// The verified tables, in check order.
    #[must_use]
    pub fn tables(&self) -> &[TableSpec] {
        &self.tables
    }

    /// Which of `tables` the database has nothing of that name for, in their order, whatever
    /// this proof verified: one catalog query on the verified connection, resolving each name as
    /// the stores' unqualified SQL does (like [`verify`]). A table or a view of that name is not
    /// missing on any backend; other objects count as each backend's catalog lists them:
    ///
    /// - `PostgreSQL`: any relation `to_regclass` resolves through the search path is present,
    ///   an index, a sequence or a session's own temporary table included;
    /// - `SQLite`: tables, views and virtual tables (`pragma_table_list`) are present, in `temp`,
    ///   `main` and attached schemas; an index or a trigger of that name is missing;
    /// - `MySQL`: base tables and views of the current database (`information_schema.tables`) are
    ///   present; a `TEMPORARY` table is missing.
    ///
    /// A name asked twice is answered twice. No query for no names.
    ///
    /// For a decision that depends on tables another component migrated: a store refuses a
    /// database that already has tables it must not run beside (`aster_forge_auth`'s
    /// `NoSecondFactors::connect` refuses one with the second-factor tables).
    ///
    /// # Errors
    ///
    /// The catalog query's [`DbError`](crate::DbError).
    pub async fn missing_tables(
        &self,
        tables: &[&'static str],
    ) -> crate::Result<Vec<&'static str>> {
        catalog::missing(&self.db, tables).await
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
    clock: Clock,
    max_allowed_packet: Option<u64>,
    store: std::marker::PhantomData<fn() -> S>,
}

impl<S> Verified<S> {
    fn new(ready: &ForgeReady) -> Self {
        Self {
            db: ready.db.clone(),
            clock: ready.clock.clone(),
            max_allowed_packet: ready.max_allowed_packet,
            store: std::marker::PhantomData,
        }
    }

    /// `MySQL`'s `max_allowed_packet` in bytes, as the schema check read it: the most one
    /// statement may carry with its values. `None` on the other backends.
    #[must_use]
    pub const fn max_allowed_packet(&self) -> Option<u64> {
        self.max_allowed_packet
    }

    /// The verified connection and the store's clock, for the store to keep. A store that reads
    /// no time drops the clock (`let (db, _clock) = proof.into_parts();`); one that does keeps
    /// it and reads it only through [`Clock::now`] after a
    /// lock, never through a clock parameter of its methods.
    #[must_use]
    pub fn into_parts(self) -> (sea_orm::DatabaseConnection, Clock) {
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
/// let tokens = VerificationTokenStore::connect_with(&ready, token_keys)?;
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

    /// The smallest `MySQL` `max_allowed_packet`, in bytes, that fits the store's largest
    /// statement that cannot be split. [`Self::connect_with`] refuses a smaller one, so the
    /// statement does not fail at run time. No minimum by default.
    const MIN_ALLOWED_PACKET: u64 = 0;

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
    /// set lacks, or a `max_allowed_packet` below [`Self::MIN_ALLOWED_PACKET`].
    fn connect_with(ready: &ForgeReady, config: Self::Config) -> Result<Self, StoreNotReady> {
        let unverified = ready.unverified(&Self::tables());
        let packet_too_small = ready
            .max_allowed_packet
            .filter(|bytes| *bytes < Self::MIN_ALLOWED_PACKET)
            .map(|max_allowed_packet| PacketTooSmall {
                max_allowed_packet,
                minimum: Self::MIN_ALLOWED_PACKET,
            });
        if unverified.is_empty() && packet_too_small.is_none() {
            Ok(Self::assemble(Verified::new(ready), config))
        } else {
            Err(StoreNotReady {
                store: std::any::type_name::<Self>(),
                domain: Self::DOMAIN.clone(),
                unverified,
                packet_too_small,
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

/// A `MySQL` server whose `max_allowed_packet` is below a store's
/// [`ForgeStore::MIN_ALLOWED_PACKET`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PacketTooSmall {
    /// The server's setting, in bytes.
    pub max_allowed_packet: u64,
    /// The store's minimum, in bytes.
    pub minimum: u64,
}

/// A store cannot work on the verified set it was connected from: its tables were not part of it
/// (the domain that owns them was not verified; for products, its migrations were not extended),
/// or the `MySQL` server accepts only smaller statements than the store needs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreNotReady {
    store: &'static str,
    domain: ReverseDns,
    unverified: Vec<SchemaGap>,
    packet_too_small: Option<PacketTooSmall>,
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

    /// The `MySQL` packet limit that is too small for the store.
    #[must_use]
    pub const fn packet_too_small(&self) -> Option<PacketTooSmall> {
        self.packet_too_small
    }
}

impl std::fmt::Display for StoreNotReady {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "store {} (domain `{}`) requires ",
            self.store, self.domain
        )?;
        if let Some(packet) = self.packet_too_small {
            write!(
                formatter,
                "a MySQL max_allowed_packet of at least {} bytes, and the server has {}",
                packet.minimum, packet.max_allowed_packet
            )?;
            if self.unverified.is_empty() {
                return Ok(());
            }
            formatter.write_str("; it also requires ")?;
        }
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

/// What of the verified set cannot store all of UTF-8.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Utf8Gap {
    /// A `MySQL` column whose character set is not `utf8mb4` (often inherited from a database
    /// created with another default).
    Column {
        /// The table.
        table: &'static str,
        /// The column.
        column: &'static str,
        /// Its character set, as the catalog names it.
        charset: String,
        /// The statement that converts this column alone. `CONVERT TO CHARACTER SET` would also
        /// change the collation of the table's byte-exact keys.
        fix: String,
    },
    /// The `MySQL` session's character set is not `utf8mb4` (a `charset` parameter in the URL):
    /// the server refuses or alters other text on its way in.
    Session {
        /// `character_set_client`.
        charset: String,
    },
    /// The `PostgreSQL` database's encoding is not `UTF8`.
    Database {
        /// The encoding, as `server_encoding` names it.
        encoding: String,
    },
}

impl std::fmt::Display for Utf8Gap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Column {
                table,
                column,
                charset,
                fix,
            } => write!(
                formatter,
                "column {table}.{column} uses character set {charset} (convert this column, not the whole table: {fix})"
            ),
            Self::Session { charset } => write!(
                formatter,
                "the connection uses character set {charset} (remove `charset` from the database URL, or set it to utf8mb4)"
            ),
            Self::Database { encoding } => write!(
                formatter,
                "the database encoding is {encoding} (Forge needs a database created with ENCODING 'UTF8')"
            ),
        }
    }
}

/// The verified set cannot store all of UTF-8, so a value a product writes could be refused or
/// changed by the database: every column or the database setting at fault, in check order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotUtf8 {
    gaps: Vec<Utf8Gap>,
}

impl NotUtf8 {
    /// The gaps, in check order; never empty.
    #[must_use]
    pub fn gaps(&self) -> &[Utf8Gap] {
        &self.gaps
    }
}

impl std::fmt::Display for NotUtf8 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the database cannot store all of UTF-8: ")?;
        for (index, gap) in self.gaps.iter().enumerate() {
            if index > 0 {
                formatter.write_str("; ")?;
            }
            write!(formatter, "{gap}")?;
        }
        Ok(())
    }
}

impl std::error::Error for NotUtf8 {}

/// Why [`verify`] produced no [`ForgeReady`].
#[derive(Debug, thiserror::Error)]
pub enum SchemaCheckError {
    /// Tables or columns are missing; the Forge migrations have not run.
    #[error(transparent)]
    SchemaOutdated(#[from] SchemaOutdated),
    /// The schema is complete, but a column or the database cannot store all of UTF-8 (#457).
    /// The operator converts it; Forge does not.
    #[error(transparent)]
    NotUtf8(#[from] NotUtf8),
    /// The catalog query failed. The message stays generic; the driver error is the source.
    #[error("the Forge schema check could not read the database catalog")]
    Catalog(#[source] crate::DbError),
}

/// Checks every table of `tables`, with every column, on `db` and returns the proof for `db`,
/// carrying `clock`, the process's [`Clock`], for every store built from it. This is the only way
/// to build a [`ForgeReady`], and the proof is always for the pool that was checked.
///
/// Specs of one table are merged, and every table is read by one catalog query (#449), so the
/// proof comes from one catalog observation. Tables resolve exactly as the stores' unqualified SQL
/// resolves them. The check runs on one pooled session and stands for the whole pool, so every
/// session must resolve unqualified table names alike: configure a `PostgreSQL` search path or a
/// `MySQL` database for
/// the pool (connection URL or options), never with `SET` / `USE` on one session.
///
/// # Errors
///
/// [`SchemaCheckError::SchemaOutdated`] listing every missing table and column, in the order the
/// tables first appear in `tables`; [`SchemaCheckError::NotUtf8`] when the schema is complete but
/// a text column (`MySQL`: its character set is not `utf8mb4`) or the database (`PostgreSQL`: its
/// encoding is not `UTF8`) cannot store all of UTF-8; or [`SchemaCheckError::Catalog`] when a
/// catalog query fails.
pub async fn verify(
    db: &sea_orm::DatabaseConnection,
    tables: Vec<TableSpec>,
    clock: Clock,
) -> Result<ForgeReady, SchemaCheckError> {
    let span = aster_forge_logging::span!(DEBUG, "schema_verify", tables = tables.len());
    check(db, tables, clock).instrument(span).await
}

/// [`verify`], inside its span.
async fn check(
    db: &sea_orm::DatabaseConnection,
    tables: Vec<TableSpec>,
    clock: Clock,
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
    let catalog::Inspection {
        gaps,
        not_utf8,
        max_allowed_packet,
    } = catalog::inspect(db, &merged)
        .await
        .map_err(SchemaCheckError::Catalog)?;
    aster_forge_logging::debug!(
        tables = merged.len(),
        gaps = gaps.len(),
        not_utf8 = not_utf8.len(),
        "schema verified"
    );
    if !gaps.is_empty() {
        return Err(SchemaOutdated { gaps }.into());
    }
    if !not_utf8.is_empty() {
        return Err(NotUtf8 { gaps: not_utf8 }.into());
    }
    Ok(ForgeReady {
        db: db.clone(),
        tables: merged,
        clock,
        max_allowed_packet,
    })
}

/// The schema check for a runtime that runs no migrations: it verifies every table of the
/// required stores and returns the [`ForgeReady`] they are then connected from. Products that
/// run migrations get theirs from `aster_forge_db_migration::run_product_migrations`.
///
/// ```ignore
/// let ready = SchemaPreflight::new(&db, clock.clone())
///     .require::<MailOutboxStore>()
///     .require::<AuditLogStore>()
///     .run()
///     .await?;
/// let mail = MailOutboxStore::connect_with(&ready, instance)?;
/// let audit = AuditLogStore::connect_with(&ready, db_handles.clone())?;
/// ```
#[must_use = "the check runs in `run`"]
pub struct SchemaPreflight<'db> {
    db: &'db sea_orm::DatabaseConnection,
    clock: Clock,
    stores: Vec<RequiredStore>,
}

/// One store a [`SchemaPreflight`] checks.
struct RequiredStore {
    id: std::any::TypeId,
    name: &'static str,
    tables: Vec<TableSpec>,
}

impl<'db> SchemaPreflight<'db> {
    /// No store yet, on `db`; the [`ForgeReady`] it returns carries `clock`, the process's
    /// [`Clock`].
    pub const fn new(db: &'db sea_orm::DatabaseConnection, clock: Clock) -> Self {
        Self {
            db,
            clock,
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
        Ok(verify(self.db, tables, self.clock).await?)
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

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
