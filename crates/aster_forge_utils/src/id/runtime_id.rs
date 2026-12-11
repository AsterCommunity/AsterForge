//! [`RuntimeId`]: a runtime instance id, generated once per process or validated.

use std::fmt;

/// A runtime instance id: `runtime-` followed by 32 lowercase hex digits (40 bytes).
///
/// It identifies one running process, not a configured deployment node: a process generates it
/// once at startup ([`Self::generate`]) and hands the same value to everything that records which
/// instance did something: the runtime lease owner (`aster_forge_runtime::RuntimeLeaseConfig`),
/// the leased scheduled task runtime and the mail outbox's `claimed_by`. A fresh value on every
/// start keeps an old stuck process and its restarted successor apart. Constructed only by
/// [`Self::generate`] or by validation ([`Self::parse`]), so a stored id always has this shape and
/// fits a column of [`Self::BYTES`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RuntimeId(String);

/// The prefix of every runtime id.
const PREFIX: &str = "runtime-";

/// The hex digits after the prefix.
const HEX_DIGITS: usize = 32;

impl RuntimeId {
    /// The length of every runtime id in bytes.
    pub const BYTES: usize = PREFIX.len() + HEX_DIGITS;

    /// Generates a fresh runtime id from 128 random bits (a UUID v4).
    #[must_use]
    pub fn generate() -> Self {
        Self(format!("{PREFIX}{}", super::new_short_token()))
    }

    /// Validates a runtime id.
    ///
    /// # Errors
    ///
    /// [`RuntimeIdError`] when `value` is not `runtime-` followed by 32 lowercase hex digits. It
    /// never contains `value`.
    pub fn parse(value: &str) -> Result<Self, RuntimeIdError> {
        let valid = value.len() == Self::BYTES
            && value.strip_prefix(PREFIX).is_some_and(|digits| {
                digits
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            });
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err(RuntimeIdError)
        }
    }

    /// The id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RuntimeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A value that is not a runtime id; the value itself is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a runtime id must be `runtime-` followed by 32 lowercase hex digits")]
pub struct RuntimeIdError;

/// Serialized as the id string.
#[cfg(feature = "serde")]
impl serde::Serialize for RuntimeId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Deserialization validates like [`RuntimeId::parse`], on the borrowed string.
#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for RuntimeId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(RuntimeIdVisitor)
    }
}

#[cfg(feature = "serde")]
struct RuntimeIdVisitor;

#[cfg(feature = "serde")]
impl serde::de::Visitor<'_> for RuntimeIdVisitor {
    type Value = RuntimeId;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a runtime id")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<RuntimeId, E> {
        RuntimeId::parse(value).map_err(E::custom)
    }
}

#[cfg(test)]
mod tests;
