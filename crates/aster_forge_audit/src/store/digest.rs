//! The request digest of an audit row (#232): SHA-256 over a canonical encoding of the entry's
//! content, stored in `request_digest` when the row is inserted.
//!
//! A create whose idempotency key is already taken compares its own digest with the stored one:
//! equal is the same entry (a retry), different is a conflict. The digest covers every content
//! field (actor, action, target, details, request metadata) and never a time: a retry that
//! rebuilds the request later, with a fresh `created_at`, is the same entry and keeps the first
//! row's timestamp.
//!
//! The encoding is a persistent contract, since stored digests are compared with digests computed
//! by later builds: changing it needs a new version tag and a migration of the stored values. A
//! test pins it.

use sha2::{Digest, Sha256};

/// The digest length in bytes: the width of the `request_digest` column.
pub(crate) const REQUEST_DIGEST_BYTES: usize = 32;

/// Separates this encoding from any other SHA-256 input and names its version.
const TAG: &[u8] = b"com.astercosm.forge.audit/log-request/v1";

/// The content fields a digest covers, as the row stores them. No time field belongs here: when
/// the entry was recorded is not part of what makes two requests the same entry.
pub(crate) struct RequestFields<'a> {
    pub(crate) user_id: i64,
    pub(crate) action: &'a str,
    pub(crate) entity_type: &'a str,
    pub(crate) entity_id: Option<i64>,
    pub(crate) entity_name: Option<&'a str>,
    pub(crate) details: Option<&'a str>,
    pub(crate) ip_address: Option<&'a str>,
    pub(crate) user_agent: Option<&'a str>,
}

/// SHA-256 over the tag, then every field in declaration order: an integer as its 8 bytes
/// (big-endian two's complement), a string as its byte length (`u64`, big-endian) and its bytes,
/// and an optional value as a presence byte (`0` absent, `1` present) followed, when present, by
/// the value. Length prefixes and presence bytes make the encoding injective: no two different
/// contents share an input.
pub(crate) fn request_digest(fields: &RequestFields<'_>) -> [u8; REQUEST_DIGEST_BYTES] {
    let mut hasher = Sha256::new();
    hasher.update(TAG);
    hasher.update(fields.user_id.to_be_bytes());
    write_str(&mut hasher, fields.action);
    write_str(&mut hasher, fields.entity_type);
    match fields.entity_id {
        None => hasher.update([0]),
        Some(id) => {
            hasher.update([1]);
            hasher.update(id.to_be_bytes());
        }
    }
    for value in [
        fields.entity_name,
        fields.details,
        fields.ip_address,
        fields.user_agent,
    ] {
        match value {
            None => hasher.update([0]),
            Some(value) => {
                hasher.update([1]);
                write_str(&mut hasher, value);
            }
        }
    }
    hasher.finalize().into()
}

fn write_str(hasher: &mut Sha256, value: &str) {
    // A `usize` always fits a `u64` on the platforms Forge supports.
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests;
