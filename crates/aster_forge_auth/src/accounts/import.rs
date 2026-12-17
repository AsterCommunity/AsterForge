//! Moving a product's legacy users into the account table (features `accounts` and
//! `migrations`): [`AccountImport`], its preflight report and its fixes.

use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{PreflightConnection, is_plain_identifier};
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm_migration::prelude::SchemaManager;

use crate::accounts::{first_account, rows};

mod error;
mod fix;
mod judge;
mod references;
mod report;
mod reshape;
mod sequence;
mod source;

pub use error::{AccountFixError, AccountImportError};
pub(in crate::accounts) use judge::ImportedAccount;
pub use report::{
    AccountFix, AccountImportCheck, CredentialCount, ImportField, ImportProblem, ImportRefusal,
    ImportRefusals, ImportReport, UnverifiedAccount,
};
pub use reshape::ReshapeOutcome;

/// Where an imported account's public id comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicIdSource {
    /// A new one per account: the product had none (`AsterDrive`).
    Generate,
    /// The legacy column of that name, a version 4 UUID in 32 lowercase hexadecimal digits
    /// (`AsterYggdrasil`'s `public_uuid`); anything else is refused.
    Column(&'static str),
}

/// A product table with a column naming the legacy account.
#[derive(Clone, Copy, Debug)]
struct AccountTable {
    label: &'static str,
    table: &'static str,
    column: &'static str,
}

/// What [`AccountImport::run`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountImportOutcome {
    /// The account table holds every legacy row now.
    Copied {
        /// The rows copied.
        accounts: u64,
        /// The id the next new account gets.
        next_id: i64,
    },
    /// The legacy table is gone or has no `password_hash`: it was moved, the account table is the
    /// truth, and nothing was done.
    AlreadyMoved,
}

/// A product's legacy users table (`users`) copied into `aster_forge_auth_accounts`, ids kept.
///
/// While the legacy table still has `password_hash` and nothing references an account, it is the
/// truth: every [`Self::run`] empties the account table and copies all of it again. Once a later
/// step ran (an import of a table that references accounts, or the reshape, which drops the moved
/// columns), the account table is the truth: `run` refuses while another table references accounts
/// ([`AccountImportError::Referenced`]) and does nothing once the table was moved
/// ([`AccountImportOutcome::AlreadyMoved`]).
///
/// **Order.** The account import is its own recorded product migration, the first of the
/// adoption; each import of a table that references accounts (external identities, second
/// factors) and the reshape of the legacy table follow, each in its own recorded migration. On
/// `MySQL` every DDL statement commits, so a crash inside one migration leaves the earlier ones
/// recorded; the next start continues with the first migration not recorded. An old version
/// refuses to start once a migration it does not know is recorded.
///
/// Each legacy row becomes an account:
///
/// | Column | Rule |
/// |---|---|
/// | `id` | copied; new accounts continue after the legacy table's highest id ever handed out |
/// | `public_id` | [`PublicIdSource`] |
/// | `username` | parsed with the product's policy, stored canonical; unparsable or taken refused |
/// | `email` | parsed as an address, stored canonical; unparsable or taken refused |
/// | standing | `email_verified_at` set: `Assumed`; `NULL` with a linked identity: `Unchecked` and no password hash; `NULL` without: `AwaitingActivation`, hash kept |
/// | `password_hash` | copied; empty becomes `NULL` |
/// | `status` | `active` or `disabled`, anything else refused |
/// | `session_version` | moved on by one, so every token issued before the upgrade ends; below 1 or at the largest value refused |
/// | `must_change_password`, `created_at`, `updated_at` | copied |
/// | `pending_email` | cleared |
///
/// "Taken" compares canonical forms: of two rows whose names differ only in case, the lower id
/// keeps the name and the other is refused. Everything is checked before anything changes, and a
/// refusal lists every refused value with a fix ([`ImportRefusal::proposed`]) that
/// [`Self::fix`] applies to the legacy row. Operators run [`Self::check`] before the upgrade, and the
/// product's upgrade preflight runs it again, so a refused upgrade changes nothing.
///
/// ```ignore
/// // AsterDrive's adoption migration.
/// fn drive_users() -> AccountImport {
///     AccountImport::new("users", UsernamePolicy::ASCII_4_TO_16)
///         .linked_identities("external_auth_identities", "user_id")
///         .listed_credentials("passkey", "passkeys", "user_id")
///         .listed_credentials("WebDAV account", "webdav_accounts", "user_id")
/// }
/// // m…_000001_import_accounts
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     drive_users().run(manager).await?;
///     Ok(())
/// }
/// // m…_000002_import_identities, its own migration
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     aster_forge_auth::external::store::legacy::identities().run(manager).await?;
///     Ok(())
/// }
/// ```
#[derive(Clone, Debug)]
pub struct AccountImport {
    users: &'static str,
    policy: UsernamePolicy,
    public_id: PublicIdSource,
    linked: Option<AccountTable>,
    credentials: Vec<AccountTable>,
}

