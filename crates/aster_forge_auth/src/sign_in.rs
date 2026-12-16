//! A sign-in between its two steps: [`PendingSignIn`] from the account's lock, [`SignedIn`] (a new
//! session) or [`Reverified`] (in place) once the second-factor step completed it, and
//! [`NoSecondFactors`] for a product without second factors.
//!
//! **The second factor is the kernel's.** The account's lock gives a [`PendingSignIn`] that signs
//! nobody in; only the second-factor step under the same lock makes a [`SignedIn`]
//! (`MfaStore::second_factor_in` with feature `mfa`, or [`NoSecondFactors`] for a product without
//! second factors). An account with TOTP needs a code or a recovery code, whatever the first
//! factor, except a passkey asserted with user verification ([`PasskeyVerification`]), which
//! counts as both. Forge does not verify `WebAuthn` assertions (#529): the product does. An
//! account whose second factors include email codes (`AccountFlows::email_codes_in`, feature
//! `mfa`) needs a code too.
//!
//! [`FirstFactor`] (password, passkey) starts a sign-in only; it is no session.
//! [`AccountStore::lock_first_factor`](crate::accounts::AccountStore::lock_first_factor) locks the
//! account, then the second-factor step completes the sign-in, and the session store issues the
//! session. A password is a first factor once the verifier admitted the login, which replaces an
//! outdated hash first (and refuses, unhashed, an account that may not sign in):
//!
//! ```ignore
//! let CredentialOutcome::Accepted(accepted) = verifier.verify(attempt, lookup).await? else {
//!     return Ok(SignIn::Refused);
//! };
//! let Admission::Admitted(admitted) = verifier.admit(accepted, &accounts).await? else {
//!     return Ok(SignIn::Refused);
//! };
//! let first_factor = FirstFactor::password(&admitted);
//! ```
//!
//! Issuing a session:
//!
//! ```ignore
//! let SignInLock::Pending(pending) = accounts.lock_first_factor(txn, &first_factor).await? else {
//!     return Ok(SignIn::Refused);
//! };
//! // The product's own rows of the sign-in, if any, under the account's lock
//! // (`pending.auth().transaction()`), and whether email codes are a second factor of the account
//! // (the product's hook answers; `false` without email codes). Forge moves the lock order on
//! // itself: the product passes the sign-in as it holds it.
//! let email_codes = flows.email_codes_in(&pending, &context).await?;
//! let signed_in = match mfa.second_factor_in(pending, input, &budget, &email_codes).await? {
//!     SignInDecision::Completed(signed_in) => signed_in,
//!     // A pending sign-in started: send its token in a `__Host-` cookie and ask for the code.
//!     SignInDecision::SecondFactorNeeded(pending) => return Ok(SignIn::AskForTheCode(pending)),
//!     SignInDecision::Rejected => return Ok(SignIn::WrongCode),
//!     SignInDecision::Limited { retry_after } => return Ok(SignIn::Limited(retry_after)),
//! };
//! let (held, issued) = sessions.issue_in(signed_in, lifetimes).await?;
//! insert_session_extras(&held.auth().transaction(), issued.session(), ..).await?;
//! ```
//!
//! The second request continues the pending sign-in from its token alone: looked up outside, the
//! account locked first inside.
//!
//! ```ignore
//! // `Sessions` finds it on its connection, before the transaction:
//! // The request's raw `Cookie` headers: Forge picks the pending sign-in's cookie from them.
//! let cookies = CookieHeaders::new(&cookie_headers, transport);
//! let Some(found) = sessions.find_pending(cookies).await? else { return Ok(SignIn::Again) };
//! // `AccountStore` locks the account, then the row, as the transaction's first statements:
//! let ContinuedLock::Pending(pending) = accounts.continue_sign_in(txn, &found).await? else {
//!     return Ok(SignIn::Again);
//! };
//! let return_path = read_sign_in_extras(&pending.auth().transaction(), pending.pending_id()).await?;
//! let email_codes = flows.email_codes_in(&pending, &context).await?;
//! let decision = mfa
//!     .second_factor_in(pending, SecondFactorInput::Totp(&code), &budget, &email_codes)
//!     .await?;
//! ```
//!

