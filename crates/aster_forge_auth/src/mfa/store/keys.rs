//! [`MfaSecretKeys`]: the master keys TOTP secrets are sealed with, each secret bound to its
//! account and slot.

use aster_forge_crypto::{MasterKey, SealedWith, SecretContext, SecretSealer};

use crate::AccountId;
use crate::mfa::totp::TotpSecret;

use super::{MfaStore, MfaStoreError, Result};

/// The sealing purpose of TOTP secrets; a persistence contract.
const SECRET_CONTEXT: SecretContext =
    SecretContext::new("com.astercosm.forge.auth.mfa/totp-secret/v1");

/// The keys TOTP secrets are sealed with: the current master key, and optionally the previous
/// one during a key rotation (secrets it opens are sealed again with the current key when next
/// accepted).
#[derive(Clone)]
pub struct MfaSecretKeys {
    pub(super) sealer: SecretSealer,
}

impl MfaSecretKeys {
    /// Seals with `current`.
    #[must_use]
    pub fn new(current: MasterKey) -> Self {
        Self {
            sealer: SecretSealer::new(SECRET_CONTEXT, current),
        }
    }

    /// Also opens secrets sealed with `previous`.
    #[must_use]
    pub fn with_previous(self, previous: MasterKey) -> Self {
        Self {
            sealer: self.sealer.with_previous(previous),
        }
    }
}

impl std::fmt::Debug for MfaSecretKeys {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MfaSecretKeys(..)")
    }
}

/// The two slots a sealed secret is bound to, part of its AAD.
#[derive(Clone, Copy)]
pub(super) enum Slot {
    Active,
    Pending,
}

pub(super) fn aad(account: AccountId, slot: Slot) -> String {
    let slot = match slot {
        Slot::Active => "active",
        Slot::Pending => "pending",
    };
    format!("totp:{account}:{slot}")
}

impl MfaStore {
    pub(super) fn seal(
        &self,
        account: AccountId,
        slot: Slot,
        secret: &TotpSecret,
    ) -> Result<String> {
        self.keys
            .sealer
            .seal(aad(account, slot).as_bytes(), secret.expose_bytes())
            .map_err(MfaStoreError::Sealing)
    }

    /// Opens a stored secret, and says which key opened it: after the previous one, the caller
    /// seals it again with the current key.
    pub(super) fn open(
        &self,
        account: AccountId,
        slot: Slot,
        envelope: &str,
    ) -> Result<(TotpSecret, SealedWith)> {
        let opened = self
            .keys
            .sealer
            .open(aad(account, slot).as_bytes(), envelope)
            .map_err(|error| MfaStoreError::SecretUnreadable(Some(error)))?;
        let secret = TotpSecret::from_bytes(opened.plaintext())
            .ok_or(MfaStoreError::SecretUnreadable(None))?;
        Ok((secret, opened.sealed_with()))
    }
}
