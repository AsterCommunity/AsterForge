//! The key cooldown subjects are digested with ([`CooldownKey`]).

use std::sync::Arc;

use aster_forge_crypto::{MasterKey, bytes_to_hex};
use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use zeroize::Zeroizing;

/// The HKDF label [`CooldownKey::derive`] uses; versioned, so another derivation is a new label.
pub const COOLDOWN_KEY_LABEL: &str = "aster-forge/verification-cooldown/v1";

/// The key cooldown subjects are digested with (HMAC-SHA-256). A cooldown's subject may be an
/// address nobody registered: the table stores only this keyed digest, which a copy of the table
/// cannot reverse by hashing candidate addresses without the key.
///
/// Derived from the product's master key, so every instance computes the same digests. Rotating
/// the master key only ends running cooldowns early (their rows no longer match). `Debug` hides
/// it, and it is zeroed on drop.
#[derive(Clone)]
pub struct CooldownKey(Arc<Zeroizing<[u8; HMAC_BLOCK_BYTES]>>);

/// SHA-256's block: HMAC zero-pads a shorter key to it.
const HMAC_BLOCK_BYTES: usize = 64;

impl CooldownKey {
    /// The key derived from `master`: HKDF-SHA256 with the fixed label [`COOLDOWN_KEY_LABEL`].
    #[must_use]
    pub fn derive(master: &MasterKey) -> Self {
        let subkey = master.derive_subkey(COOLDOWN_KEY_LABEL);
        // Zero-padded to the block, which is how HMAC uses a key of at most one block: the MAC
        // equals HMAC under the 32-byte subkey, and building it cannot fail.
        let mut block = Zeroizing::new([0_u8; HMAC_BLOCK_BYTES]);
        block[..subkey.len()].copy_from_slice(&subkey[..]);
        Self(Arc::new(block))
    }

    /// The stored digest of an encoded subject: lowercase hex HMAC-SHA-256 over its bytes.
    pub(super) fn digest(&self, encoded: &str) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new((&**self.0).into());
        mac.update(encoded.as_bytes());
        bytes_to_hex(&mac.finalize().into_bytes())
    }
}

impl std::fmt::Debug for CooldownKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CooldownKey(..)")
    }
}