impl AccountImport {
    /// The legacy table `users`, its usernames parsed with `policy`, public ids generated.
    #[must_use]
    pub const fn new(users: &'static str, policy: UsernamePolicy) -> Self {
        Self {
            users,
            policy,
            public_id: PublicIdSource::Generate,
            linked: None,
            credentials: Vec::new(),
        }
    }

    /// Where the public ids come from.
    #[must_use]
    pub const fn public_id(mut self, source: PublicIdSource) -> Self {
        self.public_id = source;
        self
    }

    /// The product's legacy table of linked external identities and its column naming the
    /// account: an account without a confirmed address that has one becomes `Unchecked` and
    /// loses its password hash (no password signs in to it today).
    #[must_use]
    pub const fn linked_identities(mut self, table: &'static str, column: &'static str) -> Self {
        self.linked = Some(AccountTable {
            label: "linked identity",
            table,
            column,
        });
        self
    }

    /// A product table of other ways in (passkeys, app passwords) and its column naming the
    /// account: counted per unconfirmed account in the report, under `label`.
    #[must_use]
    pub fn listed_credentials(
        mut self,
        label: &'static str,
        table: &'static str,
        column: &'static str,
    ) -> Self {
        self.credentials.push(AccountTable {
            label,
            table,
            column,
        });
        self
    }

