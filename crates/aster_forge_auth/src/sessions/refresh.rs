//! Refresh rotation on the session row ([`Sessions::refresh`]).

use std::time::Duration;

use aster_forge_db::lock::LockedOne;
use aster_forge_db::transaction::{InTransaction, with_transaction};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::entity::{self as session, Column};
use super::{IssuedSession, SessionCredential, Sessions, after, rows, whole_seconds};
use crate::accounts::{AccountStoreError, Result};
use crate::tokens::PairClaims;
use crate::tokens::{AuthTokenType, TokenClaims, TokenLifetimes};
use crate::{AccountId, AuthConnection, RefreshJti};

/// How long after a rotation a refresh with the token it replaced gets the same new pair: two
/// tabs, or a retry after a lost response, refreshing at once (47, 2026-12-09, following RFC
/// 9700's rotation guidance). After it, presenting the replaced token revokes this session only.
/// A refresh read on a clock behind the rotation's (another instance, a step back) counts as
/// inside the window, never as reuse: the window grows by that skew, which instances' clocks keep
/// small.
pub const REFRESH_REUSE_GRACE: Duration = Duration::from_secs(10);

/// What [`Sessions::refresh`] did.
#[derive(Debug)]
#[must_use]
pub enum Refresh {
    /// The session's tokens: a new pair, or within [`REFRESH_REUSE_GRACE`] of the rotation the
    /// same pair again.
    Rotated(IssuedSession),
    /// Refused; the client signs in again.
    Refused(RefreshRefusal),
}

/// Why [`Sessions::refresh`] refused, for logs and metrics; the client sees one answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshRefusal {
    /// Not a valid refresh token, or expired.
    Invalid,
    /// The session is gone, revoked or expired, its version moved, or the account may no longer
    /// sign in.
    Ended,
    /// A refresh token the session replaced more than [`REFRESH_REUSE_GRACE`] ago, or never
    /// had: this session is now revoked, the account's other sessions are untouched.
    Reused,
}

impl RefreshRefusal {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Ended => "ended",
            Self::Reused => "reused",
        }
    }
}

