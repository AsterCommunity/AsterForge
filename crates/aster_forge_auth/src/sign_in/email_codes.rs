//! Whether email codes are a second factor of a pending sign-in's account: [`EmailCodes`], which
//! `AccountFlows::email_codes_in` decides (feature `flows`) and `MfaStore::second_factor_in`
//! takes.

use std::marker::PhantomData;

#[cfg(feature = "flows")]
use crate::AccountId;
#[cfg(feature = "flows")]
use crate::accounts::AccountStore;
#[cfg(feature = "flows")]
use crate::verification::VerificationTokenStore;

/// Whether an email code may pass a sign-in's second-factor step, as
/// [`MfaStore::second_factor_in`](crate::mfa::MfaStore::second_factor_in) takes it.
///
/// Only `AccountFlows::email_codes_in` (features `flows` and `mfa`) offers them, under the
/// account's lock: for a new session or a continued sign-in of an account whose address is
/// assumed or proven, when the product's `AccountHooks::email_code_factor_in` says email codes are
/// a second factor of the account. Then a sign-in without TOTP needs a code too (the step asks
/// for one), and an email code passes it. [`Self::NOT_USED`] is for a product that has no email
/// codes: passing it where the product's hook says otherwise skips the product's own rule.
pub struct EmailCodes<'a> {
    #[cfg(feature = "flows")]
    offered: Option<Offered<'a>>,
    marker: PhantomData<&'a ()>,
}

/// Email codes offered: the stores that check and prove, and the account and address they are
/// for.
#[cfg(feature = "flows")]
pub(crate) struct Offered<'a> {
    pub(crate) tokens: &'a VerificationTokenStore,
    pub(crate) accounts: &'a AccountStore,
    pub(crate) account: AccountId,
}

impl EmailCodes<'_> {
    /// No email codes: the account's second factors are its TOTP and recovery codes.
    pub const NOT_USED: Self = Self {
        #[cfg(feature = "flows")]
        offered: None,
        marker: PhantomData,
    };

    /// Whether an email code is a second factor of the sign-in's account.
    #[must_use]
    pub const fn offered(&self) -> bool {
        #[cfg(feature = "flows")]
        {
            self.offered.is_some()
        }
        #[cfg(not(feature = "flows"))]
        {
            false
        }
    }
}

#[cfg(feature = "flows")]
impl<'a> EmailCodes<'a> {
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
            marker: PhantomData,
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

impl std::fmt::Debug for EmailCodes<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EmailCodes")
            .field("offered", &self.offered())
            .finish()
    }
}
