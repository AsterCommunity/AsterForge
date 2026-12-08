//! Fitting free text into its columns (#457). Clients choose these values, so refusing one would
//! let a client keep its action out of the audit log, or fail the product's operation.

use serde::{Deserialize, Serialize};

use super::{
    AUDIT_LOG_DETAILS_MAX_BYTES, AUDIT_LOG_ENTITY_NAME_MAX_CHARACTERS,
    AUDIT_LOG_IP_ADDRESS_MAX_CHARACTERS, AUDIT_LOG_USER_AGENT_MAX_CHARACTERS, AuditLogCreate,
};

/// The free-text fields a row does not hold as they were requested, each with the size it had:
/// characters, or bytes for `details`. Empty for an entry stored as requested.
///
/// A text too long for its column is cut at a character boundary, and `details` over 65,535 bytes
/// become `{"truncated":true,"original_bytes":<size>}`. A NUL, which `PostgreSQL` cannot store,
/// becomes U+FFFD.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuditLogTruncation {
    /// The entity name, in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_name: Option<u64>,
    /// The details, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<u64>,
    /// The client IP, in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<u64>,
    /// The user agent, in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<u64>,
}

impl AuditLogTruncation {
    /// Whether the entry is stored as requested.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// A JSON object of the changed fields: what the column stores. `None` for no change.
    pub(crate) fn to_json(self) -> Option<String> {
        // Four optional integers always serialize.
        (!self.is_empty())
            .then(|| serde_json::to_string(&self).ok())
            .flatten()
    }

    /// Fits `request`'s free text into its columns and returns what that changed. Fitting the
    /// result again changes nothing.
    pub(super) fn fit(request: &mut AuditLogCreate) -> Self {
        Self {
            entity_name: fit_text(
                &mut request.entity_name,
                AUDIT_LOG_ENTITY_NAME_MAX_CHARACTERS,
            ),
            details: fit_details(&mut request.details),
            ip_address: fit_text(&mut request.ip_address, AUDIT_LOG_IP_ADDRESS_MAX_CHARACTERS),
            user_agent: fit_text(&mut request.user_agent, AUDIT_LOG_USER_AGENT_MAX_CHARACTERS),
        }
    }

    /// These changes, and `later` ones of fields this left alone.
    pub(super) fn and(self, later: Self) -> Self {
        Self {
            entity_name: self.entity_name.or(later.entity_name),
            details: self.details.or(later.details),
            ip_address: self.ip_address.or(later.ip_address),
            user_agent: self.user_agent.or(later.user_agent),
        }
    }
}

/// Replaces every NUL of `text`; whether there was one.
fn replace_nul(text: &mut String) -> bool {
    let found = text.contains('\0');
    if found {
        *text = text.replace('\0', "\u{FFFD}");
    }
    found
}

/// The characters `value` had, if it had to change.
fn fit_text(value: &mut Option<String>, max_characters: usize) -> Option<u64> {
    let text = value.as_mut()?;
    let replaced = replace_nul(text);
    let cut = text.char_indices().nth(max_characters).map(|(at, _)| at);
    if !replaced && cut.is_none() {
        return None;
    }
    let characters = text.chars().count();
    if let Some(at) = cut {
        text.truncate(at);
        // The record waits in memory; a client chose how much was cut.
        text.shrink_to_fit();
    }
    Some(characters as u64)
}

/// The bytes `details` had, if they had to change.
fn fit_details(details: &mut Option<String>) -> Option<u64> {
    let text = details.as_mut()?;
    let bytes = text.len();
    let replaced = replace_nul(text);
    if text.len() > AUDIT_LOG_DETAILS_MAX_BYTES {
        *text = format!(r#"{{"truncated":true,"original_bytes":{bytes}}}"#);
    } else if !replaced {
        return None;
    }
    Some(bytes as u64)
}