use aster_forge_db::DbError;
use aster_forge_db::schema::ForgeReady;
use chrono::{DateTime, Utc};

use crate::SessionId;
use crate::accounts::lifecycle::SessionOrigin;
use crate::accounts::{Account, AccountStoreError, Held};
use crate::cookies::{Answered, CookieIntent};
use crate::{AuthTxn, Precedes, stage};
use factors::Factors;
use purpose::Plan;
use sea_orm::{ColumnTrait as _, QueryFilter as _};

#[cfg(feature = "mfa")]
mod email_codes;
mod factors;
mod lock;
#[cfg(feature = "mfa")]
mod mfa;
#[cfg(feature = "mfa")]
pub(crate) use mfa::InPlaceCheck;
#[cfg(all(test, feature = "mfa"))]
mod tests;

use crate::sessions::SignedIn;
#[cfg(feature = "mfa")]
pub use email_codes::EmailCodes;
#[cfg(feature = "mfa")]
pub(crate) use email_codes::{Offered, ProofAudit};
pub use factors::{FirstFactor, PasskeyVerification};
pub use lock::{ContinuedLock, ReverifyLock, SignInLock};
#[cfg(feature = "mfa")]
pub use mfa::SignInDecision;

/// A sign-in waiting for its second-factor step, on its account locked by
/// [`AccountStore::lock_first_factor`](crate::accounts::AccountStore::lock_first_factor) (a new
/// session, [`NewSession`]) or [`AccountStore::reverify`](crate::accounts::AccountStore::reverify)
/// (in place, [`InPlace`]), at stage `S` of the lock order. It signs nobody in: only the
/// second-factor step completes it, in the same transaction (`MfaStore::second_factor_in` with
/// feature `mfa`, or [`NoSecondFactors::sign_in`]), at the `Mfa` stage, with the purpose's input
/// ([`SignInPurpose`]). Dropping it completes nothing.
///
/// Between the two steps the product's own SQL (its flow or credential rows) runs under the
/// account's lock, through [`Self::auth`]; the second-factor step takes the sign-in as the
/// product holds it and moves the lock order on itself (#704).
///
/// ```compile_fail,E0277
/// # fn copied<T: Clone>(_: &T) {}
/// # fn pending(pending: aster_forge_auth::sign_in::PendingSignIn<'_>) {
/// copied(&pending);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a pending sign-in completes only through the second-factor step"]
pub struct PendingSignIn<'t, S = stage::Account, P = NewSession> {
    held: Held<'t, S>,
    purpose: P,
    /// Which sign-in this is, in this process: what an `EmailCodes` is bound to.
    id: SignInId,
}

/// One pending sign-in among those of this process, so a value computed for it (its
/// `EmailCodes`) is refused for any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SignInId(u64);

impl SignInId {
    fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

impl<'t, S, P> PendingSignIn<'t, S, P> {
    fn new(held: Held<'t, S>, purpose: P) -> Self {
        Self {
            held,
            purpose,
            id: SignInId::next(),
        }
    }

    /// Which sign-in this is.
    #[cfg(feature = "mfa")]
    pub(crate) const fn id(&self) -> SignInId {
        self.id
    }

    /// The account, as read under the lock.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.held.account()
    }

    /// The store's clock, read once, after the lock.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.held.locked_at()
    }

    /// The witness, for the product's own SQL under the account's lock
    /// ([`AuthTxn::transaction`]: its credential or flow rows, say).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, S> {
        self.held.auth()
    }

    /// Moves forward to stage `Next` of the lock order. For Forge's stores and their tests: no
    /// product calls it (#704); the second-factor step and the email codes take the sign-in as
    /// the product holds it.
    pub fn advance<Next>(self) -> PendingSignIn<'t, Next, P>
    where
        S: Precedes<Next>,
    {
        PendingSignIn {
            held: self.held.advance(),
            purpose: self.purpose,
            id: self.id,
        }
    }
}

