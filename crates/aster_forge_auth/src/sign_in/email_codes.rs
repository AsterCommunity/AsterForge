//! Whether email codes are a second factor of a pending sign-in's account: [`EmailCodes`], which
//! `AccountFlows::email_codes_in` decides and `MfaStore::second_factor_in` takes.

use super::SignInId;
use crate::AccountId;
use crate::accounts::AccountStore;
use crate::verification::VerificationTokenStore;
use aster_forge_audit::{AuditLogCreate, AuditLogStore};

/// Whether an email code may pass a sign-in's second-factor step, as
/// [`MfaStore::second_factor_in`](crate::mfa::MfaStore::second_factor_in) takes it.
///
/// Only [`AccountFlows::email_codes_in`](crate::flows::AccountFlows::email_codes_in) makes one,
/// under the account's lock: offered for a new session or a continued sign-in of an account
/// whose address is assumed or proven, when the product's
/// [`AccountHooks::email_code_factor_in`](crate::flows::AccountHooks::email_code_factor_in) says
/// email codes are a second factor of the account; not offered otherwise. So the step always
/// runs with the product's own answer: a product without email codes returns `false` from the
/// hook, and still asks. Offered, a sign-in without TOTP needs a code too (the step asks for one),
/// and an email code passes it.
///
/// It is bound to the account and the pending sign-in it was computed for, offered or not: the
/// step refuses it for any other (`MfaStoreError::EmailCode` with
/// [`EmailCodeError::AnotherSignIn`](crate::mfa::EmailCodeError::AnotherSignIn)), so an answer
/// kept from another account or an earlier sign-in can't stand in for this one's.
///
/// Nothing outside Forge can make one:
///
/// ```compile_fail,E0624
/// # fn not_offered() {
/// // The constructor exists, crate-private.
/// let _ = aster_forge_auth::sign_in::EmailCodes::not_offered;
/// # }
/// ```
///
/// ```compile_fail,E0451
/// # fn forge(account: aster_forge_auth::AccountId) {
/// let _ = aster_forge_auth::sign_in::EmailCodes { account, offered: None, ..todo!() };
/// # }
/// ```
pub struct EmailCodes<'a> {
    account: AccountId,
    sign_in: SignInId,
    offered: Option<Offered<'a>>,
}

/// Email codes offered: the stores that check and prove them, and the audit of the proof.
pub(crate) struct Offered<'a> {
    pub(crate) tokens: &'a VerificationTokenStore,
    pub(crate) accounts: &'a AccountStore,
    pub(crate) audit: &'a AuditLogStore,
    /// The proof's audit entry (`AccountEvent::ProvenByEmailCode`), written only when a code
    /// proves the address.
    pub(crate) proof: ProofAudit,
}

/// The audit entry of an email code's proof, as `AccountFlows::email_codes_in` left it.
pub(crate) enum ProofAudit {
    /// No code proves anything here (the address is not assumed): none was composed, and a
    /// decision to prove is the lifecycle's and the offer's rules apart.
    NoProof,
    /// The product audits no such entry (`AccountHooks::flow_audit` answered `None`).
    NotAudited,
    /// The entry the product composed, under its own key.
    Entry(AuditLogCreate),
}

impl<'a> EmailCodes<'a> {
    /// No email codes for the sign-in `sign_in` of `account`: the account's answer, or a sign-in
    /// that takes none.
    pub(crate) const fn not_offered(account: AccountId, sign_in: SignInId) -> Self {
        Self {
            account,
            sign_in,
            offered: None,
        }
    }

    /// Email codes offered for the sign-in `sign_in` of `account`, checked and proven through
    /// `offered`.
    pub(crate) fn offer(account: AccountId, sign_in: SignInId, offered: Offered<'a>) -> Self {
        Self {
            account,
            sign_in,
            offered: Some(offered),
        }
    }

    /// The stores, when offered; for the sign-in this was computed for only (`Err` otherwise).
    pub(crate) fn for_sign_in(
        &self,
        account: AccountId,
        sign_in: SignInId,
    ) -> Result<Option<&Offered<'a>>, crate::mfa::EmailCodeError> {
        if self.account == account && self.sign_in == sign_in {
            Ok(self.offered.as_ref())
        } else {
            Err(crate::mfa::EmailCodeError::AnotherSignIn)
        }
    }
}

impl EmailCodes<'_> {
    /// Whether an email code is a second factor of the sign-in's account.
    #[must_use]
    pub const fn offered(&self) -> bool {
        self.offered.is_some()
    }
}

impl std::fmt::Debug for EmailCodes<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EmailCodes")
            .field("offered", &self.offered())
            .finish()
    }
}
