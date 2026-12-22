//! Bearer sessions: a launcher's opaque token, of which the session row keeps only the hash
//! ([`Sessions::issue_bearer_in`]).

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::{KeyOrdered, LockedOne};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QuerySelect as _, Set,
};

use super::SignedIn;
use super::entity::{self as session, Column};
use super::{Revocation, SessionCredential, Sessions, after, rows, version_column};
use crate::accounts::Account;
use crate::accounts::{AccountStoreError, CorruptValue, Result};
use crate::accounts::{Held, HoldsAccount};
use crate::sessions::BearerSessions;
use crate::stage;
use crate::tokens::{Restriction, TokenLifetime};
use crate::{AccountId, SessionId};

/// A bearer session's token, shown to the client once: 32 lowercase hex characters (122 random
/// bits). The store keeps only its SHA-256. Its `Debug` hides it.
pub struct BearerToken(String);

impl BearerToken {
    fn generate() -> Self {
        Self(aster_forge_utils::id::new_short_token())
    }

    /// The token, for the response.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The token, for the response.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for BearerToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BearerToken(..)")
    }
}

/// The hash a bearer token is stored and looked up by.
fn hash_of(token: &str) -> String {
    aster_forge_crypto::sha256_hex(token.as_bytes())
}

/// A new or rotated bearer session: its `sid`, for the product's extras row, and its token.
#[derive(Debug)]
#[must_use = "hand the token to the client"]
pub struct IssuedBearer {
    session: SessionId,
    token: BearerToken,
}

impl IssuedBearer {
    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// Its token.
    #[must_use]
    pub fn into_token(self) -> BearerToken {
        self.token
    }
}

/// A bearer token checked against its live session row ([`Sessions::bearer`]). It makes no
/// session proof: a launcher acts through the product's own protocol, never as a signed-in user.
/// A bearer session has no restriction: an account that must change its password gets none
/// ([`BearerIssue::Restricted`]).
#[derive(Debug)]
pub struct BearerRequest {
    account: Account,
    session: SessionId,
}

impl BearerRequest {
    /// The account, as read with the session.
    #[must_use]
    pub const fn account(&self) -> &Account {
        &self.account
    }

    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }
}

