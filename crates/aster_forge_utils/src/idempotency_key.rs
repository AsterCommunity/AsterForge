//! Idempotency keys: the caller-supplied identity of one logical create (#232).
//!
//! A store that creates rows idempotently keeps the key in a unique column and turns a repeated
//! create with the same key into the existing row instead of a second one: the mail outbox, task
//! enqueueing, audit entries. The format and its limits live here once, so every table holds the
//! same keys.
//!
//! [`IdempotencyKey`] is constructed only by validation ([`IdempotencyKey::parse`]). Errors name
//! the rule that failed and never repeat the input.

use std::fmt;

/// A validated idempotency key.
///
/// - 1 to [`Self::MAX_BYTES`] (191) bytes: the longest `utf8mb4` value a `MySQL` unique index
///   covers, so every backend can index the whole key.
/// - Printable ASCII without space (`!` to `~`).
///
/// ASCII keeps the byte limit equal to the character limit that `varchar` columns count in.
/// No whitespace or control characters, so no NUL (which `PostgreSQL` text cannot store) and no
/// trailing space a padding collation would ignore. Keys are compared byte for byte: a table
/// stores them in a binary column (`aster_forge_db_migration::ddl::binary_key`), never under a
/// case- or accent-insensitive collation where two distinct keys could match.
///
/// Request ids, UUIDs and composed keys such as `schedule:<namespace>:<task>:<time>` fit.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// The longest key in bytes.
    pub const MAX_BYTES: usize = 191;

    /// Validates a key.
    ///
    /// # Errors
    ///
    /// [`IdempotencyKeyError`] naming the first rule `value` breaks: `Empty`, `TooLong` (checked
    /// before the characters, so no work depends on an unbounded input) or `InvalidCharacter`. It
    /// never contains `value`. The input is borrowed and copied only once it is valid, so a
    /// refused value costs no allocation.
    pub fn parse(value: &str) -> Result<Self, IdempotencyKeyError> {
        validate(value.as_bytes())?;
        Ok(Self(value.to_owned()))
    }

    /// A fresh key from a random UUID v4: for one event that has no stable product identifier
    /// of its own, such as a best-effort audit record. Call it once per event, never per retry:
    /// reuse the same key for every retry of the event (and keep it with the event if a retry
    /// crosses a process boundary). A key called per attempt is a new event each time.
    #[must_use]
    pub fn mint() -> Self {
        Self(crate::id::new_uuid())
    }

    /// The key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The key as an owned string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The rule a key broke; the input itself is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum IdempotencyKeyError {
    /// The key is empty.
    #[error("an idempotency key must not be empty")]
    Empty,
    /// The key is longer than [`IdempotencyKey::MAX_BYTES`].
    #[error("an idempotency key must be at most {max_bytes} bytes")]
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The key contains a byte outside printable ASCII without space (`!` to `~`).
    #[error("an idempotency key may contain only printable ASCII characters other than space")]
    InvalidCharacter,
}

#[cfg(feature = "serde")]
impl serde::Serialize for IdempotencyKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Deserialization validates like [`IdempotencyKey::parse`], on the borrowed string: the length
/// is checked before this type copies anything.
#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for IdempotencyKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(IdempotencyKeyVisitor)
    }
}

#[cfg(feature = "serde")]
struct IdempotencyKeyVisitor;

#[cfg(feature = "serde")]
impl serde::de::Visitor<'_> for IdempotencyKeyVisitor {
    type Value = IdempotencyKey;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an idempotency key")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<IdempotencyKey, E> {
        validate(value.as_bytes()).map_err(E::custom)?;
        Ok(IdempotencyKey(value.to_owned()))
    }
}