    /// The legacy columns read.
    fn read_columns(&self) -> impl Iterator<Item = &'static str> {
        let public_id = match self.public_id {
            PublicIdSource::Generate => None,
            PublicIdSource::Column(column) => Some(column),
        };
        source::COLUMNS.into_iter().chain(public_id)
    }

    /// The other tables read.
    fn related_tables(&self) -> impl Iterator<Item = AccountTable> + '_ {
        self.linked
            .into_iter()
            .chain(self.credentials.iter().copied())
    }

    /// Refuses a configured name that is not a plain lowercase identifier: `aster_forge_db_migration`'s
    /// one plain-identifier rule ([`is_plain_identifier`]), and lowercase on top.
    fn check_names(&self) -> Result<(), &'static str> {
        let names = [self.users].into_iter().chain(self.read_columns()).chain(
            self.related_tables()
                .flat_map(|table| [table.table, table.column]),
        );
        for name in names {
            if !is_plain_identifier(name) || name.bytes().any(|byte| byte.is_ascii_uppercase()) {
                return Err(name);
            }
        }
        Ok(())
    }

    /// What the import would do, changing nothing: every refused value with its fix, and every
    /// account without a confirmed address ([`AccountImportCheck`]). It needs no account table.
    ///
    /// A product runs it twice. Its command line runs it before an upgrade, on
    /// `PreflightConnection::new(&SchemaManager::new(&db))`, and prints the report. Its upgrade
    /// preflight (`MigrationLockOptions::with_preflight`) runs it while the migration that calls
    /// [`Self::run`] is pending, and pushes the refusals:
    ///
    /// ```ignore
    /// if pending.contains(IMPORT_ACCOUNTS) {
    ///     match drive_users().check(&db).await? {
    ///         AccountImportCheck::Refused(refused) => refusal.push(refused),
    ///         AccountImportCheck::AlreadyMoved | AccountImportCheck::Importable(_) => {}
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// [`AccountImportError::InvalidName`] before any database access;
    /// [`AccountImportError::SourceShape`] and [`AccountImportError::TableMissing`] from the
    /// catalog; [`AccountImportError::Referenced`] once another table references accounts (as
    /// [`Self::run`] would refuse); [`AccountImportError::Database`] when a read fails. Refused
    /// values are an answer, not an error.
    pub async fn check(
        &self,
        db: &PreflightConnection<'_>,
    ) -> Result<AccountImportCheck, AccountImportError> {
        self.check_names()
            .map_err(|name| AccountImportError::InvalidName { name })?;
        if !source::not_moved(self, db).await? {
            return Ok(AccountImportCheck::AlreadyMoved);
        }
        source::check_shape(self, db).await?;
        let tables = references::referencing(db).await?;
        if !tables.is_empty() {
            return Err(AccountImportError::Referenced { tables });
        }
        let report = self.judge(db).await?.report;
        Ok(if report.is_importable() {
            AccountImportCheck::Importable(report)
        } else {
            AccountImportCheck::Refused(ImportRefusals::new(report))
        })
    }

    /// Copies the legacy users into the account table, as the type describes: checks everything
    /// first, then in one transaction empties the account table, inserts every row with its id
    /// and moves the id counter past the legacy table's high-water mark (on `MySQL` the last step
    /// is an `ALTER TABLE` after the commit, which a rerun repeats).
    ///
    /// # Errors
    ///
    /// As [`Self::check`], plus [`AccountImportError::TargetMissing`] without the account table,
    /// [`AccountImportError::Referenced`] once another table references accounts, and
    /// [`AccountImportError::Refused`] with the report when any value is refused; nothing changed
    /// then. [`AccountImportError::Database`] when a statement fails; the copy rolls back.
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<AccountImportOutcome, AccountImportError> {
        self.check_names()
            .map_err(|name| AccountImportError::InvalidName { name })?;
        let reads = &PreflightConnection::new(manager);
        if !source::not_moved(self, reads).await? {
            aster_forge_logging::debug!(table = self.users, "legacy users already moved");
            return Ok(AccountImportOutcome::AlreadyMoved);
        }
        if !manager.has_table(crate::ACCOUNTS_TABLE).await? {
            return Err(AccountImportError::TargetMissing);
        }
        source::check_shape(self, reads).await?;
        let tables = references::referencing(reads).await?;
        if !tables.is_empty() {
            return Err(AccountImportError::Referenced { tables });
        }
        let judged = self.judge(reads).await?;
        if !judged.report.is_importable() {
            return Err(AccountImportError::Refused(Box::new(judged.report)));
        }
        let db = manager.get_connection();
        let accounts = &judged.accounts;
        let next_id = with_transaction(db, async |txn| {
            rows::empty(txn).await?;
            aster_forge_db::pause_point!("account_import.emptied");
            rows::insert_all(txn, accounts).await?;
            // That accounts existed outlives the rows (`AccountStore::any_ever_in`).
            if let Some(first) = accounts.iter().map(|account| account.created_at).min() {
                first_account::record(txn, first).await?;
            }
            aster_forge_db::pause_point!("account_import.copied");
            let next_id = sequence::legacy_next_id(txn, self.users).await?;
            sequence::set_next_id(txn, next_id).await?;
            Ok::<_, AccountImportError>(next_id)
        })
        .await?;
        aster_forge_db::pause_point!("account_import.committed");
        sequence::raise_mysql_counter(db, next_id).await?;
        let copied = u64::try_from(accounts.len()).unwrap_or(u64::MAX);
        aster_forge_logging::info!(
            table = self.users,
            accounts = copied,
            next_id,
            "legacy users copied into the account table"
        );
        Ok(AccountImportOutcome::Copied {
            accounts: copied,
            next_id,
        })
    }

    /// The ids of the accounts the import makes, while the legacy table is still the truth; `None`
    /// once it was moved (or never existed), when the account table answers. For the imports that
    /// follow this one and are checked before it ran (the TOTP import).
    ///
    /// A legacy id is a live account after the import: a legacy row becomes an active or a disabled
    /// account, and every other status refuses the whole import. A status that imported a row as
    /// deleted would have to leave its id out here.
    #[cfg(feature = "mfa")]
    pub(crate) async fn legacy_ids(
        &self,
        db: &PreflightConnection<'_>,
    ) -> Result<Option<std::collections::BTreeSet<i64>>, AccountImportError> {
        self.check_names()
            .map_err(|name| AccountImportError::InvalidName { name })?;
        if !source::not_moved(self, db).await? {
            return Ok(None);
        }
        source::check_shape(self, db).await?;
        Ok(Some(source::ids(self, db).await?))
    }

    /// Reads and judges every legacy row.
    async fn judge(
        &self,
        db: &PreflightConnection<'_>,
    ) -> Result<judge::Judged, AccountImportError> {
        let legacy = source::rows(self, db).await?;
        let linked = source::linked(self, db).await?;
        let credentials = source::credentials(self, db).await?;
        Ok(judge::judge(self, &legacy, &linked, &credentials))
    }
}
