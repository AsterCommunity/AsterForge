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

use crate::accounts::entity::pending_sign_in as entity;
use crate::cookies::{CookieHeaders, CookieIntent, CookieKind};

/// How long a sign-in waits for its second factor after the first passed.
pub const PENDING_SIGN_IN_LIFETIME: Duration = Duration::from_mins(5);

/// The pending sign-ins one account keeps: starting one more deletes the oldest beyond these, so
/// someone who knows the password can't grow the table between cleanups. The token of a deleted
/// one then continues nothing
/// ([`ContinuedLock::SignInAgain`](crate::sign_in::ContinuedLock::SignInAgain)).
pub const PENDING_SIGN_INS_KEPT: usize = 5;

/// The pending sign-in's browser cookie: one per sign-in waiting, living
/// [`PENDING_SIGN_IN_LIFETIME`], named after the sign-in's id.
pub(crate) const PENDING_SIGN_IN: CookieKind =
    CookieKind::new("pending-sign-in", PENDING_SIGN_IN_LIFETIME);

/// A sign-in waiting for its second factor (`SignInDecision::SecondFactorNeeded`, feature
/// `mfa`): its id, for the product's extras row, and the cookie that carries its token
/// ([`Self::cookie`]), which only that browser brings back; the kernel keeps only the token's
/// SHA-256. Its `Debug` hides the token.
///
/// **The id is no secret**: it names the sign-in for the product's extras and logs, and never
/// stands in for the token. Only the token continues the sign-in.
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

    /// The cookie that carries the token to the browser: render it with the product's
    /// `CookieTransport` and copy it onto the response. The browser brings it back with the code
    /// ([`Sessions::find_pending`](super::Sessions::find_pending)).
    #[must_use]
    pub fn cookie(&self) -> CookieIntent {
        PENDING_SIGN_IN.set(&self.id, &self.token)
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

/// A pending sign-in found by its token
/// ([`Sessions::find_pending`](super::Sessions::find_pending)),
/// before any transaction: what
/// [`AccountStore::continue_sign_in`](crate::accounts::AccountStore::continue_sign_in)
/// locks. Finding it decides nothing; the continuation locks the account, then the row, and checks
/// again.
pub struct PendingLookup {
    pub(crate) id: String,
    pub(crate) account: crate::AccountId,
    pub(crate) token_hash: String,
    clear: CookieIntent,
}

impl PendingLookup {
    /// The cookie that clears this sign-in's cookie from the browser: render it and copy it onto
    /// the response of every answer that ends the sign-in (signed in, "sign in again", a refusal
    /// that starts over). The product's one step here: skipped, the cookie still ends with its
    /// sign-in, at most [`PENDING_SIGN_IN_LIFETIME`] later, and continues nothing once its row is
    /// gone.
    #[must_use]
    pub fn clear_cookie(&self) -> CookieIntent {
        self.clear.clone()
    }
}

impl std::fmt::Debug for PendingLookup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingLookup")
            .field("id", &self.id)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

/// The hash a pending sign-in's token is stored and looked up by.
fn hash_of(token: &str) -> String {
    aster_forge_crypto::sha256_hex(token.as_bytes())
}

/// Starts a pending sign-in of `account` at its version, at `now`, opened as `origin` says, in
/// `txn` (the account is held),
/// then deletes the account's oldest pending sign-ins beyond [`PENDING_SIGN_INS_KEPT`].
#[cfg(feature = "mfa")]
pub(crate) async fn start(
    txn: &impl InTransaction,
    account: &crate::accounts::Account,
    now: DateTime<Utc>,
    origin: crate::accounts::lifecycle::SessionOrigin,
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
        opened_by_reset: Set(origin == crate::accounts::lifecycle::SessionOrigin::PasswordReset),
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        entity::Entity::delete_many()
            .filter(entity::Column::Id.is_in(older))
            .exec(txn)
            .await?;
    }
    Ok(pending)
}

/// The pending sign-in of one of the request's pending sign-in cookies (the last ones, newest
/// last: the first that names a row), read without a lock on `conn`.
pub(crate) async fn find(
    conn: &impl ConnectionTrait,
    cookies: CookieHeaders<'_>,
) -> Result<Option<PendingLookup>, sea_orm::DbErr> {
    for cookie in cookies.of(PENDING_SIGN_IN).iter().rev() {
        let token_hash = hash_of(cookie.value());
        if let Some(row) = entity::Entity::find()
            .filter(entity::Column::TokenHash.eq(token_hash.as_str()))
            .one(conn)
            .await?
        {
            return Ok(Some(PendingLookup {
                id: row.id,
                account: crate::AccountId::new(row.account_id),
                token_hash,
                clear: cookie.clear(),
            }));
        }
    }
    Ok(None)
}

/// Locks the pending sign-in `id`, after its account's lock.
pub(crate) async fn lock<'t>(
    txn: &'t impl InTransaction,
    id: &str,
) -> Result<LockedOne<'t, entity::Model>, sea_orm::DbErr> {
    entity::Entity::find_by_id(id.to_owned())
        .one_for_update(txn)
        .await
}

/// Deletes the pending sign-in `id`: it completed.
pub(crate) async fn delete(txn: &impl InTransaction, id: &str) -> Result<(), sea_orm::DbErr> {
    entity::Entity::delete_by_id(id.to_owned())
        .exec(txn)
        .await?;
    Ok(())
}