/// What [`Sessions::issue_bearer_in`] did.
#[derive(Debug)]
#[must_use]
pub enum BearerIssue<'t> {
    /// The new session, and the lock, for the product's extras row.
    Issued(Held<'t, stage::Mfa>, IssuedBearer),
    /// The account's sessions would be restricted (it must change its password), which a launcher
    /// can't act on: the user changes the password on the website first. Nothing was written.
    Restricted(Held<'t, stage::Mfa>, Restriction),
}

impl Sessions {
    /// Issues a bearer session (a launcher's) for `signed_in`, in its transaction: inserts the
    /// session row with the hash of a new token, living `lifetime` (the clock read after the
    /// account's lock), then revokes the account's oldest live bearer sessions beyond `keep`,
    /// newest rotation or issue first. An account whose sessions would be restricted gets none
    /// ([`BearerIssue::Restricted`]).
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Signing`] (the session id), [`AccountStoreError::CorruptRow`] and
    /// [`AccountStoreError::Database`]; return them so the transaction rolls back.
    pub async fn issue_bearer_in<'t>(
        &self,
        signed_in: SignedIn<'t>,
        lifetime: TokenLifetime,
        keep: BearerSessions,
    ) -> Result<BearerIssue<'t>> {
        let held = signed_in.into_held();
        let restriction = rows::restriction_for(held.account());
        if restriction != Restriction::None {
            return Ok(BearerIssue::Restricted(held, restriction));
        }
        let now = held.locked_at();
        let account = held.account();
        let session = SessionId::new(
            self.tokens()
                .signer
                .next_refresh_jti()
                .map_err(AccountStoreError::Signing)?
                .as_str(),
        )
        .map_err(AccountStoreError::Signing)?;
        let token = BearerToken::generate();
        let refresh_expires_at = after(now, lifetime.get::<i64>())?;
        session::Entity::insert(session::ActiveModel {
            id: Set(session.as_str().to_owned()),
            account_id: Set(account.id().get()),
            session_version: Set(version_column(account)?),
            restriction: Set(rows::restriction_name(Restriction::None).to_owned()),
            signed_in_at: Set(now),
            created_at: Set(now),
            refresh_expires_at: Set(refresh_expires_at),
            revoked_at: Set(None),
            kind: Set(rows::credential_name(SessionCredential::Bearer).to_owned()),
            token_hash: Set(Some(hash_of(token.as_str()))),
            current_refresh_jti: Set(None),
            current_issued_at: Set(None),
            current_access_expires_at: Set(None),
            previous_refresh_jti: Set(None),
            rotated_at: Set(None),
            // A launcher's session is no reset's: it never finishes the access review.
            opened_by_reset: Set(false),
        })
        .exec_without_returning(&held.auth().transaction())
        .await?;
        let revoked = revoke_beyond(
            &held.auth().transaction(),
            account.id(),
            now,
            keep.get::<usize>(),
        )
        .await?;
        aster_forge_logging::debug!(revoked, "bearer session issued");
        Ok(BearerIssue::Issued(held, IssuedBearer { session, token }))
    }

    /// The live bearer session of `token`: its row found by the token's hash, then its account.
    /// `None` for an unknown token, a session that is revoked or expired, a version that moved, or
    /// an account that may no longer sign in. Call it on every request that carries the token.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`], [`AccountStoreError::Clock`] and
    /// [`AccountStoreError::Database`].
    pub async fn bearer(&self, token: &str) -> Result<Option<BearerRequest>> {
        let row = session::Entity::find()
            .filter(Column::TokenHash.eq(hash_of(token)))
            .one(self.db())
            .await?;
        self.live_bearer(row).await
    }

    /// The live bearer session `sid`, read like [`Self::bearer`] but by its id, for a product
    /// that kept the id and not the token (a launcher's `join` that a game server's `hasJoined`
    /// checks later). A rotation keeps the id, so it answers across refreshes.
    ///
    /// It promises one thing: `Some` only for a live bearer session. `None` does not say why: the
    /// id is unknown or names a browser session, or the session is revoked or expired, its
    /// version moved (a password change, an administrator ending the sessions), or its account
    /// may no longer sign in (disabled, deleted). Call it on every check that relies on the
    /// session.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`], [`AccountStoreError::Clock`] and
    /// [`AccountStoreError::Database`].
    pub async fn bearer_by_id(&self, sid: &SessionId) -> Result<Option<BearerRequest>> {
        let row = session::Entity::find_by_id(sid.as_str().to_owned())
            .filter(Column::Kind.eq(rows::credential_name(SessionCredential::Bearer)))
            .one(self.db())
            .await?;
        self.live_bearer(row).await
    }

    /// The bearer session `row` read by [`Self::bearer`] or [`Self::bearer_by_id`], with its
    /// account, when it is live ([`rows::is_live`]): the one rule both apply.
    async fn live_bearer(&self, row: Option<session::Model>) -> Result<Option<BearerRequest>> {
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(account) =
            crate::accounts::rows::find(self.db(), AccountId::new(row.account_id)).await?
        else {
            return Ok(None);
        };
        let now = self
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)?;
        let corrupt = |column| AccountStoreError::CorruptRow {
            account: account.id(),
            column,
            problem: CorruptValue::Unwritten,
        };
        if rows::credential_of(&row.kind) != Some(SessionCredential::Bearer) {
            return Err(corrupt("kind"));
        }
        if rows::restriction_of(&row.restriction) != Some(Restriction::None) {
            return Err(corrupt("restriction"));
        }
        if !rows::is_live(&row, &account, now) {
            return Ok(None);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`SessionId::new` refuses with `AuthError::InvalidPolicy` alone, which says no more than the column does"
        )]
        let session = SessionId::new(row.id).map_err(|_| corrupt("id"))?;
        Ok(Some(BearerRequest { account, session }))
    }

    /// Rotates the bearer session of `token` of the account `held` locks (a launcher's refresh):
    /// the row gets a new token living `lifetime` from now and keeps its `sid`; the old token
    /// stops. `None`, with nothing written or locked, when the token is unknown or already rotated
    /// (of two refreshes of one token, the second), of another account, or its session is not
    /// live.
    ///
    /// The row is found by the token's hash without a lock, and locked by its key only once it is
    /// `held`'s account's: the account's lock comes before its rows, and another account's row is
    /// never locked.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`] and [`AccountStoreError::Database`]; return them so the
    /// transaction rolls back.
    pub async fn rotate_bearer_in<S>(
        &self,
        held: &Held<'_, S>,
        token: &str,
        lifetime: TokenLifetime,
    ) -> Result<Option<IssuedBearer>> {
        let presented = hash_of(token);
        let Some(row) = own_live_row(held, &presented).await? else {
            return Ok(None);
        };
        let now = held.locked_at();
        #[expect(
            clippy::map_err_ignore,
            reason = "`SessionId::new` refuses with `AuthError::InvalidPolicy` alone, which says no more than the column does"
        )]
        let session =
            SessionId::new(row.id.as_str()).map_err(|_| AccountStoreError::CorruptRow {
                account: held.account().id(),
                column: "id",
                problem: CorruptValue::Unwritten,
            })?;
        let next = BearerToken::generate();
        let refresh_expires_at = after(now, lifetime.get::<i64>())?;
        rows::update_locked(&row.id)
            .col_expr(Column::TokenHash, Expr::value(Some(hash_of(next.as_str()))))
            .col_expr(Column::RefreshExpiresAt, Expr::value(refresh_expires_at))
            .col_expr(Column::RotatedAt, Expr::value(Some(now)))
            .filter(Column::TokenHash.eq(presented.as_str()))
            .exec(&held.auth().transaction())
            .await?;
        aster_forge_logging::debug!("bearer session rotated");
        Ok(Some(IssuedBearer {
            session,
            token: next,
        }))
    }

    /// Revokes the bearer session of `token` of the account `held` locks (a launcher's
    /// invalidate): fenced on the token, so a token a concurrent refresh already replaced revokes
    /// nothing, and the rotated session stays: [`Revocation::NotLive`].
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_bearer_in<S>(&self, held: &Held<'_, S>, token: &str) -> Result<Revocation> {
        let presented = hash_of(token);
        let Some(row) = own_live_row(held, &presented).await? else {
            return Ok(Revocation::NotLive);
        };
        let revoked = rows::update_locked(&row.id)
            .col_expr(Column::RevokedAt, Expr::value(Some(held.locked_at())))
            .filter(Column::TokenHash.eq(presented.as_str()))
            .filter(Column::RevokedAt.is_null())
            .exec(&held.auth().transaction())
            .await?;
        Ok(Revocation::of(revoked.rows_affected))
    }

    /// Revokes every live bearer session of the account `held` locks: a launcher's sign out
    /// ([`Held`]), or an administrator's for the target ([`AdminHeld`](crate::accounts::AdminHeld)).
    /// Browser sessions stay, and the version does not move. Returns how many.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_bearers_in<H: HoldsAccount>(&self, held: &H) -> Result<u64> {
        rows::revoke_live(
            &held.transaction(),
            held.held().id(),
            held.read_at(),
            rows::LiveOf::Bearer,
        )
        .await
    }
}

