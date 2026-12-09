//! Pending sign-ins: a first factor passed, the second factor awaited in a later request
//! ([`PENDING_SIGN_IN_LIFETIME`]). The kernel writes the row when the second-factor step asks for
//! a code, and continues the sign-in from its token alone.

use std::time::Duration;

#[cfg(feature = "mfa")]
use aster_forge_db::DbError;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
#[cfg(feature = "mfa")]
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _};
#[cfg(feature = "mfa")]
use sea_orm::{QueryOrder as _, QuerySelect as _, Set};

pub(super) mod entity;

/// How long a sign-in waits for its second factor after the first passed.
pub const PENDING_SIGN_IN_LIFETIME: Duration = Duration::from_mins(5);

/// The pending sign-ins one account keeps: starting one more deletes the oldest beyond these, so
/// someone who knows the password can't grow the table between cleanups.
pub const PENDING_SIGN_INS_KEPT: usize = 5;

/// A sign-in waiting for its second factor (`SignInDecision::SecondFactorNeeded`, feature
/// `mfa`): its id, for the product's extras row, and its token, shown to the client once. Carry
/// the token in a `__Host-` cookie bound to the browser, not in the URL or the body; the kernel
/// keeps only its SHA-256. Its `Debug` hides the token.
#[cfg(feature = "mfa")]
pub struct PendingToken {
    id: String,
    token: String,
}

#[cfg(feature = "mfa")]
impl PendingToken {
    /// The pending sign-in's id, for the product's extras row.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The token, for the client.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

#[cfg(feature = "mfa")]
impl std::fmt::Debug for PendingToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingToken")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The hash a pending sign-in's token is stored and looked up by.
pub(super) fn hash_of(token: &str) -> String {
    aster_forge_crypto::sha256_hex(token.as_bytes())
}

/// Starts a pending sign-in of `account` at its version, at `now`, in `txn` (the account is held),
/// then deletes the account's oldest pending sign-ins beyond [`PENDING_SIGN_INS_KEPT`].
#[cfg(feature = "mfa")]
pub(super) async fn start(
    txn: &impl InTransaction,
    account: &super::Account,
    now: DateTime<Utc>,
) -> Result<PendingToken, DbError> {
    // Read from a signed 64-bit column and never moved past it: the error is unreachable short of
    // a corrupt row.
    let version = i64::try_from(account.session_version().value()).map_err(|_| {
        DbError::from(sea_orm::DbErr::Custom(
            "the account's session version does not fit its column".to_owned(),
        ))
    })?;
    let account = account.id();
    let pending = PendingToken {
        id: aster_forge_utils::id::new_short_token(),
        token: aster_forge_utils::id::new_short_token(),
    };
    let lifetime = chrono::TimeDelta::from_std(PENDING_SIGN_IN_LIFETIME).unwrap_or_default();
    entity::Entity::insert(entity::ActiveModel {
        id: Set(pending.id.clone()),
        token_hash: Set(hash_of(&pending.token)),
        account_id: Set(account.get()),
        session_version: Set(version),
        created_at: Set(now),
        expires_at: Set(now + lifetime),
    })
    .exec_without_returning(txn)
    .await?;
    // At most one more than the cap, so all of them: `OFFSET` without `LIMIT` is no SQL on
    // `SQLite` or `MySQL`.
    let older: Vec<String> = entity::Entity::find()
        .select_only()
        .column(entity::Column::Id)
        .filter(entity::Column::AccountId.eq(account.get()))
        .order_by_desc(entity::Column::CreatedAt)
        .order_by_desc(entity::Column::Id)
        .into_tuple()
        .all(txn)
        .await?
        .into_iter()
        .skip(PENDING_SIGN_INS_KEPT)
        .collect();
    if !older.is_empty() {
        entity::Entity::delete_many()
            .filter(entity::Column::Id.is_in(older))
            .exec(txn)
            .await?;
    }
    Ok(pending)
}

/// The pending sign-in of `token`, read without a lock.
pub(super) async fn find(
    conn: &impl ConnectionTrait,
    token: &str,
) -> Result<Option<entity::Model>, sea_orm::DbErr> {
    entity::Entity::find()
        .filter(entity::Column::TokenHash.eq(hash_of(token)))
        .one(conn)
        .await
}

/// Locks the pending sign-in `id`, after its account's lock.
pub(super) async fn lock<'t>(
    txn: &'t impl InTransaction,
    id: &str,
) -> Result<LockedOne<'t, entity::Model>, sea_orm::DbErr> {
    entity::Entity::find_by_id(id.to_owned())
        .one_for_update(txn)
        .await
}

/// Deletes the pending sign-in `id`: it completed.
pub(super) async fn delete(txn: &impl InTransaction, id: &str) -> Result<(), sea_orm::DbErr> {
    entity::Entity::delete_by_id(id.to_owned())
        .exec(txn)
        .await?;
    Ok(())
}
