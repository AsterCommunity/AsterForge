//! Supersede keys for delayed outbox sends.
//!
//! A product enqueues account mail (password reset, verification, email codes) with a send delay.
//! While a row is still waiting, a newer mail of the same purpose to the same recipient replaces
//! it, so repeated requests inside the delay produce one message. Rows are matched by a
//! [`MailSupersedeKey`]: a SHA-256 digest of the purpose and the normalized recipient address.
//!
//! The digest keeps the indexed column fixed-width and avoids storing a second copy of the
//! address. Recipient normalization is [`aster_forge_validation::email::normalize_email`] (trim, ASCII
//! lowercase, Aster's lightweight email rules), the same function products and the verification
//! cooldown use, so every path agrees on which addresses are "the same recipient".

use std::fmt;

/// Length of a supersede key: 64 lowercase hex characters (also the database column width).
pub const MAIL_SUPERSEDE_KEY_LEN: usize = 64;
/// Maximum purpose length in bytes.
pub const MAIL_SUPERSEDE_PURPOSE_MAX_LEN: usize = 64;

/// Reason a supersede key could not be derived.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailSupersedeKeyError {
    /// The purpose is empty or longer than [`MAIL_SUPERSEDE_PURPOSE_MAX_LEN`] bytes.
    #[error("mail supersede purpose must be 1 to {MAIL_SUPERSEDE_PURPOSE_MAX_LEN} bytes")]
    InvalidPurpose,
    /// The recipient is not a valid email address after normalization.
    #[error("mail supersede recipient is not a valid email address")]
    InvalidRecipient(#[source] aster_forge_validation::ValidationError),
}

/// Fixed-width key matching outbox rows of one purpose for one recipient.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct MailSupersedeKey(String);

impl MailSupersedeKey {
    /// Derives the key for `purpose` (typically the template code) and `recipient`.
    ///
    /// Recipients that normalize to the same address (case, surrounding whitespace) share a key.
    /// Different purposes never share a key, and the purpose is length-prefixed so no
    /// `(purpose, recipient)` pair can collide with another by moving bytes across the boundary.
    ///
    /// # Errors
    ///
    /// Returns [`MailSupersedeKeyError`] for an empty or oversized purpose or an invalid
    /// recipient address.
    pub fn new(purpose: &str, recipient: &str) -> Result<Self, MailSupersedeKeyError> {
        if purpose.is_empty() || purpose.len() > MAIL_SUPERSEDE_PURPOSE_MAX_LEN {
            return Err(MailSupersedeKeyError::InvalidPurpose);
        }
        let recipient = aster_forge_validation::email::normalize_email(recipient)
            .map_err(MailSupersedeKeyError::InvalidRecipient)?;
        let purpose_len =
            u8::try_from(purpose.len()).map_err(|_| MailSupersedeKeyError::InvalidPurpose)?;
        let mut material = Vec::with_capacity(1 + purpose.len() + recipient.len());
        material.push(purpose_len);
        material.extend_from_slice(purpose.as_bytes());
        material.extend_from_slice(recipient.as_bytes());
        Ok(Self(aster_forge_crypto::sha256_hex(&material)))
    }

    /// Returns the 64-character lowercase hex key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the key and returns the owned string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

/// The key is a digest of a recipient address. Anyone who knows the purpose can hash candidate
/// addresses and compare, so `Debug` prints no part of it.
impl fmt::Debug for MailSupersedeKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MailSupersedeKey(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAIL_SUPERSEDE_KEY_LEN, MAIL_SUPERSEDE_PURPOSE_MAX_LEN, MailSupersedeKey,
        MailSupersedeKeyError,
    };

    fn key(purpose: &str, recipient: &str) -> MailSupersedeKey {
        MailSupersedeKey::new(purpose, recipient).expect("valid key input")
    }

    #[test]
    fn normalization_variants_share_a_key() {
        let base = key("password_reset", "alice@example.com");
        for variant in [
            "Alice@Example.COM",
            "  alice@example.com",
            "alice@example.com   ",
            " ALICE@EXAMPLE.COM ",
        ] {
            assert_eq!(key("password_reset", variant), base, "{variant:?}");
        }
        assert_eq!(base.as_str().len(), MAIL_SUPERSEDE_KEY_LEN);
        assert!(
            base.as_str()
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
    }

    #[test]
    fn purposes_and_recipients_are_isolated() {
        let reset = key("password_reset", "alice@example.com");
        assert_ne!(reset, key("login_email_code", "alice@example.com"));
        assert_ne!(reset, key("password_reset", "bob@example.com"));
        // Plus-addressing and dots are distinct mailboxes to Aster's normalization.
        assert_ne!(reset, key("password_reset", "alice+x@example.com"));
    }

    #[test]
    fn purpose_boundary_cannot_be_shifted() {
        // Without the length prefix both would hash "ab" + "c@example.com".
        assert_ne!(key("ab", "c@example.com"), key("a", "bc@example.com"));
    }

    #[test]
    fn purpose_length_boundaries() {
        assert_eq!(
            MailSupersedeKey::new("", "alice@example.com"),
            Err(MailSupersedeKeyError::InvalidPurpose)
        );
        assert!(MailSupersedeKey::new("p", "alice@example.com").is_ok());
        let max = "p".repeat(MAIL_SUPERSEDE_PURPOSE_MAX_LEN);
        assert!(MailSupersedeKey::new(&max, "alice@example.com").is_ok());
        assert_eq!(
            MailSupersedeKey::new(
                &"p".repeat(MAIL_SUPERSEDE_PURPOSE_MAX_LEN + 1),
                "alice@example.com"
            ),
            Err(MailSupersedeKeyError::InvalidPurpose)
        );
    }

    #[test]
    fn invalid_recipients_are_rejected() {
        // Control characters (tab included) are rejected, not trimmed.
        for recipient in [
            "",
            "   ",
            "no-at-sign",
            "a@b",
            "a@@example.com",
            "a\n@example.com",
            "alice@example.com\t",
        ] {
            assert!(
                matches!(
                    MailSupersedeKey::new("password_reset", recipient),
                    Err(MailSupersedeKeyError::InvalidRecipient(_))
                ),
                "{recipient:?}"
            );
        }
    }

    #[test]
    fn debug_output_does_not_print_the_full_key() {
        let key = key("password_reset", "alice@example.com");
        let debug = format!("{key:?}");
        assert_eq!(debug, "MailSupersedeKey(<redacted>)");
        assert!(!debug.contains(&key.as_str()[..8]));
    }
}
