//! Every statement on `aster_forge_auth_accounts`. The entity is private to this module, so no
//! other code can read the table without going through [`live`]: a deleted account is invisible
//! to every lookup and lock. [`any_ever`], the taken-key check of [`insert`], [`lock_deleted`]
//! (the purge's lock, which holds deleted accounts only), [`lock_unheld`] (the session cleanup's
//! lock, which reads ids only), the page of deleted accounts and the labels for history are the
//! only reads that see one.

use aster_forge_db::clock::Clock;
use aster_forge_db::lock::{
    Inserted, LockedOne, LockingSelect as _, insert_locked, supports_row_locks,
};
use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::InTransaction;
use aster_forge_validation::identity::login::LoginIdentifier;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, LockBehavior, LockType, SimpleExpr};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _, QuerySelect as _,
    Select, Set,
};

use super::error::{AccountStoreError, Result};
use super::model::{
    Account, AccountStatus, DeletedAccount, EmailStanding, LoginAccount, NewAccount, NewStanding,
};
use crate::credentials::PasswordHash;
use crate::{AccountId, AccountPublicId, SessionVersion};

mod entity;
#[cfg(feature = "migrations")]
mod import;

use entity::{ActiveModel, Column, Entity, Model};

/// The table, for the store's schema check.
pub(crate) fn tables() -> Vec<TableSpec> {
    vec![
        TableSpec::of::<Entity>(),
        TableSpec::of::<super::entity::session::Entity>(),
        TableSpec::of::<super::entity::pending_sign_in::Entity>(),
    ]
}

/// The live accounts: the start of every lookup and lock.
fn live() -> Select<Entity> {
    Entity::find().filter(Column::DeletedAt.is_null())
}