/// Checks every rule, the length first so no work depends on an unbounded input.
fn validate(bytes: &[u8]) -> Result<(), IdempotencyKeyError> {
    if bytes.is_empty() {
        return Err(IdempotencyKeyError::Empty);
    }
    if bytes.len() > IdempotencyKey::MAX_BYTES {
        return Err(IdempotencyKeyError::TooLong {
            max_bytes: IdempotencyKey::MAX_BYTES,
        });
    }
    if !bytes.iter().all(u8::is_ascii_graphic) {
        return Err(IdempotencyKeyError::InvalidCharacter);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{IdempotencyKey, IdempotencyKeyError};

    #[test]
    fn keys_read_back_exactly() {
        for key in [
            "a",
            "~",
            "schedule:com.astercosm.drive:cleanup:2026-06-26T01:02:03Z",
            "0b6f2c1e-6c1b-4f53-9a51-2a5c1f0d9e77",
            "Request-ID_42/retry=1",
            "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~",
        ] {
            let parsed = IdempotencyKey::parse(key).expect("a valid key");
            assert_eq!(parsed.as_str(), key);
            assert_eq!(parsed.to_string(), key);
            assert_eq!(parsed.into_string(), key);
        }
    }

    #[test]
    fn length_boundaries() {
        let at_limit = "k".repeat(IdempotencyKey::MAX_BYTES);
        assert_eq!(at_limit.len(), 191);
        assert_eq!(
            IdempotencyKey::parse(&at_limit)
                .expect("191 bytes")
                .as_str(),
            at_limit
        );
        assert_eq!(
            IdempotencyKey::parse(&format!("{at_limit}k")),
            Err(IdempotencyKeyError::TooLong { max_bytes: 191 })
        );
        assert_eq!(IdempotencyKey::parse(""), Err(IdempotencyKeyError::Empty));
        // The length is checked before the characters.
        assert_eq!(
            IdempotencyKey::parse(&" ".repeat(192)),
            Err(IdempotencyKeyError::TooLong { max_bytes: 191 })
        );
    }

    #[test]
    fn only_printable_ascii_without_space() {
        for invalid in [
            " ",
            "key ",
            " key",
            "a key",
            "key\t",
            "key\n",
            "key\0",
            "key\u{7f}",
            "clé",
            "键",
        ] {
            assert_eq!(
                IdempotencyKey::parse(invalid),
                Err(IdempotencyKeyError::InvalidCharacter),
                "{invalid:?}"
            );
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_round_trips_and_validates() {
        let key = IdempotencyKey::parse("req-42").expect("key");
        assert_eq!(
            serde_json::to_string(&key).expect("serialize"),
            r#""req-42""#
        );
        assert_eq!(
            serde_json::from_str::<IdempotencyKey>(r#""req-42""#).expect("deserialize"),
            key
        );
        let error = serde_json::from_str::<IdempotencyKey>(r#""req 42""#).expect_err("a space");
        assert!(
            error
                .to_string()
                .starts_with("an idempotency key may contain only printable ASCII"),
            "{error}"
        );
        let too_long = format!("\"{}\"", "k".repeat(192));
        assert!(serde_json::from_str::<IdempotencyKey>(&too_long).is_err());
    }

    #[test]
    fn mint_produces_a_fresh_valid_uuid_key() {
        let first = IdempotencyKey::mint();
        let second = IdempotencyKey::mint();
        assert_ne!(first, second, "each event gets its own key");
        for key in [&first, &second] {
            assert_eq!(
                IdempotencyKey::parse(key.as_str()).expect("mint is valid"),
                *key
            );
            let uuid = uuid::Uuid::parse_str(key.as_str()).expect("a UUID");
            assert_eq!(uuid.get_version_num(), 4);
            assert_eq!(key.as_str(), uuid.to_string());
        }
    }

    #[test]
    fn errors_name_the_rule_without_the_input() {
        assert_eq!(
            IdempotencyKeyError::Empty.to_string(),
            "an idempotency key must not be empty"
        );
        assert_eq!(
            IdempotencyKeyError::TooLong { max_bytes: 191 }.to_string(),
            "an idempotency key must be at most 191 bytes"
        );
        assert_eq!(
            IdempotencyKeyError::InvalidCharacter.to_string(),
            "an idempotency key may contain only printable ASCII characters other than space"
        );
        let error = IdempotencyKey::parse("secret value").expect_err("a space");
        assert!(!error.to_string().contains("secret"));
    }
}
