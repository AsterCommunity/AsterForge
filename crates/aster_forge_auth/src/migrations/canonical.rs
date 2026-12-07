//! [`CanonicalColumns`]: stored usernames and email addresses brought to their canonical form,
//! once, from a product migration.

use std::collections::BTreeMap;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::username::{Username, UsernamePolicy};
use aster_forge_validation::{ValidationError, ValidationErrorKind};
use sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Value};
use sea_orm_migration::prelude::{
    Alias, Expr, ExprTrait as _, LockType, Order, Query, SchemaManager,
};

mod catalog;
mod error;
mod mysql;
#[cfg(test)]
mod tests;

pub use error::{
    CanonicalCollision, CanonicalColumnsError, MysqlColumnProblem, StoredValue, UnparsableValue,
};

/// The longest name accepted: `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const NAME_MAX_LEN: usize = 63;

/// The canonical form of a column's values: the output of one of Forge's parsers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CanonicalForm {
    /// A username under the product's policy ([`UsernamePolicy::parse`]): trimmed, checked and
    /// ASCII-lowercased.
    Username(UsernamePolicy),
    /// An email address ([`NormalizedEmail::parse`]): trimmed, NFC-composed, ASCII-lowercased,
    /// the domain UTS46-mapped.
    Email,
}

impl CanonicalForm {
    /// The canonical form of `stored`, or why it has none.
    fn canonicalize(self, stored: &str) -> Result<String, ValidationError> {
        match self {
            Self::Username(policy) => policy.parse(stored).map(Username::into_string),
            Self::Email => NormalizedEmail::parse(stored).map(NormalizedEmail::into_string),
        }
    }
}

/// The product tables whose stored usernames and email addresses become canonical, in one call
/// from the product's migration. Every table that holds the same values belongs in the same call
/// (a table of claimed addresses with the users table): the call refuses before changing any of
/// them, so no table is left canonical while another still holds the old spellings.
///
/// ```ignore
/// // AsterDrive: the users table and the address claims (#791) together.
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     CanonicalColumns::new()
///         .table(
///             CanonicalTable::new("users", "id")
///                 .unique("username", CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16))
///                 .unique("email", CanonicalForm::Email)
///                 .unique("pending_email", CanonicalForm::Email),
///         )
///         .table(CanonicalTable::new("user_email_claims", "id").unique("email", CanonicalForm::Email))
///         .run(manager)
///         .await?;
///     Ok(())
/// }
/// ```
///
/// [`Self::run`] does, in order:
///
/// 1. Checks the names (plain identifiers, no table or column twice), that every table and
///    column exists, that every key is a single-column primary key or unique index (a key that
///    is not would make one rewrite touch several rows), and on `MySQL` that every column it must
///    alter is a `varchar` it can alter without losing a default or another attribute.
/// 2. Reads every row of every table and canonicalizes every non-`NULL` value with its column's
///    [`CanonicalForm`]. When a value does not parse, its canonical form is longer than the
///    column holds (in characters, `PostgreSQL` and `MySQL`; NFC can lengthen an address), or two
///    rows of a [`CanonicalTable::unique`] column share a canonical value, it refuses with
///    [`CanonicalColumnsError::Refused`], listing every such value with its table and row key, and
///    changes nothing. Nothing is renamed or fixed automatically: the operator corrects the listed
///    rows and starts again.
/// 3. On `MySQL`, makes every column that is not yet byte-exact `utf8mb4_0900_bin` (the type of
///    `aster_forge_db_migration::ddl::binary_key`: binary and `NO PAD`), keeping its length,
///    nullability, comment and indexes, in one `ALTER TABLE` per table: every column of a
///    `FULLTEXT` index must share one collation, so columns indexed together are listed together.
///    This DDL cannot be rolled back, so it runs only after step 2 found nothing to refuse, and
///    before the rewrite, so a rewritten value is never compared under the old case- and
///    accent-folding unique index. The catalog is checked first: a column already
///    `utf8mb4_0900_bin` is left alone. `PostgreSQL` (with its deterministic default collation)
///    and `SQLite` (`BINARY`) already compare bytes; columns declared with a case-insensitive
///    collation there are not changed.
/// 4. In one transaction that holds writers off every table (`LOCK TABLE ... IN SHARE ROW
///    EXCLUSIVE MODE` on `PostgreSQL`; `SELECT ... FOR UPDATE` of every row on `MySQL`, whose
///    gap locks hold inserts off under its default `REPEATABLE READ` only; `BEGIN IMMEDIATE` on
///    `SQLite`), reads and checks every table again, refusing as in step 2, and rewrites each row
///    whose stored value differs from its canonical one by key.
///
/// A refusal in step 4 on `MySQL` (a writer outside the stopped product changed a row between
/// steps 2 and 4) rewrites no row but keeps the collation step 3 changed; once the rows are fixed
/// a rerun completes the rewrite. Idempotent: a second run finds every value canonical and every
/// `MySQL` column byte-exact, and changes nothing. Irreversible: the original spelling is not
/// kept. Inside `run_product_migrations` the transaction of step 4 is a savepoint of the
/// migration's own transaction (`SQLite`, and `PostgreSQL` unless disabled).
///
/// [`Self::check`] performs steps 1 and 2 alone and changes nothing: the preflight a product runs
/// before the rest of an upgrade that changes the schema.
///
/// Order within the product's migrations: the migration that calls `run` comes after every
/// migration that changes the uniqueness of a listed column (dropping an index that different old
/// spellings of one canonical value would violate, or adding one), and a preflight calling
/// `check` comes before them all.
///
/// On `MySQL` the byte-exact collation also makes `LIKE` and `FULLTEXT` `MATCH` on these columns
/// case-sensitive: a product's search over them must canonicalize its query the same way (a
/// username search lowercases the query) or it stops finding mixed-case input.
///
/// The adoption release must stop every instance before the new one migrates: an older instance
/// would look canonical input up against the old values, and could store non-canonical values
/// meanwhile.
#[derive(Clone, Debug, Default)]
pub struct CanonicalColumns {
    tables: Vec<CanonicalTable>,
}

