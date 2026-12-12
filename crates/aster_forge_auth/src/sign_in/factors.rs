//! What a first factor proved: [`FirstFactor`], which starts a sign-in only.

use aster_forge_validation::identity::login::LoginIdentifier;

use crate::accounts::lifecycle::SessionOrigin;
use crate::accounts::{Account, LoginAccount};
use crate::credentials::Admitted;
use crate::{AccountId, SessionVersion};

/// What a [`FirstFactor`] proves on its own, which the second-factor step reads under the
/// account's lock ([`PendingSignIn`](super::PendingSignIn)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Factors {
    /// One factor: signed in only when the account has no second factor, or with one passed.
    FirstOnly,
    /// A passkey asserted with user verification: both factors at once.
    Both,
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

/// A first factor passed: the account, the session version it passed at, what it proves on its
/// own, and whether a password reset gave it (the session it opens is then the reset's, the one
/// that may finish the access review). It starts a sign-in
/// ([`AccountStore::lock_first_factor`](crate::accounts::AccountStore::lock_first_factor)) that
/// only the second-factor step completes, and nothing else.
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::sessions::SessionProof;
/// # use aster_forge_auth::sign_in::FirstFactor;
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
    pub(super) origin: SessionOrigin,
}

impl FirstFactor {
    /// The account's password passed the
    /// [`CredentialVerifier`](crate::credentials::CredentialVerifier), with its backoff, and the
    /// login was admitted ([`CredentialVerifier::admit`](crate::credentials::CredentialVerifier::admit),
    /// which replaced an outdated hash): one factor. An admitted login is the only way to a
    /// password's first factor. A passkey asserted with presence only
    /// ([`Self::passkey`] with [`PasskeyVerification::PresenceOnly`]) makes an equal one-factor
    /// value without a password: it is the product's word on its passkey, outside this rule.
    #[must_use]
    pub const fn password(admitted: &Admitted<LoginAccount, LoginIdentifier>) -> Self {
        Self::of(
            admitted.account().account(),
            Factors::FirstOnly,
            SessionOrigin::SignIn,
        )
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
            SessionOrigin::SignIn,
        )
    }

    /// A password reset just set the account's password, by a mailed link (the account flows'
    /// reset confirmation): one factor, as a password sign-in would be, at the version the reset
    /// moved to. The session it opens is the reset's ([`SessionOrigin::PasswordReset`]).
    pub(crate) const fn after_reset(account: &Account) -> Self {
        Self::of(account, Factors::FirstOnly, SessionOrigin::PasswordReset)
    }

    /// A first factor Forge itself established for `account`, as a password sign-in would be (one
    /// factor, a sign-in's session): an external provider's sign-in (`finish_callback`, after it
    /// locked the account, the provider and the identity and checked the provider fence), an
    /// activation (the password passed the verifier; no login was admitted, the account awaited
    /// its activation, so the hash is replaced at the next sign-in's admission), and a
    /// registration that may sign in at once (without hashing the password again).
    /// Crate-private: only these flows make one.
    ///
    /// Pass the account as the flow read it under the lock: sessions ended since are then noticed.
    pub(crate) const fn established(account: &Account) -> Self {
        Self::of(account, Factors::FirstOnly, SessionOrigin::SignIn)
    }

    const fn of(account: &Account, factors: Factors, origin: SessionOrigin) -> Self {
        Self {
            account: account.id(),
            session_version: account.session_version(),
            factors,
            origin,
        }
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.account
    }

    /// The session version the factor passed at.
    #[must_use]
    pub const fn session_version(&self) -> SessionVersion {
        self.session_version
    }
}
