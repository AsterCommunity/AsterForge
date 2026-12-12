//! Every statement on `aster_forge_auth_accounts`. The entity is private to this module, so no
//! other code can read the table without going through [`live`]: a deleted account is invisible
//! to every lookup and lock. The taken-key check of [`insert`], [`lock_deleted`]
//! (the purge's lock, which holds deleted accounts only), [`lock_unheld`] (the session cleanup's
//! lock, which reads ids only), the page of deleted accounts and the labels for history are the
//! only reads that see one.

use aster_forge_db::clock::Clock;
#[cfg(feature = "flows")]
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::lock::{Inserted, LockedOne, LockingSelect as _, insert_locked};
use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::InTransaction;
#[cfg(feature = "external")]
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _, QuerySelect as _,
    QueryTrait as _, Select, Set,
};

use super::error::{AccountStoreError, Result};
use super::lifecycle::{Password, PasswordChangeDue};
use super::model::{Account, AccountStatus, DeletedAccount, EmailStanding, LoginAccount, NewRow};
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

/// The condition on the sessions table that a session's account is live, may sign in
/// ([`Account::may_sign_in`]: active, and of a standing [`StandingKind::may_sign_in`] lets in,
/// listed from that rule) and is still at the session's
/// version: the account's half of `sessions::rows::is_live`, which reads the account with
/// [`find`], as one semi-join, `(account_id, session_version) IN (SELECT id, session_version FROM
/// <live accounts that may sign in>)`.
pub(crate) fn of_accounts_at_their_version() -> SimpleExpr {
    use super::list::StandingKind;
    use crate::accounts::entity::session;
    use sea_orm::ExprTrait as _;

    let signing_in = live()
        .select_only()
        .column(Column::Id)
        .column(Column::SessionVersion)
        .filter(Column::Status.eq(AccountStatus::Active.as_str()))
        .filter(
            Column::EmailStanding.is_in(
                StandingKind::ALL
                    .iter()
                    .filter(|standing| standing.may_sign_in())
                    .map(|standing| standing.as_str()),
            ),
        )
        .into_query();
    Expr::tuple([
        Expr::col((session::Entity, session::Column::AccountId)),
        Expr::col((session::Entity, session::Column::SessionVersion)),
    ])
    .in_subquery(signing_in)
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
    let mut ids: Vec<i64> = ids.into_iter().collect();
    ids.sort_unstable();
    ids.dedup();
    let mut held = Vec::with_capacity(ids.len());
    for id in ids {
        if let LockedOne::Found(row) = Entity::find_by_id(id)
            .one_for_update_skip_locked(txn)
            .await?
        {
            held.push(row.id);
        }
    }
    Ok(held)
}

/// The id of the live account named `username`: the removal of accounts that never activated
/// finds a hold's account so. A plain read; the removal locks the account by its id next, and
/// judges it under that lock.
#[cfg(feature = "flows")]
pub(in crate::accounts) async fn live_id_named(
    conn: &impl ConnectionTrait,
    username: &str,
) -> Result<Option<AccountId>> {
    use sea_orm::QuerySelect as _;

    Ok(live()
        .select_only()
        .column(Column::Id)
        .filter(Column::Username.eq(username))
        .into_tuple::<i64>()
        .one(conn)
        .await?
        .map(AccountId::new))
}

