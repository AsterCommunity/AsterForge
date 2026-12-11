//! The supersede key of an outbox row (#149): SHA-256 over a canonical encoding of the mail's
//! purpose (its template code) and its recipient's normalized address.
//!
//! A mail enqueued with [`MailSupersede::Unsent`](super::MailSupersede::Unsent) supersedes the
//! unsent rows with the same key. The recipient is normalized
//! (`aster_forge_validation::NormalizedEmail`), so case and Unicode spellings of one address share
//! a key, and the key is a digest, so the column has one width and compares bytes exactly on
//! every backend.
//!
//! The encoding is a persistent contract, since stored keys are compared with keys computed by
//! later builds: changing it needs a new version tag and a migration of the stored values. A test
//! pins it.

use aster_forge_crypto::Sha256Hasher;
use aster_forge_validation::email::NormalizedEmail;

use crate::{MailOutboxFieldProblem, MailTemplateCode};

/// The key length in bytes: the width of the `supersede_key` column.
pub(crate) const SUPERSEDE_KEY_BYTES: usize = 32;

/// Separates this encoding from any other SHA-256 input and names its version.
const TAG: &[u8] = b"com.astercosm.forge.mail/outbox-supersede/v1";

/// The supersede key of a mail with `template_code` to `to_address`: the tag, then the template
/// code and the normalized address, each as its byte length (`u64`, big-endian) and its bytes.
///
/// # Errors
///
/// [`MailOutboxFieldProblem::NotAnEmailAddress`] when `to_address` does not normalize. The error
/// never carries the address.
#[expect(
    clippy::map_err_ignore,
    reason = "the parse error may describe the address, and the problem never carries it"
)]
pub(crate) fn supersede_key(
    template_code: &MailTemplateCode,
    to_address: &str,
) -> Result<[u8; SUPERSEDE_KEY_BYTES], MailOutboxFieldProblem> {
    let recipient = NormalizedEmail::parse(to_address)
        .map_err(|_| MailOutboxFieldProblem::NotAnEmailAddress)?;
    let mut hasher = Sha256Hasher::new();
    hasher
        .update(TAG)
        .update_framed(template_code.as_str().as_bytes())
        .update_framed(recipient.as_str().as_bytes());
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests;
