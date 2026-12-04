//! The reference `AccountPort`: how a product implements the port over its own account table
//! (`fixture_accounts`). Forge runs the conformance suite against it on every backend.

use aster_forge_auth::stage::{self, NoAccount, Open};
use aster_forge_auth::{
    Account, AccountId, AccountKey, AccountPort, AccountPublicId, AccountStatus, AuthTxn, Clock,
    Created, EmailChange, EmailVerification, Locked, LoginAccount, NewAccount, PasswordChange,
    PasswordHash, SessionVersion,
};
use aster_forge_db::DbError;
use aster_forge_db::lock::LockingSelect as _;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::login::LoginIdentifier;
use aster_forge_validation::username::UsernamePolicy;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait as _, Condition, ConnectionTrait, EntityTrait as _, QueryFilter as _,
    QuerySelect as _, TryInsertResult,
};

use super::entity::{ActiveModel, Column, Entity, Model};

/// The product's error.
#[derive(Debug, thiserror::Error)]
pub enum ReferenceError {
    #[error("the account database operation failed")]
    Database(#[source] DbError),
    #[error("a stored account value is not canonical")]
    NotCanonical { id: i64, column: &'static str },
    #[error("the account's session version is exhausted")]
    SessionVersionExhausted,
    #[error("the clock is outside the range accounts can use")]
    Clock,
    #[error("the locked account is gone")]
    LockedAccountMissing,
    #[error("the insert conflicted on a key nobody holds")]
    ConflictVanished,
    #[error("the account status is not one the product stores")]
    UnknownStatus,
}

impl From<sea_orm::DbErr> for ReferenceError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// The reference port. Its username policy re-parses stored usernames.
#[derive(Clone, Copy, Debug)]
pub struct ReferencePort {
    pub usernames: UsernamePolicy,
}

type Result<T> = std::result::Result<T, ReferenceError>;

/// The latest timestamp every backend stores: 9999-12-31T23:59:59Z.
const MAX_STORED_SECONDS: i64 = 253_402_300_799;

fn read_clock(clock: &dyn Clock) -> Result<DateTime<Utc>> {
    let seconds = clock
        .now_unix_seconds()
        .map_err(|_| ReferenceError::Clock)?;
    if !(0..=MAX_STORED_SECONDS).contains(&seconds) {
        return Err(ReferenceError::Clock);
    }
    DateTime::from_timestamp(seconds, 0).ok_or(ReferenceError::Clock)
}

fn status_text(status: AccountStatus) -> Result<&'static str> {
    match status {
        AccountStatus::Active => Ok("active"),
        AccountStatus::Disabled => Ok("disabled"),
        _ => Err(ReferenceError::UnknownStatus),
    }
}

fn key_condition(key: AccountKey<'_>) -> Condition {
    Condition::all().add(match key {
        AccountKey::Id(id) => Column::Id.eq(id.get()),
        AccountKey::PublicId(public_id) => Column::PublicId.eq(public_id.to_string()),
        AccountKey::Username(username) => Column::Username.eq(username.as_str()),
        // The confirmed address only: a pending one reserves and matches nothing.
        AccountKey::Email(email) => Column::Email.eq(email.as_str()),
    })
}

fn next_version(version: i64) -> Result<i64> {
    version
        .checked_add(1)
        .ok_or(ReferenceError::SessionVersionExhausted)
}

fn session_version(version: i64) -> SessionVersion {
    SessionVersion::new(version.unsigned_abs())
}

impl ReferencePort {
    /// The row as an `Account`, refusing any value that isn't canonical.
    fn account(&self, row: &Model) -> Result<Account> {
        let not_canonical = |column| ReferenceError::NotCanonical { id: row.id, column };
        let username = self
            .usernames
            .parse(&row.username)
            .ok()
            .filter(|username| username.as_str() == row.username)
            .ok_or_else(|| not_canonical("username"))?;
        let email = canonical_email(&row.email).ok_or_else(|| not_canonical("email"))?;
        let pending_email = row
            .pending_email
            .as_deref()
            .map(|pending| canonical_email(pending).ok_or_else(|| not_canonical("pending_email")))
            .transpose()?;
        let status = match row.status.as_str() {
            "active" => AccountStatus::Active,
            "disabled" => AccountStatus::Disabled,
            _ => return Err(not_canonical("status")),
        };
        let version =
            u64::try_from(row.session_version).map_err(|_| not_canonical("session_version"))?;
        Ok(Account {
            id: AccountId::new(row.id),
            public_id: row
                .public_id
                .parse::<AccountPublicId>()
                .map_err(|_| not_canonical("public_id"))?,
            username,
            email,
            email_verified_at: row.email_verified_at,
            pending_email,
            status,
            must_change_password: row.must_change_password,
            session_version: SessionVersion::new(version),
            has_password: row.password_hash.is_some(),
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }

    /// The locked account's row as it is now. A locking read again (the lock is already held, so
    /// it never waits): on `MySQL` a plain read would return the transaction's snapshot, which may
    /// predate the lock.
    async fn locked_row(auth: &AuthTxn<'_, stage::Account>) -> Result<Model> {
        Entity::find_by_id(auth.account().get())
            .one_for_update(auth.transaction())
            .await?
            .ok_or(ReferenceError::LockedAccountMissing)
    }

    /// Writes `changes` to the locked row.
    async fn update(auth: &AuthTxn<'_, stage::Account>, changes: ActiveModel) -> Result<()> {
        Entity::update_many()
            .set(changes)
            .filter(Column::Id.eq(auth.account().get()))
            .exec(auth.transaction())
            .await?;
        Ok(())
    }

    /// A locking read of the row holding `column = value`, to classify a conflicting insert.
    async fn holder<C: ConnectionTrait>(conn: &C, column: Column, value: &str) -> Result<bool> {
        Ok(Entity::find()
            .filter(column.eq(value))
            .lock_shared()
            .one(conn)
            .await?
            .is_some())
    }
}

fn canonical_email(stored: &str) -> Option<NormalizedEmail> {
    NormalizedEmail::parse(stored)
        .ok()
        .filter(|email| email.as_str() == stored)
}

impl AccountPort for ReferencePort {
    type Error = ReferenceError;

    async fn lock<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        key: AccountKey<'_>,
    ) -> Result<Locked<'t>> {
        let row = Entity::find()
            .filter(key_condition(key))
            .one_for_update(auth.transaction())
            .await?;
        match row {
            Some(row) => {
                let account = self.account(&row)?;
                Ok(Locked::Locked {
                    auth: auth.account_locked(account.id),
                    account,
                })
            }
            None => Ok(Locked::NotFound(auth)),
        }
    }

