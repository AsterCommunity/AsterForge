//! The request digest of an outbox row (#232): SHA-256 over a canonical encoding of what the
//! create asked for, stored in `request_digest` when the row is inserted.
//!
//! A create whose idempotency key is already taken compares its own digest with the stored one:
//! equal is the same request (a retry), different is a conflict. The digest is fixed at insert, so
//! the comparison holds whatever happened to the row since: a claim, a retry that moved
//! `next_attempt_at`, a terminal state that cleared the payload.
//!
//! The encoding is a persistent contract, since stored digests are compared with digests computed
//! by later builds: changing it needs a new version tag and a migration of the stored values. A
//! test pins it.

use chrono::{DateTime, SubsecRound, Utc};
use sha2::{Digest, Sha256};

/// The digest length in bytes: the width of the `request_digest` column.
pub(crate) const REQUEST_DIGEST_BYTES: usize = 32;

/// Separates this encoding from any other SHA-256 input and names its version.
const TAG: &[u8] = b"com.astercosm.forge.mail/outbox-request/v1";

/// The request fields a digest covers, as the row stores them.
pub(crate) struct RequestFields<'a> {
    pub(crate) template_code: &'a str,
    pub(crate) to_address: &'a str,
    pub(crate) to_name: Option<&'a str>,
    pub(crate) payload_json: &'a str,
    /// Truncated to microseconds by [`request_digest`], the precision every backend stores.
    pub(crate) next_attempt_at: DateTime<Utc>,
}

/// SHA-256 over the tag, then every field: a string as its byte length (`u64`, big-endian) and
/// its bytes, the optional name as a presence byte (`0` absent, `1` present) before it, and
/// `next_attempt_at` as microseconds since the Unix epoch (`i64`, big-endian). Length prefixes make
/// the encoding injective: no two different requests share an input.
pub(crate) fn request_digest(fields: &RequestFields<'_>) -> [u8; REQUEST_DIGEST_BYTES] {
    let mut hasher = Sha256::new();
    hasher.update(TAG);
    write_str(&mut hasher, fields.template_code);
    write_str(&mut hasher, fields.to_address);
    match fields.to_name {
        None => hasher.update([0]),
        Some(name) => {
            hasher.update([1]);
            write_str(&mut hasher, name);
        }
    }
    write_str(&mut hasher, fields.payload_json);
    hasher.update(
        fields
            .next_attempt_at
            .trunc_subsecs(super::MAIL_OUTBOX_TIMESTAMP_SUBSEC_DIGITS)
            .timestamp_micros()
            .to_be_bytes(),
    );
    hasher.finalize().into()
}

fn write_str(hasher: &mut Sha256, value: &str) {
    // A `usize` always fits a `u64` on the platforms Forge supports.
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests;