impl<'t, P: SignInPurpose> PendingSignIn<'t, stage::Mfa, P> {
    /// What the second-factor step is to do with `input`, judged on the account under the lock.
    fn plan<'a>(&self, input: P::Input<'a>) -> Plan<'a> {
        purpose::Complete::plan(&self.purpose, self.held.account(), input)
    }

    /// The witness, for the second-factor step's own reads and writes.
    #[cfg(feature = "mfa")]
    const fn step_auth(&self) -> &AuthTxn<'t, stage::Mfa> {
        self.held.auth()
    }

    /// Completes the sign-in: only the second-factor step calls it, once the second factor
    /// passed or the account needs none. Confirming in place writes the session's sign-in time;
    /// a continued sign-in deletes its pending row.
    async fn complete(self) -> Result<P::Done<'t>, aster_forge_db::DbError> {
        purpose::Complete::complete(self.purpose, self.held).await
    }

    /// What to answer when a code is needed: a new sign-in starts its pending row.
    #[cfg(feature = "mfa")]
    async fn needed(self) -> Result<P::Needed, aster_forge_db::DbError> {
        purpose::Complete::needed(self.purpose, self.held).await
    }

    /// The sign-in can never complete: a continued one deletes its pending row and clears its
    /// cookie.
    #[cfg(feature = "mfa")]
    async fn abandon(self) -> Result<P::Ended, aster_forge_db::DbError> {
        purpose::Complete::abandon(self.purpose, self.held).await
    }
}

#[cfg(feature = "mfa")]
impl<S, P: SignInPurpose> PendingSignIn<'_, S, P> {
    /// Whether an email code may pass this sign-in's second-factor step at all.
    pub(crate) const fn takes_email_codes() -> bool {
        <P as purpose::Complete>::EMAIL_CODES
    }
}

#[cfg(feature = "mfa")]
impl<'t, S, P> PendingSignIn<'t, S, P> {
    /// The account's lock: for a step that does not complete the sign-in (mailing its code).
    pub(crate) fn into_held(self) -> Held<'t, S> {
        self.held
    }
}

/// What the user gave for the second factor of a new session (`MfaStore::second_factor_in` with
/// feature `mfa`, or [`NoSecondFactors::sign_in`]).
#[derive(Clone, Copy)]
pub enum SecondFactorInput<'a> {
    /// Nothing yet: enough only for an account without a second factor.
    None,
    /// A TOTP code.
    Totp(&'a str),
    /// A recovery code.
    RecoveryCode(&'a str),
    /// A code mailed to the account's address (`AccountFlows::send_email_code_in`), for an
    /// account whose second factors include email codes (`MfaStore::second_factor_in`'s
    /// `EmailCodes`).
    EmailCode(&'a str),
}

impl std::fmt::Debug for SecondFactorInput<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::None => "None",
            Self::Totp(_) => "Totp(..)",
            Self::RecoveryCode(_) => "RecoveryCode(..)",
            Self::EmailCode(_) => "EmailCode(..)",
        })
    }
}

/// What a signed-in user gives to confirm in place who they are
/// ([`AccountStore::reverify`](crate::accounts::AccountStore::reverify)). The live session already
/// counts as one factor (47, 2026-12-09), so:
///
/// | Account | Confirms | Refused |
/// |---|---|---|
/// | With active TOTP | [`Self::Totp`] alone, taking one attempt of the budget first; a passkey with user verification | a password or a passkey with presence only ("ask for the code"); a recovery code, which is for a lost device: sign out and sign in with it |
/// | Without a second factor | a password (through the `CredentialVerifier`, with its backoff); a passkey | a code |
///
/// Whether the account has TOTP is read under its lock.
#[derive(Clone, Copy)]
pub enum ReverifyInput<'a> {
    /// A first factor of this account at its current version: a password
    /// ([`FirstFactor::password`]) or a passkey ([`FirstFactor::passkey`]).
    FirstFactor(&'a FirstFactor),
    /// A TOTP code.
    Totp(&'a str),
}

impl std::fmt::Debug for ReverifyInput<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FirstFactor(factor) => {
                formatter.debug_tuple("FirstFactor").field(factor).finish()
            }
            Self::Totp(_) => formatter.write_str("Totp(..)"),
        }
    }
}

