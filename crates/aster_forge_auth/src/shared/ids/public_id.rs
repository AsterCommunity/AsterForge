//! [`AccountPublicId`], the account's public identity and the only JWT subject.

use std::fmt;
use std::str::FromStr;

use uuid::{Uuid, Variant, Version};

/// An account's public id: a random UUID v4, the only identity a client ever sees, and the only
/// JWT subject (`sub`).
///
/// It is not derived from the internal [`AccountId`](super::AccountId), and nothing converts
/// between the two: the product stores it in its own column (server-generated with
/// [`generate`](Self::generate), unique, never changed) and resolves it to its `AccountId`. It is
/// an identity, not a credential: knowing it grants nothing.
///
/// Its only text form is the canonical one, lowercase and hyphenated
/// (`dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741`). Parsing accepts nothing else, so a token whose `sub`
/// is an integer id, an uppercase or braced UUID, or a UUID of another version fails verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountPublicId(Uuid);

/// Why a value is not an [`AccountPublicId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AccountPublicIdError {
    /// The text is not a UUID in canonical form: lowercase, hyphenated, no braces or prefix.
    #[error("account public id is not a canonical lowercase hyphenated UUID")]
    NotCanonical,
    /// The UUID is not a version 4 (random) UUID of the RFC 9562 variant.
    #[error("account public id is not a version 4 UUID")]
    NotVersion4,
}

impl AccountPublicId {
    /// A new random public id, for a new account.
    #[must_use]
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    /// The UUID, for the product's column.
    #[must_use]
    pub const fn get(self) -> Uuid {
        self.0
    }
}

impl TryFrom<Uuid> for AccountPublicId {
    type Error = AccountPublicIdError;

    /// The public id a product read from its UUID column.
    ///
    /// # Errors
    ///
    /// [`AccountPublicIdError::NotVersion4`] for any UUID other than a version 4 one of the
    /// RFC 9562 variant.
    fn try_from(uuid: Uuid) -> Result<Self, Self::Error> {
        if uuid.get_version() == Some(Version::Random) && uuid.get_variant() == Variant::RFC4122 {
            Ok(Self(uuid))
        } else {
            Err(AccountPublicIdError::NotVersion4)
        }
    }
}

impl FromStr for AccountPublicId {
    type Err = AccountPublicIdError;

    /// Parses the canonical form only.
    ///
    /// # Errors
    ///
    /// [`AccountPublicIdError::NotCanonical`] unless the text is exactly the lowercase hyphenated
    /// form; [`AccountPublicIdError::NotVersion4`] for a UUID of another version.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        // `try_parse` also takes uppercase, simple, braced and URN forms; only the one form this
        // type prints is accepted, so every id has exactly one text form. Text that does not parse
        // at all is not that form either.
        let uuid = Uuid::try_parse(text)
            .ok()
            .filter(|uuid| uuid.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == text)
            .ok_or(AccountPublicIdError::NotCanonical)?;
        Self::try_from(uuid)
    }
}

impl fmt::Display for AccountPublicId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0.hyphenated(), formatter)
    }
}

#[cfg(feature = "accounts")]
impl serde::Serialize for AccountPublicId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(feature = "accounts")]
impl<'de> serde::Deserialize<'de> for AccountPublicId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}
