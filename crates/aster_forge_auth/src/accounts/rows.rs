//! Every statement on `aster_forge_auth_accounts`. The entity is private to this module, so no
//! other code can read the table without going through [`live`]: a deleted account is invisible
//! to every lookup and lock, and [`any_ever`] and the uniqueness check of [`insert`] are the only
//! reads that see one.

use aster_forge_db::clock::Clock;
use aster_forge_db::lock::{LockedOne, LockingSelect as _, insert_locked};
use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::InTransaction;
use aster_forge_validation::login::LoginIdentifier;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _, QuerySelect as _,
    Select, Set,
};

use super::error::{AccountStoreError, Result};
use super::model::{Account, AccountStatus, EmailStanding, LoginAccount, NewAccount};
use crate::{AccountId, AccountPublicId, PasswordHash, SessionVersion};

mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The table, for the store's schema check.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![TableSpec::of::<Entity>()]
}

/// The live accounts: the start of every lookup and lock.
fn live() -> Select<Entity> {
    Entity::find().filter(Column::DeletedAt.is_null())
}

/// The live account `id`.
pub(super) async fn find(conn: &impl ConnectionTrait, id: AccountId) -> Result<Option<Account>> {
    live()
        .filter(Column::Id.eq(id.get()))
        .one(conn)
        .await?
        .map(Account::try_from)
        .transpose()
}

/// The live account with the public id `public_id`.
pub(super) async fn find_public(
    conn: &impl ConnectionTrait,
    public_id: AccountPublicId,
) -> Result<Option<Account>> {
    live()
        .filter(Column::PublicId.eq(public_id.to_string()))
        .one(conn)
        .await?
        .map(Account::try_from)
        .transpose()
}

/// The live account `identifier` names, with its hash.
pub(super) async fn find_login(
    conn: &impl ConnectionTrait,
    identifier: &LoginIdentifier,
) -> Result<Option<LoginAccount>> {
    let column = match identifier {
        LoginIdentifier::Username(_) => Column::Username,
        LoginIdentifier::Email(_) => Column::Email,
    };
    let Some(row) = live()
        .filter(column.eq(identifier.canonical()))
        .one(conn)
        .await?
    else {
        return Ok(None);
    };
    let password_hash = row.password_hash.clone();
    let account = Account::try_from(row)?;
    let login_key = match identifier {
        LoginIdentifier::Username(_) => account.username.clone(),
        LoginIdentifier::Email(_) => account.email.clone(),
    };
    Ok(Some(LoginAccount {
        account,
        login_key,
        password_hash,
    }))
}

/// Whether any row exists, deleted accounts included.
pub(super) async fn any_ever(conn: &impl ConnectionTrait) -> Result<bool> {
    Ok(Entity::find()
        .select_only()
        .column(Column::Id)
        .limit(1)
        .into_tuple::<i64>()
        .one(conn)
        .await?
        .is_some())
}

/// Locks the live account `id` and reads the clock after the lock.
pub(super) async fn lock(
    txn: &impl InTransaction,
    clock: &Clock,
    id: AccountId,
) -> Result<Option<(Account, DateTime<Utc>)>> {
    let LockedOne::Found(row) = live()
        .filter(Column::Id.eq(id.get()))
        .one_for_update(txn)
        .await?
    else {
        return Ok(None);
    };
    let now = clock.now(&row).map_err(AccountStoreError::Clock)?;
    Ok(Some((row.into_row().try_into()?, now)))
}

/// What [`insert`] did.
pub(super) enum Insert {
    /// The new row, locked, and the clock read after the insert.
    Inserted(Account, DateTime<Utc>),
    /// A row, live or deleted, has the username.
    UsernameTaken,
    /// A live account has the address.
    EmailTaken,
}

