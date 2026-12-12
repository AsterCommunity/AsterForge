//! The legacy users table after the copy: the moved columns dropped, `id` a key to the account
//! table with no counter of its own, renamed to [`ACCOUNT_PROFILES_TABLE`]. Every step is judged
//! from the catalog, so a run interrupted between statements (on `MySQL`, where each DDL statement
//! commits) continues where it stopped.

use aster_forge_db::ExecuteSql as _;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::prelude::SchemaManager;

use super::error::AccountImportError;
use super::{AccountImport, PublicIdSource, sequence};
use crate::{ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE};

mod mysql;
mod postgres;
mod sqlite;

/// The legacy columns the account table took over, dropped when present (the public id column,
/// when the product keeps one, too). `created_at` and `updated_at` stay: the profile row keeps
/// its own times.
const MOVED: [&str; 8] = [
    "username",
    "email",
    super::source::PASSWORD_HASH,
    "status",
    "must_change_password",
    "session_version",
    "email_verified_at",
    "pending_email",
];

/// The key from the profile's `id` to the account's.
const ACCOUNT_KEY: &str = "fk_account_profiles_account";

/// The most account ids [`AccountImportError::MissingAccounts`] lists.
const MISSING_LISTED: u64 = 100;

/// What [`AccountImport::reshape`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReshapeOutcome {
    /// The legacy table is the profile table now (or became it in this run, after an
    /// interrupted one).
    Reshaped,
    /// The profile table already exists and the legacy one is gone: nothing to do.
    AlreadyReshaped,
}

/// The work left on the legacy table, read from the catalog.
pub(super) struct Pending {
    /// The legacy table.
    users: &'static str,
    /// The moved columns still present. Empty once they are dropped, together with the key added.
    moved: Vec<&'static str>,
}

impl AccountImport {
    /// Turns the legacy users table into the product's profile table, after [`Self::run`]
    /// copied it, in the same adoption migration:
    ///
    /// 1. drops the moved columns (`username`, `email`, `password_hash`, `status`,
    ///    `must_change_password`, `session_version`, `email_verified_at`, `pending_email`, and
    ///    the public id column) and adds the key from `id` to the account table's `id`,
    ///    `ON DELETE RESTRICT`, in one statement: until `password_hash` is gone the legacy table
    ///    is the truth, and [`Self::run`] copies it again;
    /// 2. removes `id`'s own counter (the `PostgreSQL` identity, sequence or other default,
    ///    `MySQL`'s `AUTO_INCREMENT`, `SQLite`'s `AUTOINCREMENT`): a profile's id is its
    ///    account's. On `SQLite` an `INTEGER PRIMARY KEY` is the rowid, which `SQLite` still
    ///    assigns to an insert without an id; the key to the account table refuses any such row
    ///    that names no account;
    /// 3. renames the table to [`ACCOUNT_PROFILES_TABLE`]; the product's keys to it follow.
    ///
    /// The product moves its own profile columns into the legacy table before calling this (add
    /// them, nullable, and fill them), and drops its old profile table after. `PostgreSQL` runs
    /// all three steps in one transaction. `MySQL` commits each; a rerun continues from the
    /// catalog. `SQLite` rebuilds the table inside one transaction, with `legacy_alter_table` off
    /// so the rename updates the keys of the product's other tables; it needs foreign key
    /// enforcement off, as `run_product_migrations` runs product migrations.
    ///
    /// ```ignore
    /// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    ///     legacy_users().run(manager).await?;
    ///     move_profile_columns(manager).await?;          // the product's own
    ///     legacy_users().reshape(manager).await?;
    ///     drop_old_profiles(manager).await?;             // the product's own
    ///     identities().run(manager).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// [`AccountImportError::InvalidName`] before any database access;
    /// [`AccountImportError::TableMissing`] without either table,
    /// [`AccountImportError::ProfilesTableExists`] with both, and
    /// [`AccountImportError::TargetMissing`] without the account table;
    /// [`AccountImportError::MissingAccounts`] when a legacy id has no account (the copy did not
    /// run); [`AccountImportError::SequenceInUse`] on `PostgreSQL` when another column's default
    /// draws from `id`'s sequence; [`AccountImportError::ForeignKeysOn`] and
    /// [`AccountImportError::TriggersOnUsers`] on `SQLite`;
    /// [`AccountImportError::ReshapeUnsupported`] on `SQLite` and `MySQL`; [`AccountImportError::Database`] when
    /// a statement fails. Nothing changed after a refusal.
    pub async fn reshape(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<ReshapeOutcome, AccountImportError> {
        self.check_names()
            .map_err(|name| AccountImportError::InvalidName { name })?;
        let users = self.users;
        match (
            manager.has_table(users).await?,
            manager.has_table(ACCOUNT_PROFILES_TABLE).await?,
        ) {
            (false, true) => return Ok(ReshapeOutcome::AlreadyReshaped),
            (false, false) => return Err(AccountImportError::TableMissing { table: users }),
            (true, true) => {
                return Err(AccountImportError::ProfilesTableExists {
                    users,
                    profiles: ACCOUNT_PROFILES_TABLE,
                });
            }
            (true, false) => {}
        }
        if !manager.has_table(ACCOUNTS_TABLE).await? {
            return Err(AccountImportError::TargetMissing);
        }
        let db = manager.get_connection();
        refuse_missing_accounts(db, users).await?;
        let mut moved = Vec::new();
        for column in MOVED.into_iter().chain(self.public_id_column()) {
            if manager.has_column(users, column).await? {
                moved.push(column);
            }
        }
        let pending = Pending { users, moved };
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend \
                      sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
        )]
        match db.get_database_backend() {
            DatabaseBackend::Postgres => postgres::reshape(db, &pending).await?,
            DatabaseBackend::MySql => mysql::reshape(db, &pending).await?,
            _ => sqlite::reshape(db, &pending).await?,
        }
        aster_forge_logging::info!(
            table = users,
            profiles = ACCOUNT_PROFILES_TABLE,
            "legacy users reshaped into the profile table"
        );
        Ok(ReshapeOutcome::Reshaped)
    }

    /// The legacy public id column, when the product keeps one.
    const fn public_id_column(&self) -> Option<&'static str> {
        match self.public_id {
            PublicIdSource::Generate => None,
            PublicIdSource::Column(column) => Some(column),
        }
    }
}

