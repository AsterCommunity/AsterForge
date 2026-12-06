//! How many rotated files a file output keeps: a positive count or `"all"`.

use std::fmt;
use std::num::NonZeroU32;

/// Rotated files a file output keeps. Configured as a positive integer or `"all"`; zero is
/// refused rather than read as "all".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Retention {
    /// Every rotated file is kept.
    All,
    /// The newest this many files are kept; older ones are deleted on rotation.
    Files(NonZeroU32),
}

impl serde::Serialize for Retention {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Files(files) => serializer.serialize_u32(files.get()),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Retention {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(RetentionVisitor)
    }
}

struct RetentionVisitor;

impl RetentionVisitor {
    fn files<E: serde::de::Error>(count: Option<u32>) -> Result<Retention, E> {
        count
            .and_then(NonZeroU32::new)
            .map(Retention::Files)
            .ok_or_else(|| E::custom(EXPECTED))
    }
}

const EXPECTED: &str = "retention is a positive number of files or \"all\"";

impl serde::de::Visitor<'_> for RetentionVisitor {
    type Value = Retention;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(EXPECTED)
    }

    fn visit_u64<E: serde::de::Error>(self, count: u64) -> Result<Retention, E> {
        Self::files(u32::try_from(count).ok())
    }

    fn visit_i64<E: serde::de::Error>(self, count: i64) -> Result<Retention, E> {
        Self::files(u32::try_from(count).ok())
    }

    fn visit_str<E: serde::de::Error>(self, keyword: &str) -> Result<Retention, E> {
        if keyword == "all" {
            Ok(Retention::All)
        } else {
            Err(E::custom(EXPECTED))
        }
    }
}