/// One table of a [`CanonicalColumns`] call: its rows identified by an integer key column that
/// is a single-column primary key or unique index (the products' `id`), and the columns whose
/// values become canonical.
#[derive(Clone, Debug)]
pub struct CanonicalTable {
    name: &'static str,
    key: &'static str,
    columns: Vec<CanonicalColumn>,
}

/// One configured column.
#[derive(Clone, Copy, Debug)]
struct CanonicalColumn {
    name: &'static str,
    form: CanonicalForm,
    unique: bool,
}

/// What [`CanonicalColumns::run`] changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CanonicalizeOutcome {
    /// Rows, across the tables, with at least one value rewritten to its canonical form.
    pub rewritten_rows: u64,
    /// `MySQL` columns this run made byte-exact; 0 on the other backends and on a rerun.
    pub columns_made_byte_exact: usize,
}

/// One row as read: its key and the configured columns' values, in configuration order.
#[derive(Clone, Debug, Eq, PartialEq)]
struct StoredRow {
    key: i64,
    values: Vec<Option<String>>,
}

/// The canonical values one row gets: (column, value) for every value that differs.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Rewrite {
    key: i64,
    values: Vec<(&'static str, String)>,
}

/// What the catalog says about one table: the most characters each configured column holds
/// (`None` where the backend does not enforce one, `SQLite`).
#[derive(Clone, Debug)]
struct TableShape {
    capacities: Vec<Option<u32>>,
}

impl CanonicalTable {
    /// The table `table`, its rows identified by the integer column `key`. Add the columns with
    /// [`Self::unique`] and [`Self::column`].
    #[must_use]
    pub const fn new(table: &'static str, key: &'static str) -> Self {
        Self {
            name: table,
            key,
            columns: Vec::new(),
        }
    }

    /// A column with a unique index (or that must be unique): besides parsing, no two rows may
    /// share a canonical value.
    #[must_use]
    pub fn unique(self, column: &'static str, form: CanonicalForm) -> Self {
        self.with(column, form, true)
    }

    /// A column whose values may repeat (a pending address several accounts may request): every
    /// value must parse, and equal canonical values are fine.
    #[must_use]
    pub fn column(self, column: &'static str, form: CanonicalForm) -> Self {
        self.with(column, form, false)
    }

    fn with(mut self, name: &'static str, form: CanonicalForm, unique: bool) -> Self {
        self.columns.push(CanonicalColumn { name, form, unique });
        self
    }