/// Refuses legacy rows without an account: the key to the account table would refuse them.
async fn refuse_missing_accounts(
    conn: &impl ConnectionTrait,
    users: &'static str,
) -> Result<(), AccountImportError> {
    let backend = conn.get_database_backend();
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            format!(
                "SELECT u.id FROM {users} u WHERE NOT EXISTS \
                 (SELECT 1 FROM {accounts} a WHERE a.id = u.id) ORDER BY u.id LIMIT {MISSING_LISTED}",
                users = sequence::quoted(backend, users),
                accounts = sequence::quoted(backend, ACCOUNTS_TABLE),
            ),
        ))
        .await?;
    let ids = rows
        .iter()
        .map(|row| row.try_get_by_index::<i64>(0))
        .collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() {
        Ok(())
    } else {
        Err(AccountImportError::MissingAccounts { table: users, ids })
    }
}

/// `DROP COLUMN` for each moved column, comma-separated, for one `ALTER TABLE`.
fn drop_columns(backend: DatabaseBackend, moved: &[&'static str]) -> String {
    moved
        .iter()
        .map(|column| format!("DROP COLUMN {}", sequence::quoted(backend, column)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The key from `id` to the account table, as an `ALTER TABLE` clause.
fn add_account_key(backend: DatabaseBackend) -> String {
    format!(
        "ADD CONSTRAINT {key} FOREIGN KEY ({id}) REFERENCES {accounts} ({id}) ON DELETE RESTRICT",
        key = sequence::quoted(backend, ACCOUNT_KEY),
        id = sequence::quoted(backend, "id"),
        accounts = sequence::quoted(backend, ACCOUNTS_TABLE),
    )
}

/// Runs `sql` on `conn`.
async fn execute(conn: &impl ConnectionTrait, sql: &str) -> Result<(), AccountImportError> {
    conn.execute_sql(sql).await?;
    Ok(())
}