impl Sessions {
    /// Rotates the session of `refresh_token`, in a transaction of its own: verifies the token,
    /// locks the account, then the session row (`FOR UPDATE`), and decides under both locks.
    ///
    /// | The token's id is | Answer |
    /// |---|---|
    /// | the current one | a new pair living `lifetimes`; the old id becomes the previous one |
    /// | the previous one, within [`REFRESH_REUSE_GRACE`] of the rotation | the current pair again (the same claims, re-signed) |
    /// | the previous one later, or any other | [`RefreshRefusal::Reused`]: this session is revoked |
    ///
    /// A session that is gone, revoked or expired, whose version moved, or whose account may no
    /// longer sign in is [`RefreshRefusal::Ended`]. The session keeps its sign-in time and
    /// restriction.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Signing`], [`AccountStoreError::CorruptRow`],
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`]; nothing was written.
    pub async fn refresh(&self, refresh_token: &str, lifetimes: TokenLifetimes) -> Result<Refresh> {
        // Verify.
        let Ok(verified) = self
            .tokens()
            .verifier
            .verify(refresh_token, AuthTokenType::Refresh)
        else {
            return Ok(refused(RefreshRefusal::Invalid));
        };
        let claims = verified.into_claims();
        let Some(presented) = claims.jti.clone() else {
            return Ok(refused(RefreshRefusal::Invalid));
        };
        // Look up outside, lock first inside.
        let Some(found) = session::Entity::find_by_id(claims.sid.as_str().to_owned())
            .one(self.db())
            .await?
        else {
            return Ok(refused(RefreshRefusal::Ended));
        };
        let account = AccountId::new(found.account_id);
        with_transaction(&AuthConnection::new(self.db()), async |auth| {
            self.refresh_locked(&auth.transaction(), account, &claims, &presented, lifetimes)
                .await
        })
        .await
    }

    /// Locks the account, then the session row, and decides under both locks.
    async fn refresh_locked(
        &self,
        txn: &impl InTransaction,
        account: AccountId,
        claims: &TokenClaims,
        presented: &RefreshJti,
        lifetimes: TokenLifetimes,
    ) -> Result<Refresh> {
        // Lock.
        let Some((account, now)) = crate::accounts::rows::lock(txn, self.clock(), account).await?
        else {
            return Ok(refused(RefreshRefusal::Ended));
        };
        let LockedOne::Found(row) = rows::lock(txn, &claims.sid).await? else {
            return Ok(refused(RefreshRefusal::Ended));
        };
        let row = row.into_row();
        if !rows::is_live(&row, &account, now)
            || claims.sub != account.public_id()
            || claims.session_version != account.session_version()
        {
            return Ok(refused(RefreshRefusal::Ended));
        }
        let corrupt = |column| AccountStoreError::CorruptRow {
            account: account.id(),
            column,
        };
        // A refresh token names only a browser session: the store signs no other.
        let Some(SessionCredential::Browser) = rows::credential_of(&row.kind) else {
            return Err(corrupt("kind"));
        };
        let current = rows::current_pair(&row).ok_or_else(|| corrupt("current_refresh_jti"))?;
        let restriction =
            rows::restriction_of(&row.restriction).ok_or_else(|| corrupt("restriction"))?;
        let pair = PairOf {
            account: &account,
            session: &claims.sid,
            restriction,
        };
        // Judge reuse and grace, then rotate, sign again or revoke.
        match judge(&row, &current, presented, now) {
            Step::Rotate => {
                self.rotate(txn, &row, &current, &pair, now, lifetimes)
                    .await
            }
            Step::Again => {
                let tokens = self
                    .tokens()
                    .signer
                    .sign_pair(&pair.claims(
                        current.jti,
                        current.issued_at,
                        current.access_expires_at,
                        row.refresh_expires_at,
                    ))
                    .map_err(AccountStoreError::Signing)?;
                aster_forge_logging::debug!(decision = "grace", "session refreshed");
                Ok(Refresh::Rotated(IssuedSession {
                    session: claims.sid.clone(),
                    tokens,
                }))
            }
            Step::Reused => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
                )]
                session::Entity::update_many()
                    .col_expr(Column::RevokedAt, Expr::value(Some(now)))
                    .filter(Column::Id.eq(row.id.as_str()))
                    .exec(txn)
                    .await?;
                aster_forge_logging::warn!(
                    decision = "reused",
                    "a replaced refresh token was presented: the session is revoked"
                );
                Ok(refused(RefreshRefusal::Reused))
            }
        }
    }

    /// Rotates: a new pair living `lifetimes`, the presented id becomes the previous one.
    async fn rotate(
        &self,
        txn: &impl InTransaction,
        row: &session::Model,
        current: &rows::CurrentPair,
        pair: &PairOf<'_>,
        now: DateTime<Utc>,
        lifetimes: TokenLifetimes,
    ) -> Result<Refresh> {
        let issued_at = whole_seconds(now)?;
        let next = self
            .tokens()
            .signer
            .next_refresh_jti()
            .map_err(AccountStoreError::Signing)?;
        let access = after(issued_at, lifetimes.access.get::<i64>());
        let refresh = after(issued_at, lifetimes.refresh.get::<i64>());
        let tokens = self
            .tokens()
            .signer
            .sign_pair(&pair.claims(next.clone(), issued_at, access, refresh))
            .map_err(AccountStoreError::Signing)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        session::Entity::update_many()
            .col_expr(
                Column::PreviousRefreshJti,
                Expr::value(Some(current.jti.as_str().to_owned())),
            )
            .col_expr(Column::CurrentRefreshJti, Expr::value(Some(next.as_str())))
            .col_expr(Column::CurrentIssuedAt, Expr::value(Some(issued_at)))
            .col_expr(Column::CurrentAccessExpiresAt, Expr::value(Some(access)))
            .col_expr(Column::RefreshExpiresAt, Expr::value(refresh))
            .col_expr(Column::RotatedAt, Expr::value(Some(now)))
            .filter(Column::Id.eq(row.id.as_str()))
            .exec(txn)
            .await?;
        aster_forge_logging::debug!(decision = "rotated", "session refreshed");
        Ok(Refresh::Rotated(IssuedSession {
            session: pair.session.clone(),
            tokens,
        }))
    }
}

/// What a refresh does with the presented token id, under the locks.
enum Step {
    /// The current id: rotate.
    Rotate,
    /// The previous id, within the grace window: the current pair again.
    Again,
    /// Any other: revoke this session.
    Reused,
}

fn judge(
    row: &session::Model,
    current: &rows::CurrentPair,
    presented: &RefreshJti,
    now: DateTime<Utc>,
) -> Step {
    if presented == &current.jti {
        return Step::Rotate;
    }
    let grace = TimeDelta::from_std(REFRESH_REUSE_GRACE).unwrap_or(TimeDelta::zero());
    let within_grace = row.previous_refresh_jti.as_deref() == Some(presented.as_str())
        && row.rotated_at.is_some_and(|rotated| {
            // A wall-clock difference can be negative (this instance's clock behind the one that
            // rotated, or stepped back): it saturates to zero, inside the window.
            now.signed_duration_since(rotated).max(TimeDelta::zero()) <= grace
        });
    if within_grace {
        Step::Again
    } else {
        Step::Reused
    }
}

/// What every pair of one session carries.
pub(super) struct PairOf<'a> {
    pub(super) account: &'a crate::accounts::Account,
    pub(super) session: &'a crate::SessionId,
    pub(super) restriction: crate::tokens::Restriction,
}

impl PairOf<'_> {
    pub(super) fn claims(
        &self,
        refresh_jti: RefreshJti,
        issued_at: DateTime<Utc>,
        access: DateTime<Utc>,
        refresh: DateTime<Utc>,
    ) -> PairClaims {
        PairClaims {
            subject: self.account.public_id(),
            session: self.session.clone(),
            version: self.account.session_version(),
            restriction: self.restriction,
            refresh_jti,
            issued_at: issued_at.timestamp(),
            access_expires_at: access.timestamp(),
            refresh_expires_at: refresh.timestamp(),
        }
    }
}

fn refused(refusal: RefreshRefusal) -> Refresh {
    aster_forge_logging::debug!(refusal = refusal.as_str(), "session refresh refused");
    Refresh::Refused(refusal)
}
