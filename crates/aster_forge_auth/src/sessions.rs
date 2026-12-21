//! Sessions in a Forge-owned table ([`Sessions`], feature `accounts`): issued from a completed
//! sign-in, checked on every request, refreshed, revoked and listed by the kernel alone; the
//! proofs of a live session an operation takes ([`SessionProof`]); and the pending sign-ins that
//! wait for their second factor between two requests ([`PendingLookup`]). Products keep their
//! per-session extras (address, user agent, last seen) in a table keyed by the session's `sid`.
//!
//! - **A first factor is not a session.** [`FirstFactor`](crate::sign_in::FirstFactor) (password,
//!   passkey) starts a sign-in only; everything a signed-in user does takes a [`SessionProof`],
//!   built only from the live
//!   session [`Sessions::live`](crate::sessions::Sessions::live) finds for the request's access
//!   token, which a refresh token, a revoked or expired session, an ended version or a restricted
//!   session never gives.
//! - **Only the kernel writes sessions.** [`Sessions::issue_in`] takes the [`SignedIn`]; the
//!   refresh rotates on the session row ([`Sessions::refresh`], [`REFRESH_REUSE_GRACE`]); a
//!   version bump revokes every live session, and [`Sessions`] revokes one, the others or this one.
//!   The locks read the session row again ([`SessionLock::Held`] gives the [`HeldSession`], the
//!   lock with its live session, that the product's inserts of anything that gives access take),
//!   and recency is judged on its sign-in time.
//!
//! Anything that gives access (a passkey, an app password, a share) is inserted under the
//! account's lock as well, or an insert authorised before a password reset lands after it:
//!
//! ```ignore
//! let SessionLock::Held(held) = accounts.lock_session(txn, &session, Recency::Recent).await? else {
//!     return Ok(AddPasskey::SignInAgain);
//! };
//! insert_passkey(&held, ..).await?; // the product's repository takes the held session
//! ```

use std::num::NonZeroU32;

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, StoreNotReady};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, Set,
};

use crate::accounts::entity::session as entity;
use crate::accounts::lifecycle::SessionOrigin;
use crate::accounts::{Account, AccountStoreError, CorruptValue, Held, Result};
use crate::stage;
use crate::tokens::PairClaims;
use crate::tokens::{
    AuthTokenPair, AuthTokenType, JwtSigner, JwtVerifier, Restriction, TokenLifetimes,
};
use crate::{AccountId, AuthError, SessionId};

mod admin;
mod bearer;
mod carry_over;
mod catalog;
mod cleanup;
pub(crate) use cleanup::Table;
mod lock;
pub(crate) mod pending;
pub(crate) mod proof;
mod refresh;
mod rows;
mod sign_out;
mod signed_in;
#[cfg(feature = "test-support")]
pub mod test_support;
mod version;

pub use crate::shared::setting::{BearerSessions, BearerSessionsBounds};
pub(crate) use admin::ActorLock;
pub use admin::DeletedAdminLock;
pub use admin::{Actor, AdminLock};
pub use bearer::{BearerIssue, BearerRequest, BearerToken, IssuedBearer};
pub(crate) use lock::live_row;
pub use lock::{HeldSession, SessionLock};
#[cfg(feature = "mfa")]
pub use pending::PendingToken;
pub use pending::{PENDING_SIGN_IN_LIFETIME, PENDING_SIGN_INS_KEPT, PendingLookup};
pub use proof::{
    AccessReviewProof, PasswordChangeProof, RECENT_SIGN_IN, Recency, SessionKind, SessionProof,
    SessionProofError,
};
pub use refresh::{REFRESH_REUSE_GRACE, Refresh, RefreshRefusal};
pub(crate) use rows::update_locked;
pub use signed_in::SignedIn;

use entity::Column;

