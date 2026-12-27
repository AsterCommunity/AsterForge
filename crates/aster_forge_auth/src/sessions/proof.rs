//! What a request proved: a live session, as the proof an operation asks for.

use std::time::Duration;

use super::LiveRequest;
use crate::tokens::Restriction;
use crate::{AccountId, SessionId, SessionVersion};

/// How long after signing in a session counts as recent ([`Recency::Recent`]).
pub const RECENT_SIGN_IN: Duration = Duration::from_mins(10);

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
    /// The session's restriction does not allow this: the restriction in force
    /// ([`Restriction::MustChangePassword`] or [`Restriction::ReviewAccess`]), so the product
    /// maps its answer without reading the request again.
    #[error("the session is restricted")]
    Restricted(Restriction),
}

/// What every proof of a session holds. Checked again under the account's lock. Not reachable
/// outside the crate: [`SessionKind`] is sealed through it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvenSession {
    pub(crate) account: AccountId,
    pub(crate) session: SessionId,
    pub(crate) session_version: SessionVersion,
}

impl ProvenSession {
    fn new(live: &LiveRequest, allows: fn(Restriction) -> bool) -> Result<Self, SessionProofError> {
        let (account, session, restriction) = live.parts();
        if !allows(restriction) {
            return Err(SessionProofError::Restricted(restriction));
        }
        Ok(Self {
            account: account.id(),
            session: session.clone(),
            session_version: account.session_version(),
        })
    }
}

/// A proof of a live session, which
/// [`AccountStore::lock_session`](crate::accounts::AccountStore::lock_session)
/// checks again under the account's lock: [`SessionProof`], [`PasswordChangeProof`] or
/// [`AccessReviewProof`]. Sealed:
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl aster_forge_auth::sessions::SessionKind for Forged {}
/// ```
pub trait SessionKind: sealed::Proven + Sync {}

/// The seal of [`SessionKind`].
pub(crate) mod sealed {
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
/// let _ = aster_forge_auth::sessions::SessionProof(inner);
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
