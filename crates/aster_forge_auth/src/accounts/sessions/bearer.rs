//! Bearer sessions: a launcher's opaque token, of which the session row keeps only the hash
//! ([`Sessions::issue_bearer_in`]).

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, QuerySelect as _, Set};

use super::entity::{self as session, Column};
use super::{SessionCredential, Sessions, after, rows, version_column};
use crate::account::stage;
use crate::accounts::error::{AccountStoreError, Result};
use crate::accounts::held::Held;
use crate::accounts::model::Account;
use crate::accounts::sign_in::SignedIn;
use crate::{AccountId, BearerSessions, Restriction, SessionId, TokenLifetime};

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
#[derive(Debug)]
pub struct BearerRequest {
    account: Account,
    session: SessionId,
    restriction: Restriction,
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

    /// The session's restriction, fixed at issue.
    #[must_use]
    pub const fn restriction(&self) -> Restriction {
        self.restriction
    }
}

impl Sessions {
    /// Issues a bearer session (a launcher's) for `signed_in`, in its transaction: inserts the
    /// session row with the hash of a new token, living `lifetime` (the clock read after the
    /// account's lock; the restriction from the account), then revokes the account's oldest live
    /// bearer sessions beyond `keep`, newest rotation or issue first. Hands back the lock, for the
    /// product's extras row.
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
    ) -> Result<(Held<'t, stage::Mfa>, IssuedBearer)> {
        let held = signed_in.into_held();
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
        let restriction = rows::restriction_for(account);
        session::Entity::insert(session::ActiveModel {
            id: Set(session.as_str().to_owned()),
            account_id: Set(account.id().get()),
            session_version: Set(version_column(account)?),
            restriction: Set(rows::restriction_name(restriction).to_owned()),
            signed_in_at: Set(now),
            created_at: Set(now),
            refresh_expires_at: Set(after(now, lifetime.get::<i64>())),
            revoked_at: Set(None),
            kind: Set(rows::credential_name(SessionCredential::Bearer).to_owned()),
            token_hash: Set(Some(hash_of(token.as_str()))),
            current_refresh_jti: Set(None),
            current_issued_at: Set(None),
            current_access_expires_at: Set(None),
            previous_refresh_jti: Set(None),
            rotated_at: Set(None),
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
        Ok((held, IssuedBearer { session, token }))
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
        let Some(row) = session::Entity::find()
            .filter(Column::TokenHash.eq(hash_of(token)))
            .one(self.db())
            .await?
        else {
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
        };
        if rows::credential_of(&row.kind) != Some(SessionCredential::Bearer) {
            return Err(corrupt("kind"));
        }
        let restriction =
            rows::restriction_of(&row.restriction).ok_or_else(|| corrupt("restriction"))?;
        if !rows::is_live(&row, &account, now) {
            return Ok(None);
        }
        let session = SessionId::new(row.id).map_err(|_| corrupt("id"))?;
        Ok(Some(BearerRequest {
            account,
            session,
            restriction,
        }))
    }

    /// Rotates the bearer session of `token` of the account `held` locks (a launcher's refresh):
    /// under the lock, the row found by the token's hash and locked (`FOR UPDATE`) gets a new
    /// token living `lifetime` from now and keeps its `sid`; the old token stops. `None`, with
    /// nothing written, when the token is unknown or already rotated (of two refreshes of one
    /// token, the second), of another account, or its session is not live.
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
        let txn = held.auth().transaction();
        let presented = hash_of(token);
        let LockedOne::Found(row) = session::Entity::find()
            .filter(Column::TokenHash.eq(presented.as_str()))
            .one_for_update(&txn)
            .await?
        else {
            return Ok(None);
        };
        let row = row.into_row();
        let now = held.locked_at();
        if rows::credential_of(&row.kind) != Some(SessionCredential::Bearer)
            || !rows::is_live(&row, held.account(), now)
        {
            return Ok(None);
        }
        let session =
            SessionId::new(row.id.as_str()).map_err(|_| AccountStoreError::CorruptRow {
                account: held.account().id(),
                column: "id",
            })?;
        let next = BearerToken::generate();
        session::Entity::update_many()
            .col_expr(Column::TokenHash, Expr::value(Some(hash_of(next.as_str()))))
            .col_expr(
                Column::RefreshExpiresAt,
                Expr::value(after(now, lifetime.get::<i64>())),
            )
            .col_expr(Column::RotatedAt, Expr::value(Some(now)))
            .filter(Column::Id.eq(row.id.as_str()))
            .filter(Column::TokenHash.eq(presented.as_str()))
            .exec(&txn)
            .await?;
        aster_forge_logging::debug!("bearer session rotated");
        Ok(Some(IssuedBearer {
            session,
            token: next,
        }))
    }

    /// Revokes every live bearer session of the account `held` locks (a launcher's sign out);
    /// browser sessions stay, and the version does not move. Returns how many.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_bearers_in<S>(&self, held: &Held<'_, S>) -> Result<u64> {
        rows::revoke_live(
            &held.auth().transaction(),
            held.account().id(),
            held.locked_at(),
            rows::LiveOf::Bearer,
        )
        .await
    }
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
        .filter(Column::RevokedAt.is_null())
        .filter(Column::RefreshExpiresAt.gt(now))
        .into_tuple()
        .all(txn)
        .await?;
    if live.len() <= keep {
        return Ok(0);
    }
    // Newest first, by the latest rotation or the issue.
    live.sort_by(
        |(a_id, a_created, a_rotated), (b_id, b_created, b_rotated)| {
            let latest = |created: &DateTime<Utc>, rotated: &Option<DateTime<Utc>>| {
                rotated.unwrap_or(*created)
            };
            latest(b_created, b_rotated)
                .cmp(&latest(a_created, a_rotated))
                .then_with(|| b_id.cmp(a_id))
        },
    );
    let beyond: Vec<String> = live.into_iter().skip(keep).map(|(id, ..)| id).collect();
    let revoked = session::Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::value(Some(now)))
        .filter(Column::Id.is_in(beyond))
        .filter(Column::RevokedAt.is_null())
        .exec(txn)
        .await?;
    Ok(revoked.rows_affected)
}
