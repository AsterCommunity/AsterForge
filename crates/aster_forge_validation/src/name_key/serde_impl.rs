//! `serde` for [`NameKey`]: 32 lowercase hex characters, so an entity that derives `Serialize`
//! and `Deserialize` carries the field and reads back what it writes. Anything but exactly 32
//! hex characters is refused.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::NameKey;

impl Serialize for NameKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&aster_forge_crypto::bytes_to_hex(&self.0))
    }
}

impl<'de> Deserialize<'de> for NameKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(HexKey)
    }
}

/// Reads the 32 hex characters [`NameKey`]'s `Serialize` writes.
struct HexKey;

impl Visitor<'_> for HexKey {
    type Value = NameKey;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a name key: 32 lowercase hex characters")
    }

    fn visit_str<E: de::Error>(self, hex: &str) -> Result<NameKey, E> {
        parse_hex(hex).ok_or_else(|| E::invalid_value(de::Unexpected::Other("a string"), &self))
    }
}

/// The 16 bytes of exactly 32 lowercase hex characters, or `None`.
fn parse_hex(hex: &str) -> Option<NameKey> {
    let digits = hex.as_bytes();
    if digits.len() != 2 * NameKey::LEN {
        return None;
    }
    let mut key = [0; NameKey::LEN];
    for (byte, [high, low]) in key.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(NameKey(key))
}

/// The value of one lowercase hex digit.
const fn nibble(digit: u8) -> Option<u8> {
    match digit {
        // Each arm's range keeps its arithmetic exact, so nothing saturates.
        b'0'..=b'9' => Some(digit.saturating_sub(b'0')),
        b'a'..=b'f' => Some(digit.saturating_sub(b'a').saturating_add(10)),
        _ => None,
    }
}