/// What a pending sign-in completes into, and with which input: [`NewSession`] and
/// [`Continued`] with a [`SecondFactorInput`], [`InPlace`] with a [`ReverifyInput`]. Sealed.
pub trait SignInPurpose: purpose::Complete + Sync {}

/// The seal of [`SignInPurpose`], and what only the second-factor step calls.
mod purpose {
    use super::{Account, Held, stage};

    /// What the second-factor step does, judged under the account's lock.
    #[derive(Clone, Copy)]
    pub enum Plan<'a> {
        /// Complete.
        Accept,
        /// Complete when the account has no active TOTP; else ask for the code.
        UnlessTotp,
        /// Check a TOTP code.
        Totp(&'a str),
        /// Check a recovery code.
        RecoveryCode(&'a str),
        /// Check an email code.
        EmailCode(&'a str),
        /// A continued sign-in: with the account's active TOTP, ask for the code or check the
        /// one given; without one, the sign-in waited for a factor that is gone, so start over,
        /// spending nothing.
        Pending(super::SecondFactorInput<'a>),
        /// Refuse.
        Refuse,
    }

    /// What a sign-in of this purpose takes and gives.
    pub trait Complete: Sized {
        /// Whether an email code may pass the step: a new session or a continued sign-in; not a
        /// confirmation in place (the live session and a mailbox would be the same person's
        /// reach, pending 47).
        const EMAIL_CODES: bool;

        /// What the user gives at the second-factor step.
        type Input<'a>: Copy;
        /// [`super::SignedIn`] or [`super::Reverified`].
        type Done<'t>: std::fmt::Debug;
        /// What the user is to bring back when a code is needed: a new sign-in's
        /// [`PendingToken`](crate::sessions::PendingToken); nothing for a continued sign-in or a
        /// confirmation in place, which already have their own.
        #[cfg(feature = "mfa")]
        type Needed: std::fmt::Debug;
        /// What "sign in again" carries when the factor a sign-in waited for is gone: the
        /// clearing of a continued sign-in's cookie; nothing for the others.
        #[cfg(feature = "mfa")]
        type Ended: std::fmt::Debug;

        /// The pending row's id of a continued sign-in, which its email codes are bound to;
        /// `None` for the others (a new session has no row yet, so no code was mailed for it).
        fn pending_row(&self) -> Option<&str> {
            None
        }

        /// What the step is to do with `input`, on `account` as read under its lock.
        fn plan<'a>(&self, account: &Account, input: Self::Input<'a>) -> Plan<'a>;

        /// Completes the sign-in on `held`.
        fn complete(
            self,
            held: Held<'_, stage::Mfa>,
        ) -> impl Future<Output = Result<Self::Done<'_>, aster_forge_db::DbError>> + Send;

        /// What to answer when a code is needed, on `held`: a new sign-in starts its pending row.
        #[cfg(feature = "mfa")]
        fn needed(
            self,
            held: Held<'_, stage::Mfa>,
        ) -> impl Future<Output = Result<Self::Needed, aster_forge_db::DbError>> + Send;

        /// The sign-in can never complete (the factor it waited for is gone): a continued
        /// sign-in deletes its pending row on `held` and clears its cookie; nothing for the
        /// others.
        #[cfg(feature = "mfa")]
        fn abandon(
            self,
            held: Held<'_, stage::Mfa>,
        ) -> impl Future<Output = Result<Self::Ended, aster_forge_db::DbError>> + Send;
    }
}

/// A sign-in that issues a new session
/// ([`AccountStore::lock_first_factor`](crate::accounts::AccountStore::lock_first_factor)): it
/// completes into a [`SignedIn`], with a [`SecondFactorInput`].
#[derive(Debug)]
pub struct NewSession {
    factors: Factors,
    origin: SessionOrigin,
}

impl NewSession {
    const fn new(factors: Factors, origin: SessionOrigin) -> Self {
        Self { factors, origin }
    }
}

impl SignInPurpose for NewSession {}

impl purpose::Complete for NewSession {
    const EMAIL_CODES: bool = true;
    type Input<'a> = SecondFactorInput<'a>;
    type Done<'t> = SignedIn<'t>;
    #[cfg(feature = "mfa")]
    type Needed = crate::sessions::PendingToken;
    #[cfg(feature = "mfa")]
    type Ended = ();

    fn plan<'a>(&self, _account: &Account, input: Self::Input<'a>) -> Plan<'a> {
        match (self.factors, input) {
            (Factors::Both, _) => Plan::Accept,
            (Factors::FirstOnly, SecondFactorInput::Totp(code)) => Plan::Totp(code),
            (Factors::FirstOnly, SecondFactorInput::RecoveryCode(code)) => Plan::RecoveryCode(code),
            (Factors::FirstOnly, SecondFactorInput::None) => Plan::UnlessTotp,
            (Factors::FirstOnly, SecondFactorInput::EmailCode(code)) => Plan::EmailCode(code),
        }
    }

