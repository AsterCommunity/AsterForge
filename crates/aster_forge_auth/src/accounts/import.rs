//! Moving a product's legacy users into the account table (features `accounts` and
//! `migrations`): [`AccountImport`], its preflight report and its fixes.

use aster_forge_db::transaction::with_transaction;
use aster_forge_validation::username::UsernamePolicy;
use sea_orm::ConnectionTrait as _;
use sea_orm_migration::prelude::{Alias, Expr, ExprTrait as _, Query, SchemaManager};

use crate::AccountId;
use crate::accounts::rows;

mod error;
mod judge;
mod report;
mod sequence;
mod source;

pub use error::{AccountFixError, AccountImportError};
pub(in crate::accounts) use judge::ImportedAccount;
pub use report::{
    AccountFix, CredentialCount, ImportField, ImportProblem, ImportRefusal, ImportReport,
    UnverifiedAccount,
};

/// The longest table or column name accepted: `PostgreSQL`'s identifier limit in bytes.
const NAME_MAX_LEN: usize = 63;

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
/// While the legacy table still has `password_hash`, it is the truth: every [`Self::run`] empties
/// the account table and copies all of it again, so an old version started in between loses
/// nothing. The product's later reshape drops the moved columns; from then on `run` does nothing
/// ([`AccountImportOutcome::AlreadyMoved`]). Forge tables that reference accounts (second factors,
/// external identities) are filled only after the copy, in the same upgrade.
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
/// | `session_version` | copied; below 1 refused |
/// | `must_change_password`, `created_at`, `updated_at` | copied |
/// | `pending_email` | cleared |
///
/// "Taken" compares canonical forms: of two rows whose names differ only in case, the lower id
/// keeps the name and the other is refused. Everything is checked before anything changes, and a
/// refusal lists every refused value with a fix ([`ImportRefusal::proposed`]) that
/// [`Self::fix`] applies to the legacy row. Operators run [`Self::check`] before the upgrade.
///
/// ```ignore
/// // AsterDrive's adoption migration.
/// fn drive_users() -> AccountImport {
///     AccountImport::new("users", UsernamePolicy::ASCII_4_TO_16)
///         .linked_identities("external_auth_identities", "user_id")
///         .listed_credentials("passkey", "passkeys", "user_id")
///         .listed_credentials("WebDAV account", "webdav_accounts", "user_id")
/// }
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     drive_users().run(manager).await?;
///     aster_forge_external_auth::migrations::legacy::identities().run(manager).await?;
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

    /// Refuses a configured name that is not a plain lowercase identifier.
    fn check_names(&self) -> Result<(), &'static str> {
        let names = [self.users].into_iter().chain(self.read_columns()).chain(
            self.related_tables()
                .flat_map(|table| [table.table, table.column]),
        );
        for name in names {
            if !is_plain_identifier(name) {
                return Err(name);
            }
        }
        Ok(())
    }

    /// What the import would do, changing nothing: every refused value with its fix, and every
    /// account without a confirmed address. `None` when the legacy table was already moved.
    /// Products run it from their command line before an upgrade, on a
    /// `SchemaManager::new(&db)`, and print the report.
    ///
    /// # Errors
    ///
    /// [`AccountImportError::InvalidName`] before any database access;
    /// [`AccountImportError::SourceShape`] and [`AccountImportError::TableMissing`] from the
    /// catalog; [`AccountImportError::Database`] when a read fails. Refused values are in the
    /// report, not an error.
    pub async fn check(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<Option<ImportReport>, AccountImportError> {
        self.check_names()
            .map_err(|name| AccountImportError::InvalidName { name })?;
        if !source::not_moved(self, manager).await? {
            return Ok(None);
        }
        source::check_shape(self, manager).await?;
        Ok(Some(self.judge(manager).await?.report))
    }

    /// Copies the legacy users into the account table, as the type describes: checks everything
    /// first, then in one transaction empties the account table, inserts every row with its id
    /// and moves the id counter past the legacy table's high-water mark (on `MySQL` the last step
    /// is an `ALTER TABLE` after the commit, which a rerun repeats).
    ///
    /// # Errors
    ///
    /// As [`Self::check`], plus [`AccountImportError::TargetMissing`] without the account table
    /// and [`AccountImportError::Refused`] with the report when any value is refused; nothing
    /// changed then. [`AccountImportError::Database`] when a statement fails; the copy rolls back,
    /// and a row of another table that references an account refuses the emptying.
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<AccountImportOutcome, AccountImportError> {
        self.check_names()
            .map_err(|name| AccountImportError::InvalidName { name })?;
        if !source::not_moved(self, manager).await? {
            aster_forge_logging::debug!(table = self.users, "legacy users already moved");
            return Ok(AccountImportOutcome::AlreadyMoved);
        }
        if !manager.has_table(crate::ACCOUNTS_TABLE).await? {
            return Err(AccountImportError::TargetMissing);
        }
        source::check_shape(self, manager).await?;
        let judged = self.judge(manager).await?;
        if !judged.report.is_importable() {
            return Err(AccountImportError::Refused(Box::new(judged.report)));
        }
        let db = manager.get_connection();
        let accounts = &judged.accounts;
        let next_id = with_transaction(db, async |txn| {
            rows::empty(txn).await?;
            aster_forge_db::pause_point!("account_import.emptied");
            rows::insert_all(txn, accounts).await?;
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

    /// Changes one legacy row so the import takes it: the operator's tool for a refusal, applied
    /// before the upgrade so nobody edits the database by hand. A new username or address is
    /// parsed as the import would, stored in its canonical form, and refused when it is another
    /// row's.
    ///
    /// # Errors
    ///
    /// [`AccountFixError::InvalidName`] before any database access;
    /// [`AccountFixError::AlreadyMoved`] once the legacy table was moved;
    /// [`AccountFixError::NotFound`] for an unknown id; [`AccountFixError::Refused`] when the new
    /// value would be refused; [`AccountFixError::NoPublicId`] for
    /// [`AccountFix::NewPublicId`] with generated public ids; [`AccountFixError::Database`] when a
    /// statement fails.
    pub async fn fix(
        &self,
        manager: &SchemaManager<'_>,
        account: AccountId,
        fix: AccountFix,
    ) -> Result<(), AccountFixError> {
        self.check_names()
            .map_err(|name| AccountFixError::InvalidName { name })?;
        if !source::not_moved(self, manager).await? {
            return Err(AccountFixError::AlreadyMoved);
        }
        let db = manager.get_connection();
        let legacy = source::rows(self, db).await?;
        if !legacy.iter().any(|row| row.id == account.get()) {
            return Err(AccountFixError::NotFound { account });
        }
        let others = || legacy.iter().filter(|row| row.id != account.get());
        let (column, value): (&'static str, sea_orm::Value) = match fix {
            AccountFix::Username(name) => {
                let name = judge::username(self.policy, Some(&name))
                    .map_err(|problem| AccountFixError::Refused { problem })?;
                let holder = others().find(|row| {
                    judge::username(self.policy, row.username.as_deref())
                        .is_ok_and(|other| other.as_str() == name.as_str())
                });
                if let Some(by) = holder {
                    return Err(AccountFixError::Refused {
                        problem: ImportProblem::Taken {
                            by: AccountId::new(by.id),
                        },
                    });
                }
                ("username", name.into_string().into())
            }
            AccountFix::Email(address) => {
                let address = judge::email(Some(&address))
                    .map_err(|problem| AccountFixError::Refused { problem })?;
                let holder = others().find(|row| {
                    judge::email(row.email.as_deref())
                        .is_ok_and(|other| other.as_str() == address.as_str())
                });
                if let Some(by) = holder {
                    return Err(AccountFixError::Refused {
                        problem: ImportProblem::Taken {
                            by: AccountId::new(by.id),
                        },
                    });
                }
                ("email", address.into_string().into())
            }
            AccountFix::Status(status) => ("status", status.as_str().into()),
            AccountFix::ResetSessionVersion => ("session_version", 1_i64.into()),
            AccountFix::NewPublicId => match self.public_id {
                PublicIdSource::Generate => return Err(AccountFixError::NoPublicId),
                PublicIdSource::Column(column) => (
                    column,
                    crate::AccountPublicId::generate()
                        .get()
                        .simple()
                        .to_string()
                        .into(),
                ),
            },
        };
        let mut update = Query::update();
        update
            .table(Alias::new(self.users))
            .value(Alias::new(column), Expr::val(value))
            .and_where(Expr::col(Alias::new("id")).eq(account.get()));
        let changed = db.execute(&update).await?.rows_affected();
        if changed == 0 {
            return Err(AccountFixError::NotFound { account });
        }
        aster_forge_logging::info!(
            table = self.users,
            account = account.get(),
            column,
            "legacy account fixed"
        );
        Ok(())
    }

    /// Reads and judges every legacy row.
    async fn judge(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<judge::Judged, AccountImportError> {
        let db = manager.get_connection();
        let legacy = source::rows(self, db).await?;
        let linked = source::linked(self, db).await?;
        let credentials = source::credentials(self, db).await?;
        Ok(judge::judge(self, &legacy, &linked, &credentials))
    }
}

/// A plain lowercase identifier: ASCII lowercase letters, digits and underscores, not starting
/// with a digit, 1 to [`NAME_MAX_LEN`] bytes.
fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= NAME_MAX_LEN
        && !bytes[0].is_ascii_digit()
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}