/// Inserts `new` without reading first, so two registrations for one name or address cannot both
/// pass a check. Only a refused insert reads, to say which key was taken.
pub(super) async fn insert(
    txn: &impl InTransaction,
    clock: &Clock,
    new: NewAccount<'_>,
) -> Result<Insert> {
    let public_id = AccountPublicId::generate();
    let standing = EmailStanding::from(new.standing);
    let status = AccountStatus::Active;
    let session_version = SessionVersion::new(1);
    let row = ActiveModel {
        public_id: Set(public_id.to_string()),
        username: Set(new.username.as_str().to_owned()),
        email: Set(Some(new.email.as_str().to_owned())),
        email_standing: Set(Some(standing.as_str().to_owned())),
        email_proven_at: Set(None),
        pending_email: Set(None),
        password_hash: Set(Some(new.password.as_str().to_owned())),
        status: Set(status.as_str().to_owned()),
        must_change_password: Set(new.must_change_password),
        session_version: Set(1),
        deleted_at: Set(None),
        created_at: Set(DateTime::UNIX_EPOCH),
        updated_at: Set(DateTime::UNIX_EPOCH),
        ..Default::default()
    };
    let Some(inserted) = insert_locked(txn, row).await? else {
        // A locking read: on `MySQL` a plain one could miss a row that committed after the
        // transaction's snapshot.
        let username_taken = Entity::find()
            .filter(Column::Username.eq(new.username.as_str()))
            .one_for_update(txn)
            .await?
            .into_option()
            .is_some();
        return Ok(if username_taken {
            Insert::UsernameTaken
        } else {
            Insert::EmailTaken
        });
    };
    let id = AccountId::new(*inserted.key());
    let [created_at, _] = inserted
        .stamp(
            clock,
            [
                (Column::CreatedAt, TimeDelta::zero()),
                (Column::UpdatedAt, TimeDelta::zero()),
            ],
        )
        .await
        .map_err(AccountStoreError::AfterInsert)?;
    let account = Account {
        id,
        public_id,
        username: new.username.as_str().to_owned(),
        email: new.email.as_str().to_owned(),
        standing,
        status,
        has_password: true,
        must_change_password: new.must_change_password,
        session_version,
        created_at,
    };
    Ok(Insert::Inserted(account, created_at))
}

/// Writes the session version of an account the transaction holds.
pub(super) async fn set_session_version(
    txn: &impl InTransaction,
    id: AccountId,
    version: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    Entity::update_many()
        .col_expr(Column::SessionVersion, Expr::value(version))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(id.get()))
        .exec(txn)
        .await?;
    Ok(())
}

/// Replaces the hash of the live account `id` if it still is `old`.
pub(super) async fn replace_hash(
    conn: &impl ConnectionTrait,
    id: AccountId,
    old: &str,
    new: &PasswordHash,
) -> Result<bool> {
    let updated = Entity::update_many()
        .col_expr(Column::PasswordHash, Expr::value(new.as_str()))
        .filter(Column::Id.eq(id.get()))
        .filter(Column::PasswordHash.eq(old))
        .filter(Column::DeletedAt.is_null())
        .exec(conn)
        .await?;
    Ok(updated.rows_affected == 1)
}

impl TryFrom<Model> for Account {
    type Error = AccountStoreError;

    /// A live row as an account. A value the store never writes is refused, not guessed at.
    fn try_from(row: Model) -> Result<Self> {
        let id = AccountId::new(row.id);
        let corrupt = |column| AccountStoreError::CorruptRow {
            account: id,
            column,
        };
        let standing = match (row.email_standing.as_deref(), row.email_proven_at) {
            (Some("awaiting_activation"), None) => EmailStanding::AwaitingActivation,
            (Some("awaiting_claim"), None) => EmailStanding::AwaitingClaim,
            (Some("unchecked"), None) => EmailStanding::Unchecked,
            (Some("assumed"), None) => EmailStanding::Assumed,
            (Some("proven"), Some(at)) => EmailStanding::Proven { at },
            _ => return Err(corrupt("email_standing")),
        };
        let status = match row.status.as_str() {
            "active" => AccountStatus::Active,
            "disabled" => AccountStatus::Disabled,
            _ => return Err(corrupt("status")),
        };
        Ok(Self {
            id,
            public_id: row.public_id.parse().map_err(|_| corrupt("public_id"))?,
            username: row.username,
            email: row.email.ok_or_else(|| corrupt("email"))?,
            standing,
            status,
            has_password: row.password_hash.is_some(),
            must_change_password: row.must_change_password,
            session_version: u64::try_from(row.session_version)
                .map(SessionVersion::new)
                .map_err(|_| corrupt("session_version"))?,
            created_at: row.created_at,
        })
    }
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
