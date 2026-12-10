//! The steps of an administrative change that another Forge crate owns (K9): the account's
//! prepared sign-in (`aster_forge_external_auth`), written at the `Flow` stage or under the
//! provider's lock at the `Provider` stage, in the administrator's transaction. The steps are
//! fixed when the [`AccountFlows`](super::AccountFlows) are built: `aster_forge_external_auth`'s
//! `ClaimSteps` for a product with external sign-in, [`NoSteps`] for one without. No call
//! chooses them.

use crate::AuthTxn;
use crate::accounts::Account;
use crate::stage::{Flow, Provider};

use super::error::FlowError;
use super::hooks::AccountHooks;

/// How a prepared account is claimed (design §2.7), as far as the account kernel sees it.
///
/// **The product's rule, in one place:** an administrator's account is prepared, and claimed,
/// only by [`Self::ExternalId`]. The product applies it in [`AccountHooks::may_administer_in`]
/// (a [`super::AdminChange::ResetSignIn`]), in [`AccountHooks::admits_in`] (a claim, on the
/// locked profile), and before it sets an administrator's role on a prepared account.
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

/// The claim method an administrator chose (design §2.7). `provider` is the product's provider
/// row id (`aster_forge_external_auth`'s `ProviderId`): the id's kind and issuer, and the
/// authority, are that provider's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaimMethod<'a> {
    /// The immutable id the provider reports for the person.
    ExternalId {
        /// The provider row the id is looked up at.
        provider: i64,
        /// The id (an OIDC `sub`, a GitHub `id`, an Entra `oid`).
        id: &'a str,
    },
    /// The provider, authoritative for the address's exact domain.
    AuthoritativeEmail {
        /// The provider row.
        provider: i64,
    },
}

impl ClaimMethod<'_> {
    /// Its kind.
    #[must_use]
    pub const fn kind(&self) -> ClaimKind {
        match self {
            Self::ExternalId { .. } => ClaimKind::ExternalId,
            Self::AuthoritativeEmail { .. } => ClaimKind::AuthoritativeEmail,
        }
    }

    /// Its provider row.
    #[must_use]
    pub const fn provider(&self) -> i64 {
        match self {
            Self::ExternalId { provider, .. } | Self::AuthoritativeEmail { provider } => *provider,
        }
    }
}

/// What an administrative step is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepEvent<'a> {
    /// An account was just created awaiting its claim by this method: write its preparation.
    Prepared(ClaimMethod<'a>),
    /// "Reset sign-in" with this method: write (or replace) its preparation.
    ResetSignIn(ClaimMethod<'a>),
    /// A temporary password: the account no longer awaits a claim, its preparation goes.
    PasswordSet,
    /// An administrator changed the address: a preparation by the address's authority goes.
    EmailChanged,
    /// The account's deletion: its preparation goes.
    Deleted,
}

/// The steps of an administrative change that another Forge crate owns. Implemented by Forge's
/// [`NoSteps`] and `aster_forge_external_auth`'s `ClaimSteps`.
pub trait AdminSteps<H: AccountHooks>: Send + Sync + 'static {
    /// At the `Flow` stage: the target's preparation for `event`.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; the transaction rolls back.
    fn at_flow(
        &self,
        txn: &AuthTxn<'_, Flow>,
        target: &Account,
        event: StepEvent<'_>,
    ) -> impl Future<Output = Result<(), FlowError<H::Error>>> + Send;

    /// At the `Provider` stage, for [`StepEvent::Prepared`] and [`StepEvent::ResetSignIn`]:
    /// whether the claim method works under the provider's exclusive lock, its preparation
    /// written if so. `false` rolls the change back ([`FlowError::ClaimUnworkable`]).
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; the transaction rolls back.
    fn at_provider(
        &self,
        txn: &AuthTxn<'_, Provider>,
        target: &Account,
        event: StepEvent<'_>,
    ) -> impl Future<Output = Result<bool, FlowError<H::Error>>> + Send;
}

/// No steps: a product without external sign-in. A preparation or a reset of the sign-in can't
/// be claimed without them, so it is refused ([`FlowError::ClaimUnworkable`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSteps;

impl<H: AccountHooks> AdminSteps<H> for NoSteps {
    fn at_flow(
        &self,
        _txn: &AuthTxn<'_, Flow>,
        _target: &Account,
        _event: StepEvent<'_>,
    ) -> impl Future<Output = Result<(), FlowError<H::Error>>> + Send {
        std::future::ready(Ok(()))
    }

    fn at_provider(
        &self,
        _txn: &AuthTxn<'_, Provider>,
        _target: &Account,
        event: StepEvent<'_>,
    ) -> impl Future<Output = Result<bool, FlowError<H::Error>>> + Send {
        std::future::ready(Ok(!matches!(
            event,
            StepEvent::Prepared(_) | StepEvent::ResetSignIn(_)
        )))
    }
}