/// The live account `id`.
pub(crate) async fn find(conn: &impl ConnectionTrait, id: AccountId) -> Result<Option<Account>> {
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
pub(crate) async fn lock(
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

/// Locks those of the accounts `ids` no other transaction holds, deleted or not, without waiting
/// for the others, and returns the ids it locked: one primary-key lookup per id, in id order,
/// each `FOR UPDATE SKIP LOCKED` on `PostgreSQL` and `MySQL` (`SQLite` holds the writer lock). A
/// lookup by the whole primary key takes a record lock only, whatever the optimizer makes of the
/// table's size, so no other account is locked. The session cleanup's lock: an account's lock
/// comes before its session rows on every path.
pub(crate) async fn lock_unheld(
    txn: &impl InTransaction,
    ids: impl IntoIterator<Item = i64>,
) -> Result<Vec<i64>> {
    let locking = supports_row_locks(txn.get_database_backend());
    let mut ids: Vec<i64> = ids.into_iter().collect();
    ids.sort_unstable();
    ids.dedup();
    let mut held = Vec::with_capacity(ids.len());
    for id in ids {
        let mut select = Entity::find_by_id(id).select_only().column(Column::Id);
        if locking {
            select = select.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
        }
        if let Some(locked) = select.into_tuple::<i64>().one(txn).await? {
            held.push(locked);
        }
    }
    Ok(held)
}

/// The ids of live accounts awaiting activation whose registration window ended at or before
/// `now`, after `after` in id order, at most `limit`: the candidates of the removal of accounts that
/// never activated. A plain read. Accounts without a window end (imported ones) are never among
/// them.
#[cfg(feature = "flows")]
pub(in crate::accounts) async fn unactivated(
    conn: &impl ConnectionTrait,
    now: DateTime<Utc>,
    after: Option<AccountId>,
    limit: u64,
) -> Result<Vec<AccountId>> {
    use sea_orm::QueryOrder as _;
    let mut select = live()
        .select_only()
        .column(Column::Id)
        .filter(Column::EmailStanding.eq(EmailStanding::AwaitingActivation.as_str()))
        .filter(Column::RegistrationExpiresAt.lte(now));
    if let Some(after) = after {
        select = select.filter(Column::Id.gt(after.get()));
    }
    let ids: Vec<i64> = select
        .order_by_asc(Column::Id)
        .limit(limit)
        .into_tuple()
        .all(conn)
        .await?;
    Ok(ids.into_iter().map(AccountId::new).collect())
}

/// Deletes the row of the live account `id` for good: the removal of an account that never
/// activated, which holds its lock and judged it under the lock. Whether it deleted the row.
#[cfg(feature = "flows")]
pub(in crate::accounts) async fn remove(txn: &impl InTransaction, id: AccountId) -> Result<bool> {
    let removed = Entity::delete_many()
        .filter(Column::Id.eq(id.get()))
        .filter(Column::DeletedAt.is_null())
        .exec(txn)
        .await?
        .rows_affected;
    Ok(removed == 1)
}

/// Locks the account `id` if it is deleted, and reads the clock after the lock. The row is locked
/// whatever its state and judged afterwards, so a deletion that commits while the lock waits is
/// seen on every backend (`PostgreSQL` would skip a row whose old version fails a filter, without
/// waiting for it).
pub(super) async fn lock_deleted(
    txn: &impl InTransaction,
    clock: &Clock,
    id: AccountId,
) -> Result<Option<(DeletedAccount, DateTime<Utc>)>> {
    let LockedOne::Found(row) = Entity::find()
        .filter(Column::Id.eq(id.get()))
        .one_for_update(txn)
        .await?
    else {
        return Ok(None);
    };
    if row.deleted_at.is_none() {
        return Ok(None);
    }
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
/// pass a check. Only a refused insert reads, to say which key was taken. When neither the name nor
/// the address is, a generated key was (the id behind a lagging `PostgreSQL` sequence, or the
/// public id): it inserts once more with new ones, and a second refusal is
/// [`AccountStoreError::GeneratedKeyTaken`].
pub(super) async fn insert(
    txn: &impl InTransaction,
    clock: &Clock,
    new: NewAccount<'_>,
    window: TimeDelta,
) -> Result<Insert> {
    insert_with_ids(txn, clock, new, window, AccountPublicId::generate).await
}

/// How many times [`insert`] tries, with new generated keys each time.
const INSERT_ATTEMPTS: usize = 2;

/// [`insert`], with the public ids drawn from `next_id`.
async fn insert_with_ids(
    txn: &impl InTransaction,
    clock: &Clock,
    new: NewAccount<'_>,
    window: TimeDelta,
    mut next_id: impl FnMut() -> AccountPublicId,
) -> Result<Insert> {
    for _ in 0..INSERT_ATTEMPTS {
        let public_id = next_id();
        let Some(inserted) = insert_locked(txn, new_row(new, public_id)).await? else {
            match taken_key(txn, new).await? {
                Some(taken) => return Ok(taken),
                // Neither the name nor the address: a generated key (the id or the public id).
                None => continue,
            }
        };
        return stamp_new(clock, new, window, public_id, inserted).await;
    }
    Err(AccountStoreError::GeneratedKeyTaken)
}

/// The row [`insert`] writes, with placeholder times.
fn new_row(new: NewAccount<'_>, public_id: AccountPublicId) -> ActiveModel {
    ActiveModel {
        public_id: Set(public_id.to_string()),
        username: Set(new.username.as_str().to_owned()),
        email: Set(Some(new.email.as_str().to_owned())),
        email_standing: Set(Some(EmailStanding::from(new.standing).as_str().to_owned())),
        email_proven_at: Set(None),
        pending_email: Set(None),
        password_hash: Set(Some(new.password.as_str().to_owned())),
        status: Set(AccountStatus::Active.as_str().to_owned()),
        must_change_password: Set(new.must_change_password),
        session_version: Set(1),
        deleted_at: Set(None),
        created_at: Set(DateTime::UNIX_EPOCH),
        updated_at: Set(DateTime::UNIX_EPOCH),
        registration_expires_at: Set(None),
        ..Default::default()
    }
}

/// Which of `new`'s keys a refused insert found taken: the username (any row) first, then the
/// address. `None` when neither is. Locking reads: on `MySQL` a plain one could miss a row that
/// committed after the transaction's snapshot. Shared ones: registrations with the same taken
/// address do not queue behind each other on the owner's row for the read (on `MySQL` the refused
/// insert's `ON DUPLICATE KEY UPDATE` already locked it exclusively; nothing upgrades a lock).
async fn taken_key(txn: &impl InTransaction, new: NewAccount<'_>) -> Result<Option<Insert>> {
    if exists_shared(txn, Column::Username.eq(new.username.as_str())).await? {
        return Ok(Some(Insert::UsernameTaken));
    }
    let email_taken = exists_shared(txn, Column::Email.eq(new.email.as_str())).await?;
    Ok(email_taken.then_some(Insert::EmailTaken))
}

/// Whether a row matches `condition`, read with a shared lock where the backend has row locks.
async fn exists_shared(txn: &impl InTransaction, condition: SimpleExpr) -> Result<bool> {
    let mut select = Entity::find().filter(condition);
    if supports_row_locks(txn.get_database_backend()) {
        select = select.lock(LockType::Share);
    }
    Ok(select.one(txn).await?.is_some())
}

/// Sets the times of the row [`insert`] just wrote and returns it as an account.
async fn stamp_new(
    clock: &Clock,
    new: NewAccount<'_>,
    window: TimeDelta,
    public_id: AccountPublicId,
    inserted: Inserted<'_, Entity>,
) -> Result<Insert> {
    let id = AccountId::new(*inserted.key());
    // An account a registration creates awaiting activation ends with its registration window.
    let (created_at, registration_expires_at) = match new.standing {
        NewStanding::AwaitingActivation => {
            let [created_at, _, expires_at] = inserted
                .stamp(
                    clock,
                    [
                        (Column::CreatedAt, TimeDelta::zero()),
                        (Column::UpdatedAt, TimeDelta::zero()),
                        (Column::RegistrationExpiresAt, window),
                    ],
                )
                .await
                .map_err(AccountStoreError::AfterInsert)?;
            (created_at, Some(expires_at))
        }
        NewStanding::Assumed => {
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
            (created_at, None)
        }
    };
    let account = Account {
        id,
        public_id,
        username: new.username.as_str().to_owned(),
        email: new.email.as_str().to_owned(),
        standing: EmailStanding::from(new.standing),
        status: AccountStatus::Active,
        has_password: true,
        must_change_password: new.must_change_password,
        session_version: SessionVersion::new(1),
        created_at,
        registration_expires_at,
    };
    Ok(Insert::Inserted(account, created_at))
}

/// Writes the session version of an account the transaction holds.
pub(crate) async fn set_session_version(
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

/// Marks the address of an account the transaction holds as proven at `now`; its registration is
/// no longer pending, so its window end goes.
#[cfg(feature = "flows")]
pub(super) async fn set_proven(
    txn: &impl InTransaction,
    id: AccountId,
    now: DateTime<Utc>,
) -> Result<()> {
    Entity::update_many()
        .col_expr(
            Column::EmailStanding,
            Expr::value(super::list::StandingKind::Proven.as_str()),
        )
        .col_expr(Column::EmailProvenAt, Expr::value(now))
        .col_expr(
            Column::RegistrationExpiresAt,
            Expr::value(Option::<DateTime<Utc>>::None),
        )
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
            // Versions start at 1 and only grow.
            session_version: u64::try_from(row.session_version)
                .ok()
                .filter(|version| *version >= 1)
                .map(SessionVersion::new)
                .ok_or_else(|| corrupt("session_version"))?,
            created_at: row.created_at,
            registration_expires_at: row.registration_expires_at,
        })
    }
}

impl TryFrom<Model> for DeletedAccount {
    type Error = AccountStoreError;

    /// A deleted row as what is left of the account. A row that still holds anything of a live
    /// account (an address, a standing, a hash, an active status) is refused, not guessed at.
    fn try_from(row: Model) -> Result<Self> {
        let id = AccountId::new(row.id);
        let corrupt = |column| AccountStoreError::CorruptRow {
            account: id,
            column,
        };
        let cleared = [
            (row.email.is_none(), "email"),
            (row.email_standing.is_none(), "email_standing"),
            (row.email_proven_at.is_none(), "email_proven_at"),
            (row.pending_email.is_none(), "pending_email"),
            (row.password_hash.is_none(), "password_hash"),
            (row.status == AccountStatus::Disabled.as_str(), "status"),
        ];
        if let Some((_, column)) = cleared.into_iter().find(|(cleared, _)| !cleared) {
            return Err(corrupt(column));
        }
        Ok(Self {
            id,
            public_id: row.public_id.parse().map_err(|_| corrupt("public_id"))?,
            username: row.username,
            created_at: row.created_at,
            deleted_at: row.deleted_at.ok_or_else(|| corrupt("deleted_at"))?,
        })
    }
}

mod list;

#[cfg(feature = "migrations")]
pub(super) use import::{empty, insert_all};
#[cfg(all(feature = "mfa", feature = "migrations"))]
pub(crate) use list::live_ids;
pub(super) use list::{count, find_many, labels, page, page_deleted, restrict};

#[cfg(all(test, feature = "migrations"))]
mod tests;
