//! Whether email codes are a second factor of a pending sign-in's account: [`EmailCodes`], which
//! `AccountFlows::email_codes_in` decides and `MfaStore::second_factor_in` takes.

use crate::AccountId;
use crate::accounts::AccountStore;
use crate::verification::VerificationTokenStore;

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
/// Nothing outside Forge can make one:
///
/// ```compile_fail,E0599
/// let _ = aster_forge_auth::sign_in::EmailCodes::NOT_USED;
/// ```
///
/// ```compile_fail,E0451
/// let _ = aster_forge_auth::sign_in::EmailCodes { offered: None };
/// ```
pub struct EmailCodes<'a> {
    offered: Option<Offered<'a>>,
}

/// Email codes offered: the stores that check and prove, and the account they are for.
pub(crate) struct Offered<'a> {
    pub(crate) tokens: &'a VerificationTokenStore,
    pub(crate) accounts: &'a AccountStore,
    pub(crate) account: AccountId,
}

impl<'a> EmailCodes<'a> {
    /// No email codes for this sign-in: the account's answer, or a sign-in that takes none.
    pub(crate) const fn not_offered() -> Self {
        Self { offered: None }
    }

    /// Email codes offered for `account`, checked and proven through these stores.
    pub(crate) const fn offer(
        tokens: &'a VerificationTokenStore,
        accounts: &'a AccountStore,
        account: AccountId,
    ) -> Self {
        Self {
            offered: Some(Offered {
                tokens,
                accounts,
                account,
            }),
        }
    }

    /// The stores, when offered for `account`; `None` otherwise (an offer for another account
    /// offers nothing).
    pub(crate) fn for_account(&self, account: AccountId) -> Option<&Offered<'a>> {
        self.offered
            .as_ref()
            .filter(|offered| offered.account == account)
    }
}

impl EmailCodes<'_> {
    /// No email codes, for tests of TOTP and recovery codes that have no account flows to ask
    /// (feature `test-support`, which a shipping build cannot enable).
    #[cfg(feature = "test-support")]
    #[must_use]
    pub const fn not_offered_for_tests() -> Self {
        Self::not_offered()
    }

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