/// What signs and verifies the session tokens: one key and domain, the verifier's, so the signer
/// (crate-private) and the verifier can't disagree. There is no public signer:
///
/// ```compile_fail,E0603
/// use aster_forge_auth::tokens::JwtSigner;
/// ```
#[derive(Clone, Debug)]
pub struct SessionTokens {
    signer: JwtSigner,
    verifier: JwtVerifier,
}

/// Why a verifier can't make [`SessionTokens`]: its key is too short to sign for its domain's
/// algorithm. Refuse to start.
#[derive(Debug, thiserror::Error)]
#[error("the session token key cannot sign for the domain's algorithm")]
pub struct SessionTokensError(#[source] AuthError);

impl SessionTokens {
    /// The session tokens of `verifier`: they are signed with its key and domain and verified by
    /// it. Build it at startup.
    ///
    /// # Errors
    ///
    /// [`SessionTokensError`] when the key is shorter than the domain's algorithm needs (a
    /// 32-byte key for HS512, say).
    pub fn new(verifier: JwtVerifier) -> std::result::Result<Self, SessionTokensError> {
        let signer = JwtSigner::of(&verifier);
        signer.check().map_err(SessionTokensError)?;
        Ok(Self { signer, verifier })
    }
}

/// The `aster_forge_auth_sessions` table (feature `accounts`): every session of an account,
/// written only here and by the account's locks.
///
/// - **Issued only from a completed sign-in** ([`Self::issue_in`] takes the [`SignedIn`]): a token
///   always has a session row behind it, and products never sign one.
/// - **Checked on every request** ([`Self::live`]): the session row and its account, read by key,
///   so a session revoked on its own, ended by a version bump, or of an account that may no longer
///   sign in stops at its next request. Session proofs come only from its answer.
/// - **Refreshed on its row** ([`Self::refresh`], [`REFRESH_REUSE_GRACE`]).
/// - **Revoked** one at a time, all others, this one ([`Self::revoke_in`],
///   [`Self::revoke_others_in`], [`Self::sign_out_in`]); a version bump revokes every live row.
/// - **Listed** for the product's device list ([`Self::list_in`]); the product keeps its own
///   extras (address, user agent, last seen) in a table keyed by the `sid`, with a foreign key to
///   this table that is `ON DELETE CASCADE`, which [`Self::connect`] checks.
/// - **Counted** per kind for an admin overview ([`Self::count_live_in`]), by the rule
///   [`Self::live`] applies.
/// - **Of two kinds** ([`SessionCredential`]): a browser's signed pair, and a launcher's opaque
///   bearer token ([`Self::issue_bearer_in`], [`Self::bearer`], [`Self::rotate_bearer_in`],
///   [`Self::revoke_bearer_in`], [`Self::revoke_bearers_in`]), which never acts as a signed-in
///   user.
/// - **Cleaned** of ended rows ([`Self::delete_expired`]).
///
/// It connects from the same `ForgeReady` as the [`AccountStore`](crate::accounts::AccountStore).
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

/// Why [`Sessions::connect`] refused: the product does not start.
#[derive(Debug, thiserror::Error)]
pub enum SessionsConnectError {
    /// The accounts domain's tables are not verified ready.
    #[error("the session store's tables are not ready")]
    NotReady(#[source] StoreNotReady),
    /// A table's foreign key into the sessions or pending sign-in table does not delete with the
    /// row: the cleanup would fail on every ended row with extras. Make it `ON DELETE CASCADE`.
    #[error(
        "the foreign key {constraint} of {table} into a Forge session table is ON DELETE \
         {on_delete}, not CASCADE"
    )]
    ExtrasNotCascading {
        /// The referencing table.
        table: CatalogName,
        /// The constraint (on `SQLite`, whose keys have no names, the referencing columns).
        constraint: CatalogName,
        /// Its delete action.
        on_delete: ForeignKeyAction,
    },
    /// The catalog query failed.
    #[error("the foreign keys into the session tables could not be looked up")]
    Catalog(#[source] DbError),
}

/// A name the database's catalog reported (a table, a foreign key), as it reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogName(String);

impl CatalogName {
    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CatalogName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A foreign key's delete action other than `CASCADE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForeignKeyAction {
    /// `RESTRICT`.
    Restrict,
    /// `NO ACTION` (every backend's default).
    NoAction,
    /// `SET NULL`.
    SetNull,
    /// `SET DEFAULT`.
    SetDefault,
}

impl ForeignKeyAction {
    /// The action as SQL names it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Restrict => "RESTRICT",
            Self::NoAction => "NO ACTION",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
        }
    }
}

