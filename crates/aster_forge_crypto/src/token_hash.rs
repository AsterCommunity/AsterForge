//! [`TokenHash`]: the hash a stored secret is persisted and looked up by (feature `sha256`).

/// The SHA-256 hash, as 64 lowercase hex characters, of a secret that is stored only as its hash
/// and later presented again: an OAuth/OIDC `state`, a flow token, a browser-binding proof, a
/// login-flow proof. [`Self::of`] is the only way to make one.
///
/// Products store [`as_str`](Self::as_str) (or the `String` from `From`) in their column and
/// look rows up by it. Comparisons are constant-time ([`crate::constant_time_eq`]): with another
/// `TokenHash`, or with a stored column (`PartialEq<str>`, `PartialEq<&str>`, the hash on the
/// left). There is deliberately no constructor from a hash string: a value read back from the
/// database is compared as `&str` and never becomes a `TokenHash`, so a raw token or an
/// unrelated column cannot pass for one.
///
/// It suits a high-entropy secret, which an unkeyed hash protects. A short or guessable one (a
/// numeric code) needs a keyed hash instead.
///
/// ```
/// use aster_forge_crypto::TokenHash;
///
/// // Persist the hash, never the token.
/// let stored: String = TokenHash::of("browser-proof").into();
/// // A later request presents the proof; compare its hash with the stored column.
/// assert!(TokenHash::of("browser-proof") == stored.as_str());
/// assert!(TokenHash::of("another-proof") != stored.as_str());
/// ```
///
/// There is no constructor from a string that is already a hash:
///
/// ```compile_fail,E0423
/// let _ = aster_forge_crypto::TokenHash(String::from("e3b0c442"));
/// ```
#[derive(Clone, Debug)]
pub struct TokenHash(String);

impl TokenHash {
    /// The hash of `secret`: SHA-256 of its UTF-8 bytes, as 64 lowercase hex characters.
    #[must_use]
    pub fn of(secret: &str) -> Self {
        Self(crate::sha256_hex(secret.as_bytes()))
    }

    /// The hash as 64 lowercase hex characters, the form products persist and query by.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PartialEq for TokenHash {
    fn eq(&self, other: &Self) -> bool {
        crate::constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Eq for TokenHash {}

impl PartialEq<str> for TokenHash {
    /// Constant-time comparison with a stored hash column.
    fn eq(&self, stored: &str) -> bool {
        crate::constant_time_eq(self.0.as_bytes(), stored.as_bytes())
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

#[cfg(test)]
mod tests;