    async fn create<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: NewAccount<'_>,
        clock: &dyn Clock,
    ) -> Result<Created<'t>> {
        let now = read_clock(clock)?;
        let public_id = AccountPublicId::generate();
        let row = ActiveModel {
            id: NotSet,
            public_id: Set(public_id.to_string()),
            username: Set(new.username.as_str().to_owned()),
            email: Set(new.email.as_str().to_owned()),
            pending_email: Set(None),
            email_verified_at: Set(new.email_verified.then_some(now)),
            password_hash: Set(new.password.map(|hash| hash.as_str().to_owned())),
            status: Set(status_text(new.status)?.to_owned()),
            must_change_password: Set(new.must_change_password),
            session_version: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
        };
        // No conflict target: `ON CONFLICT DO NOTHING` covers every unique key on PostgreSQL and
        // SQLite, so a taken key never aborts the transaction; MySQL gets
        // `ON DUPLICATE KEY UPDATE id = id`.
        let mut conflict = OnConflict::new();
        conflict.do_nothing_on([Column::Id]);
        let inserted = Entity::insert(row)
            .on_conflict(conflict)
            .try_insert()
            .exec(auth.transaction())
            .await?;
        match inserted {
            TryInsertResult::Inserted(result) => {
                let account = Account {
                    id: AccountId::new(result.last_insert_id),
                    public_id,
                    username: new.username.clone(),
                    email: new.email.clone(),
                    email_verified_at: new.email_verified.then_some(now),
                    pending_email: None,
                    status: new.status,
                    must_change_password: new.must_change_password,
                    session_version: SessionVersion::new(1),
                    has_password: new.password.is_some(),
                    created_at: now,
                    updated_at: now,
                };
                Ok(Created::Created {
                    auth: auth.account_locked(account.id),
                    account,
                })
            }
            TryInsertResult::Conflicted | TryInsertResult::Empty => {
                // A locking read: a MySQL repeatable-read snapshot may predate the holder.
                let conn = auth.transaction();
                if Self::holder(conn, Column::Username, new.username.as_str()).await? {
                    Ok(Created::UsernameTaken(auth))
                } else if Self::holder(conn, Column::Email, new.email.as_str()).await? {
                    Ok(Created::EmailTaken(auth))
                } else {
                    Err(ReferenceError::ConflictVanished)
                }
            }
        }
    }

    async fn find_in<C: ConnectionTrait>(
        &self,
        conn: &C,
        key: AccountKey<'_>,
    ) -> Result<Option<Account>> {
        Entity::find()
            .filter(key_condition(key))
            .one(conn)
            .await?
            .map(|row| self.account(&row))
            .transpose()
    }

    async fn find_login_in<C: ConnectionTrait>(
        &self,
        conn: &C,
        identifier: &LoginIdentifier,
    ) -> Result<Option<LoginAccount>> {
        let Some(row) = Entity::find()
            .filter(key_condition(AccountKey::from(identifier)))
            .one(conn)
            .await?
        else {
            return Ok(None);
        };
        let account = self.account(&row)?;
        Ok(Some(LoginAccount::new(
            identifier,
            account,
            row.password_hash,
        )))
    }

    async fn set_password(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        hash: &PasswordHash,
        change: PasswordChange,
        clock: &dyn Clock,
    ) -> Result<SessionVersion> {
        let row = Self::locked_row(auth).await?;
        if change == PasswordChange::Rehash && row.password_hash.as_deref() == Some(hash.as_str()) {
            return Ok(session_version(row.session_version));
        }
        let (version, must_change_password) = match change {
            PasswordChange::Chosen => (next_version(row.session_version)?, false),
            PasswordChange::Temporary => (next_version(row.session_version)?, true),
            PasswordChange::Rehash => (row.session_version, row.must_change_password),
        };
        let now = read_clock(clock)?;
        Self::update(
            auth,
            ActiveModel {
                password_hash: Set(Some(hash.as_str().to_owned())),
                must_change_password: Set(must_change_password),
                session_version: Set(version),
                updated_at: Set(now),
                ..ActiveModel::default()
            },
        )
        .await?;
        Ok(session_version(version))
    }

    async fn set_email(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        email: &NormalizedEmail,
        verification: EmailVerification,
        clock: &dyn Clock,
    ) -> Result<EmailChange> {
        let row = Self::locked_row(auth).await?;
        if row.email == email.as_str() {
            return Ok(EmailChange::Unchanged);
        }
        // A plain read: a holder this transaction can see is `Taken` with nothing written. One
        // it can't see yet (uncommitted, or after a MySQL snapshot) makes the unique index refuse
        // the UPDATE below, which is an error, never `Changed`.
        let held = Entity::find()
            .filter(Column::Email.eq(email.as_str()))
            .one(auth.transaction())
            .await?
            .is_some();
        if held {
            return Ok(EmailChange::Taken);
        }
        let now = read_clock(clock)?;
        Self::update(
            auth,
            ActiveModel {
                email: Set(email.as_str().to_owned()),
                pending_email: Set(None),
                email_verified_at: Set(match verification {
                    EmailVerification::Verified => Some(now),
                    EmailVerification::Unverified => None,
                }),
                updated_at: Set(now),
                ..ActiveModel::default()
            },
        )
        .await?;
        Ok(EmailChange::Changed)
    }

    async fn set_email_verification(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        verification: EmailVerification,
        clock: &dyn Clock,
    ) -> Result<SessionVersion> {
        let row = Self::locked_row(auth).await?;
        let unverify = match (verification, row.email_verified_at.is_some()) {
            (EmailVerification::Verified, false) => false,
            (EmailVerification::Unverified, true) => true,
            _ => return Ok(session_version(row.session_version)),
        };
        let version = if unverify {
            next_version(row.session_version)?
        } else {
            row.session_version
        };
        let now = read_clock(clock)?;
        Self::update(
            auth,
            ActiveModel {
                email_verified_at: Set((!unverify).then_some(now)),
                session_version: Set(version),
                updated_at: Set(now),
                ..ActiveModel::default()
            },
        )
        .await?;
        Ok(session_version(version))
    }

    async fn set_pending_email(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        pending: Option<&NormalizedEmail>,
        clock: &dyn Clock,
    ) -> Result<()> {
        let row = Self::locked_row(auth).await?;
        let pending = pending.map(|email| email.as_str().to_owned());
        if row.pending_email == pending {
            return Ok(());
        }
        Self::update(
            auth,
            ActiveModel {
                pending_email: Set(pending),
                updated_at: Set(read_clock(clock)?),
                ..ActiveModel::default()
            },
        )
        .await
    }

    async fn set_status(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        status: AccountStatus,
        clock: &dyn Clock,
    ) -> Result<SessionVersion> {
        let row = Self::locked_row(auth).await?;
        let status = status_text(status)?;
        if row.status == status {
            return Ok(session_version(row.session_version));
        }
        let version = next_version(row.session_version)?;
        Self::update(
            auth,
            ActiveModel {
                status: Set(status.to_owned()),
                session_version: Set(version),
                updated_at: Set(read_clock(clock)?),
                ..ActiveModel::default()
            },
        )
        .await?;
        Ok(session_version(version))
    }

    async fn bump_session_version(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        clock: &dyn Clock,
    ) -> Result<SessionVersion> {
        let row = Self::locked_row(auth).await?;
        let version = next_version(row.session_version)?;
        Self::update(
            auth,
            ActiveModel {
                session_version: Set(version),
                updated_at: Set(read_clock(clock)?),
                ..ActiveModel::default()
            },
        )
        .await?;
        Ok(session_version(version))
    }

    async fn delete(&self, auth: AuthTxn<'_, stage::Account>) -> Result<()> {
        Entity::delete_many()
            .filter(Column::Id.eq(auth.account().get()))
            .exec(auth.transaction())
            .await?;
        Ok(())
    }
}

/// Updates one column of `account` in place, bypassing the port (`write_raw`).
pub async fn write_raw<C: ConnectionTrait>(
    conn: &C,
    account: AccountId,
    column: Column,
    value: sea_orm::Value,
) {
    Entity::update_many()
        .col_expr(column, Expr::value(value))
        .filter(Column::Id.eq(account.get()))
        .exec(conn)
        .await
        .expect("write a raw value");
}
