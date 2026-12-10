//! `Deserialize` for [`CredentialedUrl`]: a string or a credentials table, written by hand
//! because `#[serde(untagged)]` turns every mismatch into "data did not match any variant",
//! losing the unknown key's name, and cannot refuse unknown keys in a struct variant.

use std::fmt;

use serde::de::{self, MapAccess, Visitor};

use super::CredentialedUrl;

/// The keys of the credentials table.
const KEYS: &[&str] = &["base_url", "username", "password"];

impl<'de> serde::Deserialize<'de> for CredentialedUrl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(CredentialedUrlVisitor)
    }
}

struct CredentialedUrlVisitor;

impl<'de> Visitor<'de> for CredentialedUrlVisitor {
    type Value = CredentialedUrl;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a URL string, or a table with `base_url` and optionally `username` and `password`",
        )
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(CredentialedUrl::Url(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(CredentialedUrl::Url(value))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut base_url = None;
        let mut username = None;
        let mut password = None;
        while let Some(key) = map.next_key::<String>()? {
            let slot = match key.as_str() {
                "base_url" => &mut base_url,
                "username" => &mut username,
                "password" => &mut password,
                // The key is configuration text; the value is never read.
                _ => return Err(de::Error::unknown_field(&key, KEYS)),
            };
            if slot.is_some() {
                return Err(de::Error::custom(format_args!("duplicate field `{key}`")));
            }
            *slot = Some(map.next_value::<Option<String>>()?);
        }
        Ok(CredentialedUrl::Credentials {
            base_url: base_url
                .flatten()
                .ok_or_else(|| de::Error::missing_field("base_url"))?,
            username: username.flatten(),
            password: password.flatten(),
        })
    }
}
