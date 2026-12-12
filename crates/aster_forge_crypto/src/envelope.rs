//! Secret envelopes: the validated `MasterKey` (feature `master-key`), the envelope's text format
//! (`SecretEnvelope`, feature `secret-envelope-format`), and with feature `secret-envelope` the
//! versioned AES-256-GCM envelope (`encrypt_secret`, `decrypt_secret`)
//! and the purpose-bound `SecretSealer` on top of it.

#[cfg(feature = "secret-envelope-format")]
mod format;
#[cfg(feature = "master-key")]
mod master_key;
#[cfg(feature = "secret-envelope")]
mod sealer;
#[cfg(feature = "secret-envelope")]
mod secret_envelope;

#[cfg(feature = "secret-envelope-format")]
pub use format::SecretEnvelope;
#[cfg(feature = "master-key")]
pub use master_key::{
    MAX_MASTER_KEY_BYTES, MIN_MASTER_KEY_BYTES, MIN_MASTER_KEY_DISTINCT_BYTES, MasterKey,
    MasterKeyProblem,
};
#[cfg(feature = "secret-envelope")]
pub use sealer::{OpenedSecret, SealedWith, SecretContext, SecretSealer};
#[cfg(feature = "secret-envelope")]
pub use secret_envelope::{decrypt_secret, encrypt_secret};