impl std::fmt::Display for ForeignKeyAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Sessions {
    /// The session store for the database `ready` verified, signing and verifying with `tokens`.
    /// It reads the database's catalog once: every foreign key into the sessions or pending
    /// sign-in table (the products' extras) must be `ON DELETE CASCADE`, or the cleanup could
    /// never delete an ended row that has extras. Connect it at startup.
    ///
    /// # Errors
    ///
    /// [`SessionsConnectError::NotReady`] when the accounts domain's tables are not verified,
    /// [`SessionsConnectError::ExtrasNotCascading`] naming the first key that does not cascade,
    /// and [`SessionsConnectError::Catalog`] when the catalog query failed.
    pub async fn connect(
        ready: &ForgeReady,
        tokens: SessionTokens,
    ) -> std::result::Result<Self, SessionsConnectError> {
        let catalog::Tables { db, clock } =
            catalog::Tables::connect(ready, ()).map_err(SessionsConnectError::NotReady)?;
        if let Some(key) = catalog::not_cascading(&db)
            .await
            .map_err(|error| SessionsConnectError::Catalog(error.into()))?
        {
            return Err(SessionsConnectError::ExtrasNotCascading {
                table: CatalogName(key.table),
                constraint: CatalogName(key.constraint),
                on_delete: key.on_delete,
            });
        }
        Ok(Self { db, clock, tokens })
    }
}

/// A new or rotated session: its `sid`, for the product's extras row, its account's id and
/// username, its restriction, and its tokens.
///
/// The account is the one the lock that issued the session held, and the restriction the one its
/// access token carries: a sign-in's and a carry-over's are decided from the account then, a
/// refresh's is the session row's own (a session keeps its restriction). The product reads them
/// here and never derives a restriction itself.
#[derive(Debug)]
#[must_use = "hand the tokens to the client"]
pub struct IssuedSession {
    session: SessionId,
    account: AccountId,
    username: String,
    restriction: Restriction,
    tokens: AuthTokenPair,
}

impl IssuedSession {
    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// The session's account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.account
    }

    /// The account's username, as the lock that issued the session read it.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The session's restriction, the one its access token carries.
    #[must_use]
    pub const fn restriction(&self) -> Restriction {
        self.restriction
    }

    /// Its tokens, for a client that holds them itself (a Bearer client, in the response body).
    /// A browser's session cookies come only from `BrowserSessions::issue` (or `refresh`), which
    /// take the request's checked source.
    #[must_use]
    pub fn into_tokens(self) -> AuthTokenPair {
        self.tokens
    }

    /// The session `session` of `account` (as the issuing lock read it), with `restriction`, the
    /// one `tokens` carry.
    pub(crate) fn new(
        session: SessionId,
        account: &Account,
        restriction: Restriction,
        tokens: AuthTokenPair,
    ) -> Self {
        Self {
            session,
            account: account.id(),
            username: account.username().to_owned(),
            restriction,
            tokens,
        }
    }

    /// Its parts, for a transport that hands the tokens to the client and the rest to the
    /// product: the session, the account's id and username, the restriction, the tokens.
    pub(crate) fn into_parts(self) -> (SessionId, AccountId, String, Restriction, AuthTokenPair) {
        (
            self.session,
            self.account,
            self.username,
            self.restriction,
            self.tokens,
        )
    }
}