    fn complete(
        self,
        held: Held<'_, stage::Mfa>,
    ) -> impl Future<Output = Result<SignedIn<'_>, aster_forge_db::DbError>> + Send {
        std::future::ready(Ok(SignedIn::new(held, self.origin)))
    }

    #[cfg(feature = "mfa")]
    async fn needed(
        self,
        held: Held<'_, stage::Mfa>,
    ) -> Result<crate::sessions::PendingToken, aster_forge_db::DbError> {
        crate::sessions::pending::start(
            &held.auth().transaction(),
            held.account(),
            held.locked_at(),
            self.origin,
        )
        .await
    }

    #[cfg(feature = "mfa")]
    fn abandon(
        self,
        _held: Held<'_, stage::Mfa>,
    ) -> impl Future<Output = Result<(), aster_forge_db::DbError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// A sign-in continued from its pending row
/// ([`AccountStore::continue_sign_in`](crate::accounts::AccountStore::continue_sign_in)): the
/// first factor passed in an earlier request, so it completes into a [`SignedIn`] only with a code
/// ([`SecondFactorInput::Totp`] or [`SecondFactorInput::RecoveryCode`]) of the account's active
/// TOTP, and completing deletes the row, so the token signs in once. When the account no longer
/// has TOTP, the step answers "sign in again" without taking an attempt.
#[derive(Debug)]
pub struct Continued {
    pending: String,
    origin: SessionOrigin,
    /// The clearing of the sign-in's cookie, for every answer that ends it.
    clear: CookieIntent,
}

impl Continued {
    const fn new(pending: String, origin: SessionOrigin, clear: CookieIntent) -> Self {
        Self {
            pending,
            origin,
            clear,
        }
    }
}

impl<S> PendingSignIn<'_, S, Continued> {
    /// The pending sign-in's id, for the product's extras row.
    #[must_use]
    pub fn pending_id(&self) -> &str {
        &self.purpose.pending
    }
}

impl SignInPurpose for Continued {}

impl purpose::Complete for Continued {
    const EMAIL_CODES: bool = true;
    type Input<'a> = SecondFactorInput<'a>;
    /// Signed in, and the sign-in's cookie cleared: put [`Answered::cookies`] on the response.
    type Done<'t> = Answered<SignedIn<'t>>;
    #[cfg(feature = "mfa")]
    type Needed = ();
    #[cfg(feature = "mfa")]
    type Ended = CookieIntent;

    fn pending_row(&self) -> Option<&str> {
        Some(&self.pending)
    }

