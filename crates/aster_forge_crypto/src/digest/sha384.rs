//! SHA-384 (feature `sha384`) for protocol-binding comparisons.

use sha2::{Digest as _, Sha384};

/// Incremental SHA-384 whose finalized bytes are suitable for `at_hash` and equivalent
/// protocol-defined truncation. `Debug` never exposes the input or chaining state.
#[derive(Clone, Default)]
pub struct Sha384Hasher(Sha384);

impl Sha384Hasher {
    /// A hasher over no input yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends bytes exactly as given.
    pub fn update(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.update(bytes);
        self
    }

    /// The 48-byte SHA-384 digest of everything appended.
    #[must_use]
    pub fn finalize(self) -> [u8; 48] {
        self.0.finalize().into()
    }
}

impl std::fmt::Debug for Sha384Hasher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Sha384Hasher(..)")
    }
}
