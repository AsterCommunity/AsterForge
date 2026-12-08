//! The hash an external-auth secret is persisted and looked up by.

/// The SHA-256 hash, as 64 lowercase hex characters, of an external-auth secret: an OAuth/OIDC
/// `state`, a flow token, a browser-binding proof. Returned by [`state_hash`](super::state_hash)
/// and [`token_hash`](super::token_hash), the only ways to make one.
///
/// Products store [`as_str`](Self::as_str) (or the `String` from `From`) in their column and
/// look rows up by it. Comparisons are constant-time
/// ([`aster_forge_crypto::constant_time_eq`]): with another `TokenHash`, or with a stored column
/// (`PartialEq<str>`, `PartialEq<&str>`, the hash on the left). There is deliberately no
/// constructor from a string: a value read back from the database is compared as `&str` and
/// never becomes a `TokenHash`, so a raw token or an unrelated column cannot pass for one.
///
/// ```
/// use aster_forge_external_auth::normalize::token_hash;
///
/// // Persist the hash, never the token.
/// let stored: String = token_hash("browser-proof").into();
/// // A later request presents the proof; compare its hash with the stored column.
/// assert!(token_hash("browser-proof") == stored.as_str());
/// assert!(token_hash("another-proof") != stored.as_str());
/// ```
#[derive(Clone, Debug)]
pub struct TokenHash(String);

impl TokenHash {
    pub(super) fn of(secret: &str) -> Self {
        Self(aster_forge_crypto::sha256_hex(secret.as_bytes()))
    }

    /// The hash as 64 lowercase hex characters, the form products persist and query by.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PartialEq for TokenHash {
    fn eq(&self, other: &Self) -> bool {
        aster_forge_crypto::constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Eq for TokenHash {}

impl PartialEq<str> for TokenHash {
    /// Constant-time comparison with a stored hash column.
    fn eq(&self, stored: &str) -> bool {
        aster_forge_crypto::constant_time_eq(self.0.as_bytes(), stored.as_bytes())
    }
}

impl PartialEq<&str> for TokenHash {
    /// Constant-time comparison with a stored hash column.
    fn eq(&self, stored: &&str) -> bool {
        *self == **stored
    }
}

impl From<TokenHash> for String {
    fn from(hash: TokenHash) -> Self {
        hash.0
    }
}
