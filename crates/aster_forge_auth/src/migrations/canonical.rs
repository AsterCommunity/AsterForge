//! [`CanonicalColumns`]: stored usernames and email addresses brought to their canonical form,
//! once, from a product migration.

use std::collections::BTreeMap;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use aster_forge_validation::ValidationError;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::username::{Username, UsernamePolicy};
use sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Value};
use sea_orm_migration::prelude::{
    Alias, Expr, ExprTrait as _, LockType, Order, Query, SchemaManager,
};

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

/// The columns of one product table whose stored values become canonical, in one call from the
/// product's migration:
///
/// ```ignore
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     CanonicalColumns::new("users", "id")
///         .unique("username", CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16))
///         .unique("email", CanonicalForm::Email)
///         .run(manager)
///         .await?;
///     Ok(())
/// }
/// ```
///
/// [`Self::run`] does, in order:
///
/// 1. Checks the names (plain identifiers, no column twice), that the table and every column
///    exist, and on `MySQL` that every column it must alter is a `varchar` it can alter without
///    losing a default or another attribute.
/// 2. Reads every row and canonicalizes every non-`NULL` value with its column's
///    [`CanonicalForm`]. When a value does not parse, or two rows of a [`Self::unique`] column
///    share a canonical value, it refuses with [`CanonicalColumnsError::Refused`], listing every
///    such value with its row key, and changes nothing. Nothing is renamed or fixed
///    automatically: the operator corrects the listed rows and starts again.
/// 3. On `MySQL`, makes every column that is not yet byte-exact `utf8mb4_0900_bin` (the type of
///    `aster_forge_db_migration::ddl::binary_key`: binary and `NO PAD`), keeping its length,
///    nullability, comment and indexes, in one `ALTER TABLE`: every column of a `FULLTEXT` index
///    must share one collation, so columns indexed together are listed together. This DDL cannot
///    be rolled back, so it runs only after step 2 found nothing to refuse, and before the rewrite,
///    so a rewritten value is never compared under the old case- and accent-folding unique index.
///    The catalog is checked first: a column already `utf8mb4_0900_bin` is left alone.
///    `PostgreSQL` (with its deterministic default collation) and `SQLite` (`BINARY`) already
///    compare bytes; columns declared with a case-insensitive collation there are not changed.
/// 4. In one transaction that holds writers off (`LOCK TABLE ... IN SHARE ROW EXCLUSIVE MODE` on
///    `PostgreSQL`, `SELECT ... FOR UPDATE` of every row on `MySQL`, `BEGIN IMMEDIATE` on
///    `SQLite`), reads and checks the rows again, refusing as in step 2, and rewrites each row
///    whose stored value differs from its canonical one by key.
///
/// Idempotent: a second run finds every value canonical and every `MySQL` column byte-exact, and
/// changes nothing. Irreversible: the original spelling is not kept. Inside
/// `run_product_migrations` the transaction of step 4 is a savepoint of the migration's own
/// transaction (`SQLite`, and `PostgreSQL` unless disabled).
///
/// The key is a single integer column (the products' `id`). The adoption release must stop every
/// instance before the new one migrates: an older instance would look canonical input up against
/// the old values, and could store non-canonical values meanwhile.
#[derive(Clone, Debug)]
pub struct CanonicalColumns {
    table: &'static str,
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
    /// Rows with at least one value rewritten to its canonical form.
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

impl CanonicalColumns {
    /// The columns of `table` to canonicalize, its rows identified by the integer column `key`.
    /// Add the columns with [`Self::unique`] and [`Self::column`].
    #[must_use]
    pub const fn new(table: &'static str, key: &'static str) -> Self {
        Self {
            table,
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

    /// A column whose values may repeat (a pending address several rows can hold): every value
    /// must parse, and equal canonical values are fine.
    #[must_use]
    pub fn column(self, column: &'static str, form: CanonicalForm) -> Self {
        self.with(column, form, false)
    }

    fn with(mut self, name: &'static str, form: CanonicalForm, unique: bool) -> Self {
        self.columns.push(CanonicalColumn { name, form, unique });
        self
    }

    /// Canonicalizes the configured columns as the type describes.
    ///
    /// # Errors
    ///
    /// [`CanonicalColumnsError::InvalidName`], [`CanonicalColumnsError::NoColumns`] and
    /// [`CanonicalColumnsError::DuplicateColumn`] before any database access;
    /// [`CanonicalColumnsError::TableMissing`], [`CanonicalColumnsError::ColumnMissing`] and
    /// [`CanonicalColumnsError::UnsupportedMysqlColumn`] from the catalog;
    /// [`CanonicalColumnsError::Refused`] listing every value that does not parse or collides;
    /// [`CanonicalColumnsError::Database`] when a statement fails. Every error but the last
    /// leaves the table unchanged; after a failed statement a rerun completes the work.
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<CanonicalizeOutcome, CanonicalColumnsError> {
        self.check_names()?;
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        self.check_columns_exist(manager).await?;

        let mut columns_made_byte_exact = 0;
        if backend == DatabaseBackend::MySql {
            let pending =
                mysql::columns_to_alter(db, self.table, self.column_names().collect()).await?;
            if !pending.is_empty() {
                // Refuse before the DDL, which MySQL cannot roll back.
                self.plan(self.read_rows(db, backend, false).await?)?;
                mysql::make_byte_exact(manager, self.table, &pending).await?;
                columns_made_byte_exact = pending.len();
            }
        }

        let rewritten_rows = with_transaction(db, async |txn| {
            if backend == DatabaseBackend::Postgres {
                txn.execute_sql(&format!(
                    "LOCK TABLE \"{}\" IN SHARE ROW EXCLUSIVE MODE",
                    self.table
                ))
                .await?;
            }
            let rows = self
                .read_rows(txn, backend, backend == DatabaseBackend::MySql)
                .await?;
            aster_forge_db::pause_point!("canonical_columns.locked");
            let rewrites = self.plan(rows)?;
            for rewrite in &rewrites {
                self.write(txn, backend, rewrite).await?;
            }
            Ok::<_, CanonicalColumnsError>(u64::try_from(rewrites.len()).unwrap_or(u64::MAX))
        })
        .await?;

        let outcome = CanonicalizeOutcome {
            rewritten_rows,
            columns_made_byte_exact,
        };
        if rewritten_rows == 0 && columns_made_byte_exact == 0 {
            aster_forge_logging::debug!(table = self.table, "stored values already canonical");
        } else {
            aster_forge_logging::info!(
                table = self.table,
                rewritten_rows,
                columns_made_byte_exact,
                "stored values canonicalized"
            );
        }
        Ok(outcome)
    }

    fn column_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.columns.iter().map(|column| column.name)
    }

    /// Refuses names that are not plain identifiers, no columns, and a column named twice or
    /// named like the key (compared without ASCII case, as `MySQL` and `SQLite` compare them).
    fn check_names(&self) -> Result<(), CanonicalColumnsError> {
        for name in [self.table, self.key]
            .into_iter()
            .chain(self.column_names())
        {
            if !is_plain_identifier(name) {
                return Err(CanonicalColumnsError::InvalidName { name });
            }
        }
        if self.columns.is_empty() {
            return Err(CanonicalColumnsError::NoColumns);
        }
        for (index, column) in self.columns.iter().enumerate() {
            let earlier = std::iter::once(self.key).chain(
                self.columns
                    .get(..index)
                    .unwrap_or_default()
                    .iter()
                    .map(|earlier| earlier.name),
            );
            if earlier
                .into_iter()
                .any(|name| name.eq_ignore_ascii_case(column.name))
            {
                return Err(CanonicalColumnsError::DuplicateColumn {
                    column: column.name,
                });
            }
        }
        Ok(())
    }

    async fn check_columns_exist(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<(), CanonicalColumnsError> {
        if !manager.has_table(self.table).await? {
            return Err(CanonicalColumnsError::TableMissing { table: self.table });
        }
        for column in std::iter::once(self.key).chain(self.column_names()) {
            if !manager.has_column(self.table, column).await? {
                return Err(CanonicalColumnsError::ColumnMissing {
                    table: self.table,
                    column,
                });
            }
        }
        Ok(())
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
            .from(Alias::new(self.table))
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

    /// The rewrites `rows` need, or the refusal listing every value that does not parse and
    /// every canonical value two rows of a unique column share. Pure, so the decision is tested
    /// without a database.
    fn plan(&self, rows: Vec<StoredRow>) -> Result<Vec<Rewrite>, CanonicalColumnsError> {
        let mut unparsable = Vec::new();
        let mut collisions = Vec::new();
        let mut rewrites: BTreeMap<i64, Vec<(&'static str, String)>> = BTreeMap::new();
        for (index, column) in self.columns.iter().enumerate() {
            let mut holders: BTreeMap<String, Vec<StoredValue>> = BTreeMap::new();
            for row in &rows {
                let Some(stored) = row.values.get(index).and_then(Option::as_deref) else {
                    continue;
                };
                match column.form.canonicalize(stored) {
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
                    Err(problem) => unparsable.push(UnparsableValue {
                        key: row.key,
                        column: column.name,
                        stored: stored.to_owned(),
                        problem,
                    }),
                }
            }
            collisions.extend(holders.into_iter().filter(|(_, rows)| rows.len() > 1).map(
                |(canonical, rows)| CanonicalCollision {
                    column: column.name,
                    canonical,
                    rows,
                },
            ));
        }
        if !unparsable.is_empty() || !collisions.is_empty() {
            return Err(CanonicalColumnsError::Refused {
                table: self.table,
                unparsable,
                collisions,
            });
        }
        Ok(rewrites
            .into_iter()
            .map(|(key, values)| Rewrite { key, values })
            .collect())
    }

    async fn write<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        rewrite: &Rewrite,
    ) -> Result<(), CanonicalColumnsError> {
        let mut update = Query::update();
        update
            .table(Alias::new(self.table))
            .and_where(Expr::col(Alias::new(self.key)).eq(rewrite.key));
        for (column, value) in &rewrite.values {
            update.value(Alias::new(*column), Value::from(value.as_str()));
        }
        db.execute_raw(backend.build(&update)).await?;
        Ok(())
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