    fn column_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.columns.iter().map(|column| column.name)
    }

    /// Every row, ordered by key; with `lock`, `FOR UPDATE` (`MySQL`).
    async fn read_rows<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        lock: bool,
    ) -> Result<Vec<StoredRow>, CanonicalColumnsError> {
        let mut select = Query::select();
        if backend == DatabaseBackend::Postgres {
            // Any integer key decodes as i64 (sqlx's PostgreSQL decoding is exact).
            select.expr(Expr::col(Alias::new(self.key)).cast_as(Alias::new("BIGINT")));
        } else {
            select.column(Alias::new(self.key));
        }
        for column in self.column_names() {
            select.column(Alias::new(column));
        }
        select
            .from(Alias::new(self.name))
            .order_by(Alias::new(self.key), Order::Asc);
        if lock {
            select.lock(LockType::Update);
        }
        db.query_all_raw(backend.build(&select))
            .await?
            .iter()
            .map(|row| self.stored_row(row))
            .collect()
    }

    fn stored_row(&self, row: &QueryResult) -> Result<StoredRow, CanonicalColumnsError> {
        let key = row.try_get_by_index::<i64>(0)?;
        let values = (1..=self.columns.len())
            .map(|index| row.try_get_by_index::<Option<String>>(index))
            .collect::<Result<_, _>>()?;
        Ok(StoredRow { key, values })
    }

    /// Adds to `refusal` every value of `rows` that does not parse or fit `shape`, and every
    /// canonical value two rows of a unique column share; returns the rewrites the rows need.
    /// Pure, so the decision is tested without a database.
    fn plan(&self, shape: &TableShape, rows: &[StoredRow], refusal: &mut Refusal) -> Vec<Rewrite> {
        let mut rewrites: BTreeMap<i64, Vec<(&'static str, String)>> = BTreeMap::new();
        for (index, column) in self.columns.iter().enumerate() {
            let capacity = shape.capacities.get(index).copied().flatten();
            let mut holders: BTreeMap<String, Vec<StoredValue>> = BTreeMap::new();
            for row in rows {
                let Some(stored) = row.values.get(index).and_then(Option::as_deref) else {
                    continue;
                };
                let canonical = column.form.canonicalize(stored).and_then(|canonical| {
                    fits(&canonical, capacity, column.name).map(|()| canonical)
                });
                match canonical {
                    Ok(canonical) => {
                        if canonical != stored {
                            rewrites
                                .entry(row.key)
                                .or_default()
                                .push((column.name, canonical.clone()));
                        }
                        if column.unique {
                            holders.entry(canonical).or_default().push(StoredValue {
                                key: row.key,
                                stored: stored.to_owned(),
                            });
                        }
                    }
                    Err(problem) => refusal.unparsable.push(UnparsableValue {
                        table: self.name,
                        key: row.key,
                        column: column.name,
                        stored: stored.to_owned(),
                        problem,
                    }),
                }
            }
            refusal
                .collisions
                .extend(holders.into_iter().filter(|(_, rows)| rows.len() > 1).map(
                    |(canonical, rows)| CanonicalCollision {
                        table: self.name,
                        column: column.name,
                        canonical,
                        rows,
                    },
                ));
        }
        rewrites
            .into_iter()
            .map(|(key, values)| Rewrite { key, values })
            .collect()
    }

    async fn write<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        rewrite: &Rewrite,
    ) -> Result<(), CanonicalColumnsError> {
        let mut update = Query::update();
        update
            .table(Alias::new(self.name))
            .and_where(Expr::col(Alias::new(self.key)).eq(rewrite.key));
        for (column, value) in &rewrite.values {
            update.value(Alias::new(*column), Value::from(value.as_str()));
        }
        db.execute_raw(backend.build(&update)).await?;
        Ok(())
    }
}

/// `canonical` fits a column of `capacity` characters; the problem is a `TooLong` validation
/// error for the column (it holds no value).
fn fits(
    canonical: &str,
    capacity: Option<u32>,
    column: &'static str,
) -> Result<(), ValidationError> {
    match capacity {
        Some(capacity)
            if u32::try_from(canonical.chars().count()).map_or(true, |count| count > capacity) =>
        {
            Err(ValidationError::new(
                ValidationErrorKind::TooLong,
                column,
                format!("the canonical value is longer than the column's {capacity} characters"),
            ))
        }
        _ => Ok(()),
    }
}

/// Everything a check found to refuse, across the tables.
#[derive(Debug, Default)]
struct Refusal {
    unparsable: Vec<UnparsableValue>,
    collisions: Vec<CanonicalCollision>,
}

/// What the catalog confirmed about every table, in configuration order: its shape, and on
/// `MySQL` the columns not yet byte-exact (empty elsewhere).
struct Prepared {
    shapes: Vec<TableShape>,
    pending: Vec<Vec<mysql::PendingColumn>>,
}