/// Deletes the row of the live account `id` for good: the removal of an account that never
/// activated, which holds its lock and judged it under the lock. Whether it deleted the row.
#[cfg(feature = "flows")]
pub(in crate::accounts) async fn remove(txn: &impl InTransaction, id: AccountId) -> Result<bool> {
    #[expect(
        clippy::disallowed_methods,
        reason = "pending #543 PR2: auth store, #585: the never-activated account's row by id under its account lock"
    )]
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
pub(crate) async fn lock_deleted(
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
///
/// `registration_ends` is the account's registration window end ([`Account::registration_expires_at`]):
/// `Some` exactly for an account created awaiting activation.
pub(super) async fn insert(
    txn: &impl InTransaction,
    clock: &Clock,
    new: NewRow<'_>,
    registration_ends: Option<DateTime<Utc>>,
) -> Result<Insert> {
    insert_with_ids(
        txn,
        clock,
        new,
        registration_ends,
        AccountPublicId::generate,
    )
    .await
}

/// How many times [`insert`] tries, with new generated keys each time.
const INSERT_ATTEMPTS: usize = 2;

/// [`insert`], with the public ids drawn from `next_id`.
async fn insert_with_ids(
    txn: &impl InTransaction,
    clock: &Clock,
    new: NewRow<'_>,
    registration_ends: Option<DateTime<Utc>>,
    mut next_id: impl FnMut() -> AccountPublicId,
) -> Result<Insert> {
    for _ in 0..INSERT_ATTEMPTS {
        let public_id = next_id();
        let Some(inserted) = insert_locked(txn, new_row(new, public_id, registration_ends)).await?
        else {
            match taken_key(txn, new).await? {
                Some(taken) => return Ok(taken),
                // Neither the name nor the address: a generated key (the id or the public id).
                None => continue,
            }
        };
        return stamp_new(clock, new, registration_ends, public_id, inserted).await;
    }
    Err(AccountStoreError::GeneratedKeyTaken)
}

/// The row [`insert`] writes, with placeholder times.
fn new_row(
    new: NewRow<'_>,
    public_id: AccountPublicId,
    registration_ends: Option<DateTime<Utc>>,
) -> ActiveModel {
    ActiveModel {
        public_id: Set(public_id.to_string()),
        username: Set(new.username.as_str().to_owned()),
        email: Set(Some(new.email.as_str().to_owned())),
        email_standing: Set(Some(EmailStanding::from(new.standing).as_str().to_owned())),
        email_proven_at: Set(None),
        pending_email: Set(None),
        password_hash: Set(new.password.map(|hash| hash.as_str().to_owned())),
        status: Set(AccountStatus::Active.as_str().to_owned()),
        must_change_password: Set(new.must_change_password),
        session_version: Set(1),
        deleted_at: Set(None),
        created_at: Set(DateTime::UNIX_EPOCH),
        updated_at: Set(DateTime::UNIX_EPOCH),
        registration_expires_at: Set(registration_ends),
        access_review_due: Set(false),
        ..Default::default()
    }
}

/// The live account with the address `email`.
#[cfg(feature = "external")]
pub(super) async fn find_by_email(
    conn: &impl ConnectionTrait,
    email: &NormalizedEmail,
) -> Result<Option<Account>> {
    live()
        .filter(Column::Email.eq(email.as_str()))
        .one(conn)
        .await?
        .map(Account::try_from)
        .transpose()
}

/// Which of `new`'s keys a refused insert found taken: the username (any row) first, then the
/// address. `None` when neither is. Locking reads: on `MySQL` a plain one could miss a row that
/// committed after the transaction's snapshot. Shared ones: registrations with the same taken
/// address do not queue behind each other on the owner's row for the read (on `MySQL` the refused
/// insert's `ON DUPLICATE KEY UPDATE` already locked it exclusively; nothing upgrades a lock).
async fn taken_key(txn: &impl InTransaction, new: NewRow<'_>) -> Result<Option<Insert>> {
    if exists_shared(txn, Column::Username.eq(new.username.as_str())).await? {
        return Ok(Some(Insert::UsernameTaken));
    }
    let email_taken = exists_shared(txn, Column::Email.eq(new.email.as_str())).await?;
    Ok(email_taken.then_some(Insert::EmailTaken))
}

/// Whether a row matches `condition`, read with a shared lock where the backend has row locks.
pub(in crate::accounts) async fn exists_shared(
    txn: &impl InTransaction,
    condition: SimpleExpr,
) -> Result<bool> {
    Ok(Entity::find()
        .filter(condition)
        .one_for_share(txn)
        .await?
        .is_some())
}

/// Sets the times of the row [`insert`] just wrote and returns it as an account.
async fn stamp_new(
    clock: &Clock,
    new: NewRow<'_>,
    registration_ends: Option<DateTime<Utc>>,
    public_id: AccountPublicId,
    inserted: Inserted<'_, Entity>,
) -> Result<Insert> {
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
        standing: EmailStanding::from(new.standing),
        status: AccountStatus::Active,
        password: Password::of(new.password).with_change(if new.must_change_password {
            PasswordChangeDue::Required
        } else {
            PasswordChangeDue::Waived
        }),
        session_version: SessionVersion::new(1),
        created_at,
        registration_expires_at: registration_ends,
        access_review_due: false,
        pending_email: false,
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
    #[expect(
        clippy::disallowed_methods,
        reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
    )]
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
    #[expect(
        clippy::disallowed_methods,
        reason = "pending #543 PR2: auth store, #585: the held account's row by id, its address marked proven"
    )]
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

