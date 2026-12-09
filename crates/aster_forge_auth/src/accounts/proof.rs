//! What a request proved: a first factor, or a session.

use std::time::Duration;

use aster_forge_validation::login::LoginIdentifier;

use super::model::{Account, LoginAccount};
use super::sessions::LiveRequest;
use crate::{AccountId, Restriction, SessionId, SessionVersion, VerifiedCredential};

/// How long after signing in a session counts as recent ([`Recency::Recent`]).
pub const RECENT_SIGN_IN: Duration = Duration::from_mins(10);

/// What a [`FirstFactor`] proves on its own, which the second-factor step reads under the
/// account's lock ([`PendingSignIn`](super::PendingSignIn)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Factors {
    /// One factor: signed in only when the account has no second factor, or with one passed.
    FirstOnly,
    /// A passkey asserted with user verification: both factors at once.
    Both,
    /// A first factor the product recorded for its second-factor step: signed in only with a
    /// second factor passed.
    AwaitsSecond,
}

/// Whether the product's `WebAuthn` verification of a passkey assertion required user
/// verification (a PIN or biometric on the authenticator), for [`FirstFactor::passkey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasskeyVerification {
    /// The assertion was verified with user verification required: the passkey counts as both
    /// factors.
    UserVerified,
    /// User presence only: the passkey is one factor, and an account with a second factor
    /// still needs it.
    PresenceOnly,
}

/// A first factor passed: the account, the session version it passed at, and what it proves on
/// its own. It starts a sign-in
/// ([`AccountStore::lock_first_factor`](super::AccountStore::lock_first_factor)) that only the
/// second-factor step completes, and nothing else.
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
    pub(super) factors: Factors,
}

impl FirstFactor {
    /// The account's password passed the [`CredentialVerifier`](crate::CredentialVerifier), with
    /// its backoff: one factor.
    #[must_use]
    pub const fn password(verified: &VerifiedCredential<LoginAccount, LoginIdentifier>) -> Self {
        Self::of(verified.account().account(), Factors::FirstOnly)
    }

    /// The product verified a passkey assertion of `account`. **Forge does not verify `WebAuthn`
    /// assertions** (#529): this is the product's word. With
    /// [`PasskeyVerification::UserVerified`] the passkey counts as both factors; with
    /// [`PasskeyVerification::PresenceOnly`] it is one.
    ///
    /// Pass the account as read **before** the assertion was verified: sessions ended in between
    /// are then noticed. Removing a passkey does not end sessions, so check the passkey's row again
    /// under the account's lock.
    #[must_use]
    pub const fn passkey(account: &Account, verification: PasskeyVerification) -> Self {
        Self::of(
            account,
            match verification {
                PasskeyVerification::UserVerified => Factors::Both,
                PasskeyVerification::PresenceOnly => Factors::FirstOnly,
            },
        )
    }

    /// The first factor a product recorded in its own second-factor flow row, with the session
    /// version it passed at ([`Self::session_version`]). It signs in only with a second factor
    /// passed in the same transaction (`MfaStore::second_factor_in`, feature `mfa`), never on its
    /// own. That the first factor passed is the product's word, as for a passkey: the product
    /// keeps the flow row. Forge issuing the recorded first factor itself is a follow-up.
    #[must_use]
    pub const fn from_mfa_flow(account: AccountId, session_version: SessionVersion) -> Self {
        Self {
            account,
            session_version,
            factors: Factors::AwaitsSecond,
        }
    }

    const fn of(account: &Account, factors: Factors) -> Self {
        Self {
            account: account.id(),
            session_version: account.session_version(),
            factors,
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
    /// The session's restriction does not allow this.
    #[error("the session is restricted")]
    Restricted,
}

/// What every proof of a session holds. Checked again under the account's lock. Not reachable
/// outside the crate: [`SessionKind`] is sealed through it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvenSession {
    pub(super) account: AccountId,
    pub(super) session: SessionId,
    pub(super) session_version: SessionVersion,
}

impl ProvenSession {
    fn new(live: &LiveRequest, allows: fn(Restriction) -> bool) -> Result<Self, SessionProofError> {
        let (account, session, restriction) = live.parts();
        if !allows(restriction) {
            return Err(SessionProofError::Restricted);
        }
        Ok(Self {
            account: account.id(),
            session: session.clone(),
            session_version: account.session_version(),
        })
    }
}

/// A proof of a live session, which [`AccountStore::lock_session`](super::AccountStore::lock_session)
/// checks again under the account's lock: [`SessionProof`], [`PasswordChangeProof`] or
/// [`AccessReviewProof`]. Sealed:
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl aster_forge_auth::accounts::SessionKind for Forged {}
/// ```
pub trait SessionKind: sealed::Proven {}

/// The seal of [`SessionKind`].
pub(super) mod sealed {
    /// The session a proof holds.
    pub trait Proven {
        /// The account, session, version and sign-in time the proof was made with.
        fn proven(&self) -> &super::ProvenSession;
    }
}

impl SessionKind for SessionProof {}
impl SessionKind for PasswordChangeProof {}
impl SessionKind for AccessReviewProof {}

impl sealed::Proven for SessionProof {
    fn proven(&self) -> &ProvenSession {
        &self.0
    }
}

impl sealed::Proven for PasswordChangeProof {
    fn proven(&self) -> &ProvenSession {
        &self.0
    }
}

impl sealed::Proven for AccessReviewProof {
    fn proven(&self) -> &ProvenSession {
        &self.0
    }
}

/// A full, unrestricted session: what everything a signed-in user does takes.
///
/// Only a request's live session makes one ([`Sessions::live`](super::Sessions::live), then
/// [`Self::new`]), and the account's locks check its session row again:
///
/// ```compile_fail,E0423
/// # fn forge(inner: ()) {
/// let _ = aster_forge_auth::accounts::SessionProof(inner);
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProof(ProvenSession);

impl SessionProof {
    /// The proof of the request's live session.
    ///
    /// # Errors
    ///
    /// [`SessionProofError::Restricted`] for a restricted session.
    pub fn new(live: &LiveRequest) -> Result<Self, SessionProofError> {
        ProvenSession::new(live, |restriction| restriction == Restriction::None).map(Self)
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.0.account
    }

    /// The session: the token's `sid`, the key of the product's per-session extras.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.0.session
    }
}

/// A session that may change its own password: a full one, or one restricted to
/// [`Restriction::MustChangePassword`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordChangeProof(ProvenSession);

impl PasswordChangeProof {
    /// As [`SessionProof::new`], also for a session restricted to a password change.
    ///
    /// # Errors
    ///
    /// [`SessionProofError::Restricted`] for any other restriction.
    pub fn new(live: &LiveRequest) -> Result<Self, SessionProofError> {
        ProvenSession::new(live, |restriction| {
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessReviewProof(ProvenSession);

impl AccessReviewProof {
    /// As [`SessionProof::new`], also for a session restricted to the access review.
    ///
    /// # Errors
    ///
    /// [`SessionProofError::Restricted`] for any other restriction.
    pub fn new(live: &LiveRequest) -> Result<Self, SessionProofError> {
        ProvenSession::new(live, |restriction| {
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
