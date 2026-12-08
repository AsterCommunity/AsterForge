//! Constant-time comparison of secret bytes.

/// Whether `left` and `right` are equal, in time that does not depend on where they differ.
///
/// The one comparison for secrets and stored secret hashes (tokens, verification codes,
/// credentials) in Forge and in products: never compare them with `==`, which returns at the
/// first differing byte. Built on [`subtle`]. Lengths are not secret: inputs of different lengths compare unequal
/// at once, so compare values whose length is public (a fixed-size digest, a token of a fixed
/// format).
///
/// ```
/// use aster_forge_crypto::constant_time_eq;
///
/// assert!(constant_time_eq(b"stored-token-hash", b"stored-token-hash"));
/// assert!(!constant_time_eq(b"stored-token-hash", b"stored-token-hasH"));
/// ```
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    use subtle::ConstantTimeEq as _;
    bool::from(left.ct_eq(right))
}

#[cfg(test)]
mod tests;
