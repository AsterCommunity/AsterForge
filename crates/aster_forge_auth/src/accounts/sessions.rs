//! Sessions in a Forge-owned table ([`Sessions`]): issued from a completed sign-in, checked on
//! every request, refreshed, revoked and listed by the kernel alone.

use std::num::NonZeroU32;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _, QueryOrder as _, Set,
};

use super::error::{AccountStoreError, Result};
use super::held::Held;
use super::model::Account;
use super::sign_in::SignedIn;
use crate::account::stage;
use crate::jwt::PairClaims;
use crate::{
    ACCOUNTS_DOMAIN, AccountId, AuthTokenPair, AuthTokenType, JwtSigner, JwtVerifier, Restriction,
    SessionId, SessionVersion, TokenLifetimes,
};

mod cleanup;
pub(super) mod entity;
mod refresh;
pub(super) mod rows;

pub use refresh::{REFRESH_REUSE_GRACE, Refresh, RefreshRefusal};

use entity::Column;

/// What signs and verifies the session tokens: the signer only this store uses, and the verifier
/// of access and refresh tokens.
#[derive(Clone, Debug)]
pub struct SessionTokens {
    signer: JwtSigner,
    verifier: JwtVerifier,
}

impl SessionTokens {
    /// The signer and verifier of one domain and key.
    #[must_use]
    pub const fn new(signer: JwtSigner, verifier: JwtVerifier) -> Self {
        Self { signer, verifier }
    }
}

/// The `aster_forge_auth_sessions` table (feature `accounts`): every session of an account,
/// written only here and by the account's locks.
///
/// - **Issued only from a completed sign-in** ([`Self::issue_in`] takes the [`SignedIn`]): a token
///   always has a session row behind it, and products never sign one.
/// - **Checked on every request** ([`Self::live`]): the session row and its account in one read,
///   so a session revoked on its own, ended by a version bump, or of an account that may no longer
///   sign in stops at its next request. Session proofs come only from its answer.
/// - **Refreshed on its row** ([`Self::refresh`], [`REFRESH_REUSE_GRACE`]).
/// - **Revoked** one at a time, all others, this one ([`Self::revoke_in`],
///   [`Self::revoke_others_in`], [`Self::sign_out_in`]); a version bump revokes every live row.
/// - **Listed** for the product's device list ([`Self::list_in`]); the product keeps its own
///   extras (address, user agent, last seen) in a table keyed by the `sid`.
///
/// It is a `ForgeStore` of the accounts domain, built from the same `ForgeReady` as the
/// [`AccountStore`](super::AccountStore).
#[derive(Clone)]
pub struct Sessions {
    db: DatabaseConnection,
    clock: Clock,
    tokens: SessionTokens,
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Sessions").finish_non_exhaustive()
    }
}

impl ForgeStore for Sessions {
    const DOMAIN: ReverseDns = ACCOUNTS_DOMAIN;
    type Config = SessionTokens;

    fn tables() -> Vec<TableSpec> {
        super::rows::tables()
    }

    fn assemble(proof: Verified<Self>, tokens: SessionTokens) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock, tokens }
    }
}

/// A new session: its `sid`, for the product's extras row, and its tokens.
#[derive(Debug)]
#[must_use = "hand the tokens to the client"]
pub struct IssuedSession {
    session: SessionId,
    tokens: AuthTokenPair,
}

impl IssuedSession {
    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// Its tokens.
    #[must_use]
    pub fn into_tokens(self) -> AuthTokenPair {
        self.tokens
    }
}

/// An access token checked against its live session row ([`Sessions::live`]): the only source of
/// a session proof.
#[derive(Debug)]
pub struct LiveRequest {
    account: Account,
    session: SessionId,
    restriction: Restriction,
}

impl LiveRequest {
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

    /// The session's restriction.
    #[must_use]
    pub const fn restriction(&self) -> Restriction {
        self.restriction
    }

    pub(super) fn parts(&self) -> (&Account, &SessionId, Restriction) {
        (&self.account, &self.session, self.restriction)
    }
}