impl CanonicalColumns {
    /// No table yet; add them with [`Self::table`].
    #[must_use]
    pub const fn new() -> Self {
        Self { tables: Vec::new() }
    }

    /// Adds a table.
    #[must_use]
    pub fn table(mut self, table: CanonicalTable) -> Self {
        self.tables.push(table);
        self
    }

    /// Checks, without changing anything, what [`Self::run`] checks before its first change:
    /// steps 1 and 2 of the type's description, the names, the catalog (every table and column
    /// exists, every key identifies one row, on `MySQL` every column that is not byte-exact yet is
    /// one `run` can alter) and every stored value (it parses and fits its column once canonical,
    /// and no two rows of a [`CanonicalTable::unique`] column share a canonical value). It runs no
    /// DDL and writes nothing, so a product calls it from a preflight migration that runs before
    /// the rest of its upgrade, which may change the schema in ways that cannot be undone on
    /// `MySQL`. Uniqueness comes from the [`CanonicalTable::unique`] and
    /// [`CanonicalTable::column`] declarations, never from the catalog: the preflight sees the
    /// schema as it is before the upgrade, where a column may still carry an index the upgrade
    /// drops. `run` performs this same check itself.
    ///
    /// ```ignore
    /// // The upgrade's first migration, before any of its DDL; the same builder as the
    /// // migration that later calls `run`.
    /// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    ///     canonical_logins().check(manager).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// The rows are read without locks: the check proves the stored values at that moment, and
    /// `run` checks again under its locks.
    ///
    /// # Errors
    ///
    /// As [`Self::run`], except that nothing follows a change: every error leaves the database as
    /// it was.
    pub async fn check(&self, manager: &SchemaManager<'_>) -> Result<(), CanonicalColumnsError> {
        let prepared = self.prepare(manager).await?;
        self.check_rows(manager, &prepared.shapes).await.map(|_| ())
    }

    /// Canonicalizes the configured columns as the type describes.
    ///
    /// # Errors
    ///
    /// [`CanonicalColumnsError::InvalidName`], [`CanonicalColumnsError::NoColumns`],
    /// [`CanonicalColumnsError::DuplicateTable`] and [`CanonicalColumnsError::DuplicateColumn`]
    /// before any database access; [`CanonicalColumnsError::TableMissing`],
    /// [`CanonicalColumnsError::ColumnMissing`], [`CanonicalColumnsError::KeyNotUnique`] and
    /// [`CanonicalColumnsError::UnsupportedMysqlColumn`] from the catalog;
    /// [`CanonicalColumnsError::Refused`] listing every value that does not parse, does not fit
    /// or collides; [`CanonicalColumnsError::Database`] when a statement fails. Only a refusal in
    /// step 4 on `MySQL` or a failed statement after step 3 can follow a collation change; no
    /// error follows a row rewrite, and a rerun completes the work.
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<CanonicalizeOutcome, CanonicalColumnsError> {
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        let Prepared { shapes, pending } = self.prepare(manager).await?;

        let mut columns_made_byte_exact = 0;
        if pending.iter().any(|columns| !columns.is_empty()) {
            // Refuse before the DDL, which MySQL cannot roll back: the same check as `check`.
            self.check_rows(manager, &shapes).await?;
            for (table, columns) in self.tables.iter().zip(&pending) {
                if !columns.is_empty() {
                    mysql::make_byte_exact(manager, table.name, columns).await?;
                    columns_made_byte_exact += columns.len();
                }
            }
        }

        let rewritten_rows = with_transaction(db, async |txn| {
            if backend == DatabaseBackend::Postgres {
                for table in &self.tables {
                    txn.execute_sql(&format!(
                        "LOCK TABLE \"{}\" IN SHARE ROW EXCLUSIVE MODE",
                        table.name
                    ))
                    .await?;
                }
            }
            let mut rows = Vec::with_capacity(self.tables.len());
            for table in &self.tables {
                rows.push(
                    table
                        .read_rows(txn, backend, backend == DatabaseBackend::MySql)
                        .await?,
                );
            }
            aster_forge_db::pause_point!("canonical_columns.locked");
            let rewrites = self.plan(&shapes, &rows)?;
            let mut rewritten = 0_u64;
            for (table, rewrites) in self.tables.iter().zip(&rewrites) {
                for rewrite in rewrites {
                    table.write(txn, backend, rewrite).await?;
                    rewritten += 1;
                }
            }
            Ok::<_, CanonicalColumnsError>(rewritten)
        })
        .await?;

        let outcome = CanonicalizeOutcome {
            rewritten_rows,
            columns_made_byte_exact,
        };
        let tables = self.tables.len();
        if rewritten_rows == 0 && columns_made_byte_exact == 0 {
            aster_forge_logging::debug!(tables, "stored values already canonical");
        } else {
            aster_forge_logging::info!(
                tables,
                rewritten_rows,
                columns_made_byte_exact,
                "stored values canonicalized"
            );
        }
        Ok(outcome)
    }