    fn plan<'a>(&self, _account: &Account, input: Self::Input<'a>) -> Plan<'a> {
        Plan::Pending(input)
    }

    async fn complete(
        self,
        held: Held<'_, stage::Mfa>,
    ) -> Result<Answered<SignedIn<'_>>, aster_forge_db::DbError> {
        crate::sessions::pending::delete(&held.auth().transaction(), &self.pending).await?;
        Ok(Answered::new(
            SignedIn::new(held, self.origin),
            vec![self.clear],
        ))
    }

    #[cfg(feature = "mfa")]
    fn needed(
        self,
        _held: Held<'_, stage::Mfa>,
    ) -> impl Future<Output = Result<(), aster_forge_db::DbError>> + Send {
        std::future::ready(Ok(()))
    }

    #[cfg(feature = "mfa")]
    async fn abandon(
        self,
        held: Held<'_, stage::Mfa>,
    ) -> Result<CookieIntent, aster_forge_db::DbError> {
        crate::sessions::pending::delete(&held.auth().transaction(), &self.pending).await?;
        Ok(self.clear)
    }
}

/// A signed-in user confirming in place who they are
/// ([`AccountStore::reverify`](crate::accounts::AccountStore::reverify)): it
/// completes into a [`Reverified`] for their session, with a [`ReverifyInput`].
#[derive(Debug)]
pub struct InPlace {
    session: SessionId,
}

impl InPlace {
    const fn new(session: SessionId) -> Self {
        Self { session }
    }
}

impl SignInPurpose for InPlace {}

/// What a confirmation in place does with `input` for `account`: also what the password change
/// takes of its second factor (#861, `MfaStore::check_in_place_in`).
fn in_place_plan<'a>(account: &Account, input: ReverifyInput<'a>) -> Plan<'a> {
    match input {
        ReverifyInput::FirstFactor(factor)
            if factor.account != account.id()
                || factor.session_version != account.session_version() =>
        {
            Plan::Refuse
        }
        ReverifyInput::FirstFactor(factor) => match factor.factors {
            Factors::Both => Plan::Accept,
            Factors::FirstOnly => Plan::UnlessTotp,
        },
        ReverifyInput::Totp(code) => Plan::Totp(code),
    }
}

impl purpose::Complete for InPlace {
    const EMAIL_CODES: bool = false;
    type Input<'a> = ReverifyInput<'a>;
    type Done<'t> = Reverified<'t>;
    #[cfg(feature = "mfa")]
    type Needed = ();
    #[cfg(feature = "mfa")]
    type Ended = ();

    fn plan<'a>(&self, account: &Account, input: Self::Input<'a>) -> Plan<'a> {
        in_place_plan(account, input)
    }

    async fn complete(
        self,
        held: Held<'_, stage::Mfa>,
    ) -> Result<Reverified<'_>, aster_forge_db::DbError> {
        let signed_in_at = held.locked_at();
        // The session's row is locked (`reverify`): move only its sign-in time.
        crate::sessions::update_locked(self.session.as_str())
            .col_expr(
                crate::accounts::entity::session::Column::SignedInAt,
                sea_orm::sea_query::Expr::value(signed_in_at),
            )
            .filter(
                crate::accounts::entity::session::Column::AccountId.eq(held.account().id().get()),
            )
            .exec(&held.auth().transaction())
            .await
            .map_err(aster_forge_db::DbError::from)?;
        Ok(Reverified {
            held,
            session: self.session,
            signed_in_at,
        })
    }

    #[cfg(feature = "mfa")]
    fn needed(
        self,
        _held: Held<'_, stage::Mfa>,
    ) -> impl Future<Output = Result<(), aster_forge_db::DbError>> + Send {
        std::future::ready(Ok(()))
    }

    #[cfg(feature = "mfa")]
    fn abandon(
        self,
        _held: Held<'_, stage::Mfa>,
    ) -> impl Future<Output = Result<(), aster_forge_db::DbError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// A signed-in user confirmed in place who they are, with what [`ReverifyInput`] accepts for the
/// account, under its lock in this transaction: the session's row now holds the new sign-in time,
/// so it counts as just signed in. The session version did not move, so no session ends. Repeat
/// the action that asked for a recent sign-in through [`Self::held`]. Only the second-factor step
/// makes one; it can't leave the transaction's callback.
///
/// ```compile_fail,E0277
/// # fn copied<T: Clone>(_: &T) {}
/// # fn reverified(reverified: aster_forge_auth::sign_in::Reverified<'_>) {
/// copied(&reverified);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "repeat the action in this transaction"]
pub struct Reverified<'t> {
    held: Held<'t, stage::Mfa>,
    session: SessionId,
    signed_in_at: DateTime<Utc>,
}

