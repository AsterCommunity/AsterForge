//! How an account confirms it is you in place, or the way to sign in again when it has no
//! in-place factor: [`ReverifyMethods`].

use super::policy::PasswordSignIn;
use super::{AccountFlows, AccountHooks, FlowError};
use crate::accounts::Account;

/// The way a live account can confirm it is you in place (`AccountStore::reverify` and the
/// second-factor step), or sign in again when it has no factor to confirm with.
///
/// A product reads [`AccountFlows::reverify_methods`] before it opens the "confirm it's you"
/// prompt for an action that asks for a recent sign-in
/// ([`Recency::Recent`](crate::sessions::Recency::Recent)): [`Self::ProviderOnly`] means no form
/// can confirm the account, so the product guides the user to sign in again through its external
/// provider (`ExternalFlows::start_login`) instead of showing a prompt they cannot answer.
///
/// The answer is the first method to offer, so an in-place one whenever the account has any: an
/// active TOTP first (a code alone confirms, whatever else the account has), then the local
/// password, then a passkey. An account may have more than one; the product knows its own
/// passkeys and can read `MfaStore::status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum ReverifyMethods {
    /// Confirm in place with the account's local password (password sign-in is enabled).
    Password,
    /// Confirm in place with a passkey the product holds for the account.
    Passkey,
    /// Confirm in place with a code from the account's active TOTP (feature `mfa`).
    Totp,
    /// No in-place factor exists, and the account has a linked external provider identity to sign
    /// in through again.
    ProviderOnly,
    /// No in-place factor and no linked external provider identity: nothing can confirm the
    /// account.
    Unavailable,
}

impl ReverifyMethods {
    /// Whether the account can confirm in place (with a password, a passkey or a TOTP code),
    /// rather than only signing in again or having no way at all.
    #[must_use]
    pub const fn confirms_in_place(self) -> bool {
        matches!(self, Self::Password | Self::Passkey | Self::Totp)
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// How `account` can confirm it is you when its sign-in is not recent: the first in-place
    /// method it has, else [`ReverifyMethods::ProviderOnly`] when an external provider identity is
    /// linked, else [`ReverifyMethods::Unavailable`].
    ///
    /// Reads without a lock: a hint for the confirmation prompt. The confirmation and the action
    /// that asked for a recent sign-in check their own conditions under the lock as before, and a
    /// factor that changed in between is refused there (the second-factor step refuses one the
    /// account no longer has).
    ///
    /// - An active TOTP counts first (feature `mfa`, read with `MfaStore::status`): its code alone
    ///   confirms in place, while a password alone would still need it.
    /// - The local password counts while password sign-in is enabled in the [`FlowPolicy`].
    /// - The product's passkeys come from [`AccountHooks::has_passkey`]: Forge holds no passkey
    ///   rows.
    /// - With feature `external`, a linked external identity makes [`ReverifyMethods::ProviderOnly`]
    ///   when no in-place method exists.
    ///
    /// # Errors
    ///
    /// The product's hook error ([`FlowError::Hook`]), the MFA store, or the database.
    ///
    /// [`FlowPolicy`]: super::FlowPolicy
    pub async fn reverify_methods(
        &self,
        account: &Account,
    ) -> Result<ReverifyMethods, FlowError<H::Error>> {
        #[cfg(feature = "mfa")]
        if let super::SecondFactors::Mfa(store) = &self.inner.second_factors
            && store.status(account.id()).await?.totp_enabled_at.is_some()
        {
            return Ok(ReverifyMethods::Totp);
        }
        if account.has_password()
            && self.inner.policy().password_sign_in() == PasswordSignIn::Enabled
        {
            return Ok(ReverifyMethods::Password);
        }
        if self
            .inner
            .hooks
            .has_passkey(account)
            .await
            .map_err(FlowError::Hook)?
        {
            return Ok(ReverifyMethods::Passkey);
        }
        #[cfg(feature = "external")]
        if self.inner.identities.any_for_account(account.id()).await? {
            return Ok(ReverifyMethods::ProviderOnly);
        }
        Ok(ReverifyMethods::Unavailable)
    }
}