/// What a revocation of one session did ([`Sessions::revoke_in`], [`Sessions::sign_out_in`],
/// [`Sessions::revoke_bearer_in`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Revocation {
    /// The session was revoked: its tokens stop at the next request.
    Revoked,
    /// Nothing written: no live session matched (unknown, another account's, already revoked,
    /// or, for a launcher token, replaced by a rotation).
    NotLive,
}

impl Revocation {
    /// The answer of a fenced one-row revocation that wrote `rows_affected` rows.
    const fn of(rows_affected: u64) -> Self {
        if rows_affected == 1 {
            Self::Revoked
        } else {
            Self::NotLive
        }
    }
}

/// An access token checked against its live session row ([`Sessions::live`]): the only source of
/// a session proof.
#[derive(Debug)]
pub struct LiveRequest {
    account: Account,
    session: SessionId,
    restriction: Restriction,
    recent_until: Option<DateTime<Utc>>,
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

    /// Until when the session counts as recent ([`Recency::Recent`]): its sign-in time plus
    /// [`RECENT_SIGN_IN`], or `None` when it no longer does. A product reads it before it opens a
    /// form for an action that asks for a recent sign-in (adding a passkey, linking a login,
    /// changing the address) and asks the user to confirm who they are
    /// (`AccountStore::reverify`) first when it is `None` or about to pass.
    ///
    /// It is a display value only. [`Sessions::live`] reads it without a lock, on this instance's
    /// clock: the action judges recency again under the account's lock, on the clock read after
    /// the lock ([`AccountStore::lock_session`](crate::accounts::AccountStore::lock_session)), so
    /// a window that ends in between still answers `SignInAgain`, and the product keeps its
    /// confirm-and-retry path. The window is judged as the lock judges it: a sign-in stamped by
    /// another instance whose clock runs ahead counts while it lies within [`RECENT_SIGN_IN`] of
    /// this clock either way, and the window always ends at `signed_in_at + RECENT_SIGN_IN`.
    /// Compare it with the server's time: a browser's clock may differ from both.
    #[must_use]
    pub const fn recent_until(&self) -> Option<DateTime<Utc>> {
        self.recent_until
    }

    fn parts(&self) -> (&Account, &SessionId, Restriction) {
        (&self.account, &self.session, self.restriction)
    }
}

/// How the client holds a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCredential {
    /// A browser (or any web client): a signed access and refresh pair, rotated on refresh
    /// ([`Sessions::issue_in`]). The only kind that acts as a signed-in user.
    Browser,
    /// A launcher: an opaque bearer token, stored only as its hash ([`Sessions::issue_bearer_in`]).
    /// It never makes a session proof.
    Bearer,
}

/// One live session, for the product's device list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// The session.
    pub session: SessionId,
    /// How its client holds it.
    pub credential: SessionCredential,
    /// When its user last proved who they are.
    pub signed_in_at: DateTime<Utc>,
    /// When it was issued.
    pub created_at: DateTime<Utc>,
    /// When it ends unless refreshed.
    pub refresh_expires_at: DateTime<Utc>,
}

/// The same instant, at whole seconds: the times a token carries.
fn whole_seconds(at: DateTime<Utc>) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(at.timestamp(), 0).ok_or(AccountStoreError::Clock(
        aster_forge_utils::time::TimestampProblem::BeforeYear1000,
    ))
}