impl<'t> Reverified<'t> {
    /// The account's lock.
    #[must_use = "the lock is borrowed to act under it"]
    pub const fn held(&self) -> &Held<'t, stage::Mfa> {
        &self.held
    }

    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// Its new sign-in time: the clock read after the account's lock.
    #[must_use]
    pub const fn signed_in_at(&self) -> DateTime<Utc> {
        self.signed_in_at
    }

    /// The account's lock, to move on to later stages.
    pub fn into_held(self) -> Held<'t, stage::Mfa> {
        self.held
    }
}

/// The second-factor step of a product that has no second factors: its database has none of
/// Forge's second-factor tables (`mfa::migrations()`), so no account has one. A product that has
/// them uses `MfaStore` instead, and cannot make this ([`Self::connect`]).
#[derive(Clone, Debug)]
pub struct NoSecondFactors(());

/// The second-factor tables `mfa::migrations()` creates, by name: the MFA domain's entities exist
/// only with feature `mfa`, and a test pins these names to them.
const SECOND_FACTOR_TABLES: [&str; 2] = [
    "aster_forge_auth_totp_factors",
    "aster_forge_auth_recovery_codes",
];

/// Why [`NoSecondFactors::connect`] refused.
#[derive(Debug, thiserror::Error)]
pub enum NoSecondFactorsError {
    /// The database has a second-factor table: complete sign-ins through `MfaStore`.
    #[error("the database has second-factor tables: complete sign-ins through MfaStore")]
    SecondFactorsMigrated,
    /// The catalog could not be read.
    #[error("the second-factor tables could not be looked up")]
    Catalog(#[source] DbError),
}

impl NoSecondFactors {
    /// The step for the database `ready` verified, once its catalog shows none of Forge's
    /// second-factor tables. It asks the database itself, not `ready`'s verified set: a
    /// component that verifies only the account table still sees the TOTP table another one
    /// migrated. It decides once, here: turning on second factors means restarting every
    /// component, or one connected before keeps signing in without them.
    ///
    /// # Errors
    ///
    /// [`NoSecondFactorsError::SecondFactorsMigrated`] when either table, or anything of that
    /// name, exists; [`NoSecondFactorsError::Catalog`] when the catalog query failed.
    pub async fn connect(ready: &ForgeReady) -> Result<Self, NoSecondFactorsError> {
        let missing = ready
            .missing_tables(&SECOND_FACTOR_TABLES)
            .await
            .map_err(NoSecondFactorsError::Catalog)?;
        if missing.len() == SECOND_FACTOR_TABLES.len() {
            Ok(Self(()))
        } else {
            Err(NoSecondFactorsError::SecondFactorsMigrated)
        }
    }

    /// Completes `pending` (a new session or a confirmation in place) with `input`: a password
    /// or a passkey does. A code, a continued sign-in ([`Continued`]), or a first factor of
    /// another account or version does not: there is no second factor to pass. Nothing is written
    /// either way.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`] when confirming in
    /// place could not write the sign-in time; return it so the transaction rolls back.
    pub fn sign_in<'t, S: Precedes<stage::Mfa>, P: SignInPurpose>(
        &self,
        pending: PendingSignIn<'t, S, P>,
        input: P::Input<'_>,
    ) -> impl std::future::Future<Output = Result<Option<P::Done<'t>>, AccountStoreError>> {
        // Forge moves to its own stage: the product passes the sign-in as it holds it.
        // Moving before the future is built keeps one copy of it in the future; an
        // `async fn` would keep both, and this future nests in every sign-in handler.
        let pending = pending.advance::<stage::Mfa>();
        async move {
            match pending.plan(input) {
                Plan::Accept | Plan::UnlessTotp => Ok(Some(pending.complete().await?)),
                Plan::Pending(_)
                | Plan::Totp(_)
                | Plan::RecoveryCode(_)
                | Plan::EmailCode(_)
                | Plan::Refuse => Ok(None),
            }
        }
    }
}