/// A session [`AccountStore::lock_session`](super::AccountStore::lock_session) found live under
/// the account's lock, in this transaction: the witness a product's insert of anything that gives
/// access (a passkey, an app password, a share) takes, and what [`Sessions::revoke_others_in`] and
/// [`Sessions::sign_out_in`] act for. Only the kernel makes one, and it can't leave the
/// transaction's callback.
#[derive(Debug)]
pub struct LiveSession<'t> {
    account: AccountId,
    session: SessionId,
    version: SessionVersion,
    held: std::marker::PhantomData<&'t ()>,
}

impl LiveSession<'_> {
    pub(super) const fn new(
        account: AccountId,
        session: SessionId,
        version: SessionVersion,
    ) -> Self {
        Self {
            account,
            session,
            version,
            held: std::marker::PhantomData,
        }
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.account
    }

    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// The version it was checked at.
    #[must_use]
    pub const fn version(&self) -> SessionVersion {
        self.version
    }
}

/// One live session, for the product's device list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// The session.
    pub session: SessionId,
    /// When its user last proved who they are.
    pub signed_in_at: DateTime<Utc>,
    /// When it was issued.
    pub created_at: DateTime<Utc>,
    /// When it ends unless refreshed.
    pub refresh_expires_at: DateTime<Utc>,
}

/// The same instant, at whole seconds: the times a token carries.
pub(super) fn whole_seconds(at: DateTime<Utc>) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(at.timestamp(), 0).ok_or(AccountStoreError::Clock(
        aster_forge_utils::time::TimestampProblem::BeforeYear1000,
    ))
}

/// `at` plus a token lifetime of `seconds` (at most a year, far inside chrono's range).
pub(super) fn after(at: DateTime<Utc>, seconds: i64) -> DateTime<Utc> {
    at + TimeDelta::seconds(seconds)
}

