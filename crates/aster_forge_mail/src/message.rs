//! Product-neutral mail message models.
//!
//! These types describe the message envelope and rendered body passed between product mail
//! services, outbox workers, and test senders. They intentionally do not include product error
//! types, audit context, persistence metadata, or delivery state.

use std::fmt;

use aster_forge_utils::idempotency_key::IdempotencyKey;
use sha2::{Digest, Sha256};

use crate::redacted::Redacted;

/// Address and optional display name for a mail sender or recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailRecipient {
    /// Email address used by the transport layer.
    pub address: String,
    /// Optional display name shown by mail clients.
    pub display_name: Option<String>,
}

/// Fully rendered mail message ready for a product-owned sender.
///
/// `Debug` shows the envelope and the idempotency key but never the subject or the bodies, which
/// can carry one-time codes and links.
#[derive(Clone, PartialEq, Eq)]
pub struct MailMessage {
    /// Sender mailbox.
    pub from: MailRecipient,
    /// Recipient mailbox.
    pub to: MailRecipient,
    /// Rendered subject line.
    pub subject: String,
    /// Plain-text message body.
    pub text_body: String,
    /// HTML message body.
    pub html_body: String,
    /// The idempotency key of the outbox row this message delivers (`MailOutboxEntry`'s), or
    /// `None` for a message sent directly. With a key the message carries a stable `Message-ID`
    /// ([`Self::message_id`]), the same on every redelivery of the row while the sender address
    /// stays the same.
    pub idempotency_key: Option<IdempotencyKey>,
}

/// Separates the `Message-ID` hash from any other SHA-256 input and names its version.
const MESSAGE_ID_TAG: &[u8] = b"com.astercosm.forge.mail/message-id/v1";

impl MailMessage {
    /// The `Message-ID` of an outbox message: `<h@domain>`, where `domain` is the domain of the
    /// sender address and `h` the lowercase hex SHA-256 of a tag, the sender address and the
    /// idempotency key (each length-prefixed). Every redelivery of one outbox row therefore
    /// carries the same id **as long as the sender address is unchanged**: the runtime settings
    /// are read for every send, so a redelivery after the from address changed carries a
    /// different id. Mail clients and servers that collapse duplicates by `Message-ID` may show
    /// the copies as one message; that is not a guarantee that a duplicate is harmless (other
    /// clients show both). The sender address is part of the hash, so senders with different
    /// full from addresses get distinct ids even on a shared domain. Senders that share one full
    /// from address (two products sending as the same mailbox) get the same id for the same key:
    /// give each a distinct from address, or keys that can never coincide (a per-product key
    /// prefix).
    ///
    /// `None` without an idempotency key, or when the sender address has no `@`.
    #[must_use]
    pub fn message_id(&self) -> Option<String> {
        let key = self.idempotency_key.as_ref()?;
        let (_, domain) = self.from.address.rsplit_once('@')?;
        let mut hasher = Sha256::new();
        hasher.update(MESSAGE_ID_TAG);
        for part in [self.from.address.as_str(), key.as_str()] {
            // A `usize` always fits a `u64` on the platforms Forge supports.
            hasher.update((part.len() as u64).to_be_bytes());
            hasher.update(part.as_bytes());
        }
        let hash = hasher.finalize();
        let mut id = String::with_capacity(2 + hash.len() * 2 + 1 + domain.len());
        id.push('<');
        for byte in hash {
            id.push(char::from(HEX[usize::from(byte >> 4)]));
            id.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        id.push('@');
        id.push_str(domain);
        id.push('>');
        Some(id)
    }
}

impl fmt::Debug for MailMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructured so a new field cannot be left out (or printed) by accident.
        let Self {
            from,
            to,
            subject: _,
            text_body: _,
            html_body: _,
            idempotency_key,
        } = self;
        formatter
            .debug_struct("MailMessage")
            .field("from", from)
            .field("to", to)
            .field("subject", &Redacted)
            .field("text_body", &Redacted)
            .field("html_body", &Redacted)
            .field("idempotency_key", idempotency_key)
            .finish()
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

#[cfg(test)]
mod tests;