/// `at` plus a token lifetime of `seconds` (at most a year). `at` is a stored reading, so the sum
/// stays far inside chrono's range: the checked add is defensive and unreachable, and would answer
/// [`AccountStoreError::Clock`] (`AfterYear9999`).
fn after(at: DateTime<Utc>, seconds: i64) -> Result<DateTime<Utc>> {
    at.checked_add_signed(TimeDelta::seconds(seconds))
        .ok_or(AccountStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999,
        ))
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
        let origin = signed_in.origin();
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
        let access_expires_at = after(now, lifetimes.access.get::<i64>())?;
        let refresh_expires_at = after(now, lifetimes.refresh.get::<i64>())?;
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
            session_version: Set(version_column(account)?),
            restriction: Set(rows::restriction_name(restriction).to_owned()),
            signed_in_at: Set(now),
            created_at: Set(now),
            refresh_expires_at: Set(refresh_expires_at),
            revoked_at: Set(None),
            kind: Set(rows::credential_name(SessionCredential::Browser).to_owned()),
            token_hash: Set(None),
            current_refresh_jti: Set(Some(refresh_jti.as_str().to_owned())),
            current_issued_at: Set(Some(now)),
            current_access_expires_at: Set(Some(access_expires_at)),
            previous_refresh_jti: Set(None),
            rotated_at: Set(None),
            opened_by_reset: Set(origin == SessionOrigin::PasswordReset),
        })
        .exec_without_returning(&held.auth().transaction())
        .await?;
        aster_forge_logging::debug!(
            restriction = rows::restriction_name(restriction),
            "session issued"
        );
        let issued = IssuedSession::new(session, account, restriction, tokens);
        Ok((held, issued))
    }

    /// The live session of `access_token`: the token verified as an access token, then its session
    /// row and its account (two primary-key reads). `None` for an invalid or expired token, a
    /// session that is gone, revoked or expired, a version that moved, or an account that may no
    /// longer sign in. Session proofs ([`SessionProof`] and the restricted kinds) are built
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
        let Some(account) =
            crate::accounts::rows::find(&self.db, AccountId::new(row.account_id)).await?
        else {
            return Ok(None);
        };
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)?;
        let restriction =
            rows::restriction_of(&row.restriction).ok_or(AccountStoreError::CorruptRow {
                account: account.id(),
                column: "restriction",
                problem: CorruptValue::Unwritten,
            })?;
        if rows::credential_of(&row.kind) != Some(SessionCredential::Browser)
            || !rows::is_live(&row, &account, now)
            || claims.sub != account.public_id()
            || claims.session_version != account.session_version()
        {
            return Ok(None);
        }
        Ok(Some(LiveRequest {
            account,
            session: claims.sid,
            restriction,
            recent_until: lock::recent_until(row.signed_in_at, now),
        }))
    }

    /// Revokes `session` of the account `held` locks (sign out one device).
    /// [`Revocation::NotLive`], with nothing written, when it is unknown, another account's, or
    /// already revoked.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_in<S>(
        &self,
        held: &Held<'_, S>,
        session: &SessionId,
    ) -> Result<Revocation> {
        // The session row by its key, under the account's lock, written only while it is still
        // this account's and live (#543).
        let at = held.locked_at();
        let revoked = KeyOrdered::rows(entity::Entity::find_by_id(session.as_str().to_owned()))
            .recheck(
                Condition::all()
                    .add(Column::AccountId.eq(held.account().id().get()))
                    .add(Column::RevokedAt.is_null()),
            )
            .update(&held.auth().transaction(), |update| {
                update.col_expr(Column::RevokedAt, sea_orm::sea_query::Expr::value(Some(at)))
            })
            .await?;
        Ok(Revocation::of(revoked))
    }

    /// Revokes every other live browser session of the account `held` locks, keeping its own
    /// (sign out other devices); bearer sessions (launchers) stay. Returns how many.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn revoke_others_in(&self, held: &HeldSession<'_>) -> Result<u64> {
        let (lock, session) = (held.held(), held.session());
        rows::revoke_live(
            &lock.auth().transaction(),
            lock.account().id(),
            lock.locked_at(),
            rows::LiveOf::BrowserBut(session),
        )
        .await
    }

    /// Revokes the session `held` acts for (sign out). [`Revocation::NotLive`] when it was already
    /// revoked.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn sign_out_in(&self, held: &HeldSession<'_>) -> Result<Revocation> {
        self.revoke_in(held.held(), held.session()).await
    }

    /// The live sessions of `account`, both kinds, newest first, for the product's device list.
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
            .filter(rows::live_rows(now))
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .all(conn)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(SessionInfo {
                    credential: rows::credential_of(&row.kind)?,
                    session: SessionId::new(row.id).ok()?,
                    signed_in_at: row.signed_in_at,
                    created_at: row.created_at,
                    refresh_expires_at: row.refresh_expires_at,
                })
            })
            .collect())
    }

    /// How many sessions of `credential` are live now, for a product's admin overview ("N active
    /// sessions", "N launcher tokens"): those whose row [`Self::live`] (browser) or
    /// [`Self::bearer`] (bearer) accepts, by the same rule. Not revoked, not expired, issued at
    /// their account's current version, of a live account that may sign in. Restricted sessions
    /// (a password change or an access review due) count: `live` accepts them too. Each is
    /// counted once, in one statement on `conn`, without a lock.
    ///
    /// Pass the product's reader (`DbHandles::reader`), or a read snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`) shared with the overview's other
    /// counts so they agree. Either way it is a snapshot for display: a sign-in, a sign-out or an
    /// expiry can change it right after it is read, so never decide anything by it.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`].
    pub async fn count_live_in(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        credential: SessionCredential,
    ) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)?;
        rows::count_live(conn, credential, now).await
    }

    /// Deletes up to `limit` ended sessions (revoked or expired), then up to `limit` expired
    /// pending sign-ins, in id order, in batches each committed on its own. A batch reads its
    /// candidates without a lock, locks their accounts that no other transaction holds
    /// (`SKIP LOCKED`, one primary-key lookup each; `SQLite` serializes writers) and deletes those
    /// accounts' candidates still there by primary key, checking again that they ended. It waits
    /// for no one and locks no live row: a sign-in, a refresh or a version bump never waits for
    /// it, an account someone holds is cleaned on the next run, and of two cleanups at once
    /// neither waits for the other. Returns how many rows it deleted in all.
    ///
    /// A product table that keys its extras to the sessions or pending sign-in table has
    /// `ON DELETE CASCADE` on that key ([`Self::connect`] refuses any other), so the extras go with
    /// their row.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`]; batches deleted before
    /// an error stay deleted.
    pub async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        let sessions = self.delete_expired_from(Table::Sessions, limit).await?;
        let pending = self.delete_expired_from(Table::Pending, limit).await?;
        Ok(sessions.saturating_add(pending))
    }

    /// [`Self::delete_expired`]'s part for one table: up to `limit` ended rows of `table`. The
    /// upkeep drains each table on its own.
    pub(crate) async fn delete_expired_from(&self, table: Table, limit: NonZeroU32) -> Result<u64> {
        cleanup::delete_expired(&self.db, &self.clock, table, limit).await
    }

    /// The pending sign-in the request's cookies carry (the second request of a sign-in: the
    /// request's raw `Cookie` headers, `cookies`), read without a lock on this store's
    /// connection, before the transaction that continues it
    /// ([`AccountStore::continue_sign_in`](crate::accounts::AccountStore::continue_sign_in)): look
    /// up outside, lock first inside. `None` when no cookie names a pending sign-in.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn find_pending(
        &self,
        cookies: crate::cookies::CookieHeaders<'_>,
    ) -> Result<Option<PendingLookup>> {
        Ok(pending::find(&self.db, cookies).await?)
    }

    const fn tokens(&self) -> &SessionTokens {
        &self.tokens
    }

    const fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    pub(crate) const fn clock(&self) -> &Clock {
        &self.clock
    }
}

/// The stored form of `account`'s session version. An account's version was read from a signed
/// 64-bit column and only `bump_session_version` moves it, which stops at the largest one, so the
/// error is unreachable short of a corrupt row.
fn version_column(account: &Account) -> Result<i64> {
    i64::try_from(account.session_version().value()).map_err(|error| {
        AccountStoreError::CorruptRow {
            account: account.id(),
            column: "session_version",
            problem: CorruptValue::OutOfRange(error),
        }
    })
}