impl Sessions {
    /// Issues a session for `signed_in`, in its transaction: inserts the session row (signed in
    /// now, the clock read after the account's lock; the restriction from the account) and signs
    /// its first pair, living `lifetimes`. Hands back the lock, for the product's extras row.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Signing`], [`AccountStoreError::Clock`] and
    /// [`AccountStoreError::Database`]; return them so the transaction rolls back.
    pub async fn issue_in<'t>(
        &self,
        signed_in: SignedIn<'t>,
        lifetimes: TokenLifetimes,
    ) -> Result<(Held<'t, stage::Mfa>, IssuedSession)> {
        let held = signed_in.into_held();
        let now = whole_seconds(held.locked_at())?;
        let account = held.account();
        let session = SessionId::new(
            self.tokens
                .signer
                .next_refresh_jti()
                .map_err(AccountStoreError::Signing)?
                .as_str(),
        )
        .map_err(AccountStoreError::Signing)?;
        let refresh_jti = self
            .tokens
            .signer
            .next_refresh_jti()
            .map_err(AccountStoreError::Signing)?;
        let restriction = rows::restriction_for(account);
        let access_expires_at = after(now, lifetimes.access.get::<i64>());
        let refresh_expires_at = after(now, lifetimes.refresh.get::<i64>());
        let claims = PairClaims {
            subject: account.public_id(),
            session: session.clone(),
            version: account.session_version(),
            restriction,
            refresh_jti: refresh_jti.clone(),
            issued_at: now.timestamp(),
            access_expires_at: access_expires_at.timestamp(),
            refresh_expires_at: refresh_expires_at.timestamp(),
        };
        let tokens = self
            .tokens
            .signer
            .sign_pair(&claims)
            .map_err(AccountStoreError::Signing)?;
        entity::Entity::insert(entity::ActiveModel {
            id: Set(session.as_str().to_owned()),
            account_id: Set(account.id().get()),
            session_version: Set(version_column(account.session_version())),
            restriction: Set(rows::restriction_name(restriction).to_owned()),
            signed_in_at: Set(now),
            created_at: Set(now),
            refresh_expires_at: Set(refresh_expires_at),
            revoked_at: Set(None),
            current_refresh_jti: Set(refresh_jti.as_str().to_owned()),
            current_issued_at: Set(now),
            current_access_expires_at: Set(access_expires_at),
            previous_refresh_jti: Set(None),
            rotated_at: Set(None),
        })
        .exec_without_returning(&held.auth().transaction())
        .await?;
        aster_forge_logging::debug!(
            restriction = rows::restriction_name(restriction),
            "session issued"
        );
        Ok((held, IssuedSession { session, tokens }))
    }

    /// The live session of `access_token`: the token verified as an access token, then its session
    /// row and its account read together. `None` for an invalid or expired token, a session that
    /// is gone, revoked or expired, a version that moved, or an account that may no longer sign
    /// in. Session proofs ([`SessionProof`](super::SessionProof) and the restricted kinds) are built
    /// from its answer only. Call it on every authenticated request.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`], [`AccountStoreError::Clock`] and
    /// [`AccountStoreError::Database`].
    pub async fn live(&self, access_token: &str) -> Result<Option<LiveRequest>> {
        let Ok(verified) = self
            .tokens
            .verifier
            .verify(access_token, AuthTokenType::Access)
        else {
            return Ok(None);
        };
        let claims = verified.into_claims();
        let Some(row) = entity::Entity::find_by_id(claims.sid.as_str().to_owned())
            .one(&self.db)
            .await?
        else {
            return Ok(None);
        };
        let Some(account) = super::rows::find(&self.db, AccountId::new(row.account_id)).await?
        else {
            return Ok(None);
        };
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)?;
        let Some(restriction) = rows::restriction_of(&row.restriction) else {
            return Ok(None);
        };
        if !rows::is_live(&row, &account, now)
            || claims.sub != account.public_id()
            || claims.session_version != account.session_version()
        {
            return Ok(None);
        }
        Ok(Some(LiveRequest {
            account,
            session: claims.sid,
            restriction,
        }))
    }

    /// Revokes `session` of the account `held` locks (sign out one device). Returns whether a
    /// live session was revoked.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_in<S>(&self, held: &Held<'_, S>, session: &SessionId) -> Result<bool> {
        let revoked = entity::Entity::update_many()
            .col_expr(
                Column::RevokedAt,
                sea_orm::sea_query::Expr::value(Some(held.locked_at())),
            )
            .filter(Column::Id.eq(session.as_str()))
            .filter(Column::AccountId.eq(held.account().id().get()))
            .filter(Column::RevokedAt.is_null())
            .exec(&held.auth().transaction())
            .await?;
        Ok(revoked.rows_affected == 1)
    }

    /// Revokes every other live browser session of the account (sign out other devices).
    /// Returns how many.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_others_in<S>(
        &self,
        held: &Held<'_, S>,
        live: &LiveSession<'_>,
    ) -> Result<u64> {
        rows::revoke_live(
            &held.auth().transaction(),
            held.account().id(),
            held.locked_at(),
            Some(live.session()),
        )
        .await
    }

    /// Revokes the session `live` acts for (sign out). Returns whether it was live.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn sign_out_in<S>(&self, held: &Held<'_, S>, live: &LiveSession<'_>) -> Result<bool> {
        self.revoke_in(held, live.session()).await
    }

    /// The live sessions of `account`, newest first, for the product's device list.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`].
    pub async fn list_in(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        account: AccountId,
    ) -> Result<Vec<SessionInfo>> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)?;
        let rows = entity::Entity::find()
            .filter(Column::AccountId.eq(account.get()))
            .filter(Column::RevokedAt.is_null())
            .filter(Column::RefreshExpiresAt.gt(now))
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .all(conn)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(SessionInfo {
                    session: SessionId::new(row.id).ok()?,
                    signed_in_at: row.signed_in_at,
                    created_at: row.created_at,
                    refresh_expires_at: row.refresh_expires_at,
                })
            })
            .collect())
    }

    /// Deletes up to `limit` ended sessions (revoked or expired), in id order, in batches each
    /// committed on its own. It deletes only rows it can lock: a batch selects them `FOR UPDATE
    /// SKIP LOCKED` (`PostgreSQL`, `MySQL`; `SQLite` serializes writers), then deletes them by key,
    /// so it never waits for a revoke or a version bump, which touch only live rows. Returns how
    /// many it deleted.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`]; batches deleted before
    /// an error stay deleted.
    pub async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        cleanup::delete_expired(&self.db, &self.clock, limit).await
    }

    pub(super) const fn tokens(&self) -> &SessionTokens {
        &self.tokens
    }

    pub(super) const fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    pub(super) const fn clock(&self) -> &Clock {
        &self.clock
    }
}

/// The stored form of a session version.
pub(super) fn version_column(version: SessionVersion) -> i64 {
    i64::try_from(version.value()).unwrap_or(i64::MAX)
}
