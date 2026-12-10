//! The steps of an administrative change that another Forge crate owns (K9): the account's
//! prepared sign-in (`aster_forge_external_auth`), written at the `Flow` stage and checked under the
//! provider's lock at the `Provider` stage, in the administrator's transaction. A product without
//! external sign-in passes [`NoSteps`].

use crate::AuthTxn;
use crate::accounts::Account;
use crate::stage::{Flow, Provider};

use super::error::FlowError;
use super::hooks::AccountHooks;

/// How a prepared account is claimed (design §2.7), as far as the account kernel sees it: the
/// product's [`AccountHooks::may_administer_in`] and [`AccountHooks::admits_in`] decide on it
/// (administrators only by an external id).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaimKind {
    /// The immutable id at one issuer (kind, issuer and id); the address plays no part.
    ExternalId,
    /// A named provider, authoritative for the address's exact domain: ordinary accounts only.
    AuthoritativeEmail,
}

impl ClaimKind {
    /// A stable `snake_case` name for logs and audit details.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExternalId => "external_id",
            Self::AuthoritativeEmail => "authoritative_email",
        }
    }
}

/// What an administrative step is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepEvent {
    /// An account was just created awaiting a claim: write its prepared sign-in.
    Prepared,
    /// "Reset sign-in": write (or replace) its prepared sign-in.
    ResetSignIn,
    /// A temporary password: the account no longer awaits a claim, its prepared sign-in goes.
    PasswordSet,
    /// The account's deletion: its prepared sign-in goes.
    Deleted,
}

/// The steps of an administrative change that another Forge crate owns. Sealed: Forge's
/// [`NoSteps`] and `aster_forge_external_auth`'s steps implement it, nothing else should.
pub trait AdminSteps<H: AccountHooks>: seal::Sealed + Sync {
    /// At the `Flow` stage: the target's prepared sign-in for `event`.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; the transaction rolls back.
    fn at_flow(
        &self,
        txn: &AuthTxn<'_, Flow>,
        target: &Account,
        event: StepEvent,
    ) -> impl Future<Output = Result<(), FlowError<H::Error>>> + Send;

    /// At the `Provider` stage, for [`StepEvent::Prepared`] and [`StepEvent::ResetSignIn`]:
    /// whether the claim method still works under the provider's exclusive lock. `false` rolls
    /// the change back ([`FlowError::ClaimUnworkable`]).
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; the transaction rolls back.
    fn at_provider(
        &self,
        txn: &AuthTxn<'_, Provider>,
        target: &Account,
        event: StepEvent,
    ) -> impl Future<Output = Result<bool, FlowError<H::Error>>> + Send;
}

/// No steps: a product without external sign-in. A reset of the sign-in can't be claimed without
/// them, so it is refused ([`FlowError::ClaimUnworkable`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSteps;

impl seal::Sealed for NoSteps {}

impl<H: AccountHooks> AdminSteps<H> for NoSteps {
    fn at_flow(
        &self,
        _txn: &AuthTxn<'_, Flow>,
        _target: &Account,
        _event: StepEvent,
    ) -> impl Future<Output = Result<(), FlowError<H::Error>>> + Send {
        std::future::ready(Ok(()))
    }

    fn at_provider(
        &self,
        _txn: &AuthTxn<'_, Provider>,
        _target: &Account,
        event: StepEvent,
    ) -> impl Future<Output = Result<bool, FlowError<H::Error>>> + Send {
        std::future::ready(Ok(!matches!(
            event,
            StepEvent::Prepared | StepEvent::ResetSignIn
        )))
    }
}

/// The seal of [`AdminSteps`]: public only for `aster_forge_external_auth`, hidden from the docs
/// and disallowed in products by the shared clippy contract (design §2.4).
#[doc(hidden)]
pub mod seal {
    /// Implemented by [`super::NoSteps`] and `aster_forge_external_auth`'s steps only.
    pub trait Sealed {}
}
