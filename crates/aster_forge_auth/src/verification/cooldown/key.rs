//! The key cooldown subjects are digested with ([`CooldownKey`]).

use aster_forge_crypto::{HmacSha256Key, MasterKey};

/// The HKDF label [`CooldownKey::derive`] uses; versioned, so another derivation is a new label.
pub const COOLDOWN_KEY_LABEL: &str = "aster-forge/verification-cooldown/v1";

/// The key cooldown subjects are digested with (HMAC-SHA-256). A cooldown's subject may be an
/// address nobody registered: the table stores only this keyed digest, which a copy of the table
/// cannot reverse by hashing candidate addresses without the key.
///
/// Derived from the product's master key, so every instance computes the same digests. Rotating
/// the master key only ends running cooldowns early (their rows no longer match). `Debug` hides
/// it, and it is zeroed on drop ([`HmacSha256Key`]).
#[derive(Clone)]
pub struct CooldownKey(HmacSha256Key);

impl CooldownKey {
    /// The key derived from `master`: HKDF-SHA256 with the fixed label [`COOLDOWN_KEY_LABEL`].
    #[must_use]
    pub fn derive(master: &MasterKey) -> Self {
        Self(HmacSha256Key::derive(master, COOLDOWN_KEY_LABEL))
    }

    /// The stored digest of an encoded subject: lowercase hex HMAC-SHA-256 over its bytes.
    pub(super) fn digest(&self, encoded: &str) -> String {
        self.0.mac_hex(&[encoded.as_bytes()])
    }
}

impl std::fmt::Debug for CooldownKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CooldownKey(..)")
    }
}
