//! What a request proved: a first factor, or a session.

use std::time::Duration;

use aster_forge_validation::login::LoginIdentifier;
use chrono::{DateTime, Utc};

use super::model::{Account, LoginAccount};
use crate::{
    AccountId, AuthTokenType, Restriction, SessionVersion, VerifiedCredential, VerifiedToken,
};

/// How long after signing in a session counts as recent ([`Recency::Recent`]).
pub const RECENT_SIGN_IN: Duration = Duration::from_mins(10);

/// A first factor passed: the account and the session version it passed at. It issues a session
/// ([`AccountStore::lock_first_factor`](super::AccountStore::lock_first_factor)) and nothing else.
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::accounts::{FirstFactor, SessionProof};
/// # fn signed_in(_: &SessionProof) {}
/// # fn add_passkey(password_passed: &FirstFactor) {
/// signed_in(password_passed);
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstFactor {
    pub(super) account: AccountId,
    pub(super) session_version: SessionVersion,
}

impl FirstFactor {
    /// The account's password passed the [`CredentialVerifier`](crate::CredentialVerifier).
    #[must_use]
    pub const fn password(verified: &VerifiedCredential<LoginAccount, LoginIdentifier>) -> Self {
        Self::of(verified.account().account())
    }

    /// The product verified a passkey of `account`. Pass the account as read **before** the
    /// assertion was verified: a passkey removed and sessions ended in between are then noticed.
    #[must_use]
    pub const fn passkey(account: &Account) -> Self {
        Self::of(account)
    }

    /// The first factor a product recorded in its own second-factor flow row, with the session
    /// version it passed at ([`Self::session_version`]).
    #[must_use]
    pub const fn from_mfa_flow(account: AccountId, session_version: SessionVersion) -> Self {
        Self {
            account,
            session_version,
        }
    }

    const fn of(account: &Account) -> Self {
        Self {
            account: account.id(),
            session_version: account.session_version(),
        }
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.account
    }

    /// The session version the factor passed at, for the product's second-factor flow row.
    #[must_use]
    pub const fn session_version(&self) -> SessionVersion {
        self.session_version
    }
}

/// How recently the user must have signed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recency {
    /// Any live session will do.
    Any,
    /// Signed in at most [`RECENT_SIGN_IN`] ago: for adding a way into the account (a passkey, an
    /// app password, a linked login) or changing its address.
    Recent,
}

/// Why a token is not the proof asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionProofError {
    /// A refresh token: it only rotates a session.
    #[error("a refresh token does not prove a session")]
    NotAnAccessToken,
    /// The session's restriction does not allow this.
    #[error("the session is restricted")]
    Restricted,
    /// The token belongs to another account.
    #[error("the token belongs to another account")]
    OtherAccount,
    /// The account's sessions ended after the token was issued.
    #[error("the session has ended")]
    Ended,
}

/// What every proof of a session holds. Checked again under the account's lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProvenSession {
    pub(super) account: AccountId,
    pub(super) session_version: SessionVersion,
    pub(super) signed_in_at: DateTime<Utc>,
}

impl ProvenSession {
    fn new(
        token: &VerifiedToken,
        account: &Account,
        signed_in_at: DateTime<Utc>,
        allows: fn(Restriction) -> bool,
    ) -> Result<Self, SessionProofError> {
        let claims = token.claims();
        if claims.token_type != AuthTokenType::Access {
            return Err(SessionProofError::NotAnAccessToken);
        }
        if claims.sub != account.public_id() {
            return Err(SessionProofError::OtherAccount);
        }
        if claims.session_version != account.session_version() {
            return Err(SessionProofError::Ended);
        }
        if !allows(claims.restriction) {
            return Err(SessionProofError::Restricted);
        }
        Ok(Self {
            account: account.id(),
            session_version: account.session_version(),
            signed_in_at,
        })
    }
}

/// A full, unrestricted session: what everything a signed-in user does takes.
///
/// Only a verified access token makes one:
///
/// ```compile_fail,E0423
/// # fn forge(inner: ()) {
/// let _ = aster_forge_auth::accounts::SessionProof(inner);
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionProof(pub(super) ProvenSession);

impl SessionProof {
    /// The session of `token` on `account`, as the request read it.
    ///
    /// `signed_in_at` is when the user signed in: the creation time of the product's session row.
    /// Not the token's `iat`, which every refresh renews.
    ///
    /// # Errors
    ///
    /// A [`SessionProofError`] for a refresh token, any restriction, another account's token, or a
    /// session version that moved.
    pub fn new(
        token: &VerifiedToken,
        account: &Account,
        signed_in_at: DateTime<Utc>,
    ) -> Result<Self, SessionProofError> {
        ProvenSession::new(token, account, signed_in_at, |restriction| {
            restriction == Restriction::None
        })
        .map(Self)
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.0.account
    }
}

/// A session that may change its own password: a full one, or one restricted to
/// [`Restriction::MustChangePassword`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordChangeProof(ProvenSession);

impl PasswordChangeProof {
    /// As [`SessionProof::new`], also for a session restricted to a password change.
    ///
    /// # Errors
    ///
    /// As [`SessionProof::new`], except for that restriction.
    pub fn new(
        token: &VerifiedToken,
        account: &Account,
        signed_in_at: DateTime<Utc>,
    ) -> Result<Self, SessionProofError> {
        ProvenSession::new(token, account, signed_in_at, |restriction| {
            matches!(
                restriction,
                Restriction::None | Restriction::MustChangePassword
            )
        })
        .map(Self)
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.0.account
    }
}

/// A session that may review what keeps access to the account: a full one, or one restricted to
/// [`Restriction::ReviewAccess`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessReviewProof(ProvenSession);

impl AccessReviewProof {
    /// As [`SessionProof::new`], also for a session restricted to the access review.
    ///
    /// # Errors
    ///
    /// As [`SessionProof::new`], except for that restriction.
    pub fn new(
        token: &VerifiedToken,
        account: &Account,
        signed_in_at: DateTime<Utc>,
    ) -> Result<Self, SessionProofError> {
        ProvenSession::new(token, account, signed_in_at, |restriction| {
            matches!(restriction, Restriction::None | Restriction::ReviewAccess)
        })
        .map(Self)
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.0.account
    }
}