/// The live bearer session row of the token hashed `presented`, if it is `held`'s account's:
/// read without a lock, then locked by its key (after the account's lock, like every path) and
/// checked again, so another account's row is never locked.
async fn own_live_row<S>(held: &Held<'_, S>, presented: &str) -> Result<Option<session::Model>> {
    let txn = held.auth().transaction();
    let Some(found) = session::Entity::find()
        .filter(Column::TokenHash.eq(presented))
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    if found.account_id != held.account().id().get() {
        return Ok(None);
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "`SessionId::new` refuses with `AuthError::InvalidPolicy` alone, which says no more than the column does"
    )]
    let id = SessionId::new(found.id).map_err(|_| AccountStoreError::CorruptRow {
        account: held.account().id(),
        column: "id",
        problem: CorruptValue::Unwritten,
    })?;
    let LockedOne::Found(row) = rows::lock(&txn, &id).await? else {
        return Ok(None);
    };
    let row = row.into_row();
    let own = row.token_hash.as_deref() == Some(presented)
        && rows::credential_of(&row.kind) == Some(SessionCredential::Bearer)
        && rows::is_live(&row, held.account(), held.locked_at());
    Ok(own.then_some(row))
}

/// Revokes `account`'s live bearer sessions beyond the newest `keep`, by their latest rotation
/// or issue. Returns how many.
async fn revoke_beyond(
    txn: &impl aster_forge_db::transaction::InTransaction,
    account: AccountId,
    now: DateTime<Utc>,
    keep: usize,
) -> Result<u64> {
    let mut live: Vec<(String, DateTime<Utc>, Option<DateTime<Utc>>)> = session::Entity::find()
        .select_only()
        .column(Column::Id)
        .column(Column::CreatedAt)
        .column(Column::RotatedAt)
        .filter(Column::AccountId.eq(account.get()))
        .filter(Column::Kind.eq(rows::credential_name(SessionCredential::Bearer)))
        .filter(rows::live_rows(now))
        .into_tuple()
        .all(txn)
        .await?;
    if live.len() <= keep {
        return Ok(0);
    }
    // Newest first, by the latest rotation or the issue. A rotation stamped earlier than the
    // session's issue comes from an instance whose clock runs behind, and must not sort the
    // session older than when it was issued.
    live.sort_by(
        |(a_id, a_created, a_rotated), (b_id, b_created, b_rotated)| {
            let latest = |created: &DateTime<Utc>, rotated: &Option<DateTime<Utc>>| {
                rotated.unwrap_or(*created).max(*created)
            };
            latest(b_created, b_rotated)
                .cmp(&latest(a_created, a_rotated))
                .then_with(|| b_id.cmp(a_id))
        },
    );
    let beyond: Vec<String> = live.into_iter().skip(keep).map(|(id, ..)| id).collect();
    // Several rows: in key order (#543), each still unrevoked when it is written.
    Ok(
        KeyOrdered::rows(session::Entity::find().filter(Column::Id.is_in(beyond)))
            .recheck(Condition::all().add(Column::RevokedAt.is_null()))
            .update(txn, |update| {
                update.col_expr(Column::RevokedAt, Expr::value(Some(now)))
            })
            .await?,
    )
}