/// Sets the password of an account the transaction holds by a reset at `now`: the hash, no
/// password change due, no pending address, the address proven (an account awaiting activation leaves its window),
/// and the access review due. The session version is the caller's (`bump_session_version`).
#[cfg(feature = "flows")]
pub(super) async fn set_reset_password(
    txn: &impl InTransaction,
    id: AccountId,
    hash: &PasswordHash,
    now: DateTime<Utc>,
) -> Result<()> {
    let hash = hash.as_str().to_owned();
    KeyOrdered::rows(Entity::find_by_id(id.get()))
        .update(txn, |update| {
            update
                .col_expr(Column::PasswordHash, Expr::value(hash.clone()))
                .col_expr(Column::MustChangePassword, Expr::value(false))
                .col_expr(Column::PendingEmail, Expr::value(Option::<String>::None))
                .col_expr(
                    Column::EmailStanding,
                    Expr::value(super::list::StandingKind::Proven.as_str()),
                )
                .col_expr(Column::EmailProvenAt, Expr::value(now))
                .col_expr(
                    Column::RegistrationExpiresAt,
                    Expr::value(Option::<DateTime<Utc>>::None),
                )
                .col_expr(Column::AccessReviewDue, Expr::value(true))
                .col_expr(Column::UpdatedAt, Expr::value(now))
        })
        .await?;
    Ok(())
}

/// Clears the access review of an account the transaction holds, at `now`.
#[cfg(feature = "flows")]
pub(super) async fn clear_access_review(
    txn: &impl InTransaction,
    id: AccountId,
    now: DateTime<Utc>,
) -> Result<()> {
    KeyOrdered::rows(Entity::find_by_id(id.get()))
        .update(txn, |update| {
            update
                .col_expr(Column::AccessReviewDue, Expr::value(false))
                .col_expr(Column::UpdatedAt, Expr::value(now))
        })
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
    #[expect(
        clippy::disallowed_methods,
        reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
    )]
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
            password: Password::of(row.password_hash.as_ref()).with_change(
                if row.must_change_password {
                    PasswordChangeDue::Required
                } else {
                    PasswordChangeDue::Waived
                },
            ),
            // Versions start at 1 and only grow.
            session_version: u64::try_from(row.session_version)
                .ok()
                .filter(|version| *version >= 1)
                .map(SessionVersion::new)
                .ok_or_else(|| corrupt("session_version"))?,
            created_at: row.created_at,
            registration_expires_at: row.registration_expires_at,
            access_review_due: row.access_review_due,
            // As `AccountStore::pending_email_in` reads it: a stored value that no longer parses
            // is none.
            pending_email: row.pending_email.as_deref().is_some_and(|address| {
                aster_forge_validation::email::NormalizedEmail::parse(address).is_ok()
            }),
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

#[cfg(feature = "flows")]
pub(in crate::accounts) mod flow_writes;
mod list;
#[cfg(feature = "flows")]
pub(in crate::accounts) mod row_write;

#[cfg(feature = "migrations")]
pub(super) use import::{empty, insert_all};
#[cfg(all(feature = "mfa", feature = "migrations"))]
pub(crate) use list::live_ids;
pub(super) use list::{count, find_many, labels, page, page_deleted, restrict};

#[cfg(all(test, feature = "migrations"))]
mod tests;