    /// Step 1 of the type's description: the names, then the catalog of every table.
    async fn prepare(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<Prepared, CanonicalColumnsError> {
        self.check_names()?;
        let db = manager.get_connection();
        let mut shapes = Vec::with_capacity(self.tables.len());
        for table in &self.tables {
            shapes.push(catalog::inspect(manager, table).await?);
        }
        let mut pending = Vec::with_capacity(self.tables.len());
        if manager.get_database_backend() == DatabaseBackend::MySql {
            for table in &self.tables {
                pending.push(
                    mysql::columns_to_alter(db, table.name, table.column_names().collect()).await?,
                );
            }
        }
        Ok(Prepared { shapes, pending })
    }

    /// Step 2 of the type's description: every row of every table, read without locks, and the
    /// refusal or the rewrites they need. The one check `check` and `run` share before any change.
    async fn check_rows(
        &self,
        manager: &SchemaManager<'_>,
        shapes: &[TableShape],
    ) -> Result<Vec<Vec<Rewrite>>, CanonicalColumnsError> {
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        let mut rows = Vec::with_capacity(self.tables.len());
        for table in &self.tables {
            rows.push(table.read_rows(db, backend, false).await?);
        }
        self.plan(shapes, &rows)
    }

    /// Refuses names that are not plain identifiers, no columns, a table named twice, and a
    /// column named twice in its table or named like its key (all compared without ASCII case, as
    /// `MySQL` and `SQLite` compare them).
    fn check_names(&self) -> Result<(), CanonicalColumnsError> {
        if self.tables.is_empty() {
            return Err(CanonicalColumnsError::NoColumns);
        }
        for (index, table) in self.tables.iter().enumerate() {
            for name in [table.name, table.key]
                .into_iter()
                .chain(table.column_names())
            {
                if !is_plain_identifier(name) {
                    return Err(CanonicalColumnsError::InvalidName { name });
                }
            }
            if table.columns.is_empty() {
                return Err(CanonicalColumnsError::NoColumns);
            }
            if self
                .tables
                .get(..index)
                .unwrap_or_default()
                .iter()
                .any(|earlier| earlier.name.eq_ignore_ascii_case(table.name))
            {
                return Err(CanonicalColumnsError::DuplicateTable { table: table.name });
            }
            for (position, column) in table.columns.iter().enumerate() {
                let mut earlier = std::iter::once(table.key).chain(
                    table
                        .columns
                        .get(..position)
                        .unwrap_or_default()
                        .iter()
                        .map(|earlier| earlier.name),
                );
                if earlier.any(|name| name.eq_ignore_ascii_case(column.name)) {
                    return Err(CanonicalColumnsError::DuplicateColumn {
                        table: table.name,
                        column: column.name,
                    });
                }
            }
        }
        Ok(())
    }

    /// The rewrites of every table, or the refusal listing every offender of every table.
    fn plan(
        &self,
        shapes: &[TableShape],
        rows: &[Vec<StoredRow>],
    ) -> Result<Vec<Vec<Rewrite>>, CanonicalColumnsError> {
        let mut refusal = Refusal::default();
        let rewrites = self
            .tables
            .iter()
            .zip(shapes)
            .zip(rows)
            .map(|((table, shape), rows)| table.plan(shape, rows, &mut refusal))
            .collect();
        if refusal.unparsable.is_empty() && refusal.collisions.is_empty() {
            Ok(rewrites)
        } else {
            Err(CanonicalColumnsError::Refused {
                unparsable: refusal.unparsable,
                collisions: refusal.collisions,
            })
        }
    }
}

/// ASCII letters, digits and underscores, not starting with a digit, 1 to 63 bytes: a name every
/// backend accepts quoted or not, which nothing can break out of.
fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= NAME_MAX_LEN
        && bytes.first().is_some_and(|first| !first.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}
