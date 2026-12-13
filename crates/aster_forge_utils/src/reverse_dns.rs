//! Reverse-DNS identifiers (`com.astercosm.forge.audit`) for namespaces, domain names and plugin
//! ids.
//!
//! Metrics profile namespaces, Forge domain names and product plugin ids all name things by
//! reverse DNS. No single domain crate owns that format, so the one parser and rule set live here
//! instead of a hand-written check per caller.
//!
//! [`ReverseDns`] is constructed only by validation: [`ReverseDns::new`] for literals (an invalid
//! `const` fails to compile) and [`ReverseDns::parse`] for runtime values. Errors name the rule
//! that failed and never repeat the input.

use std::borrow::Cow;
use std::fmt;

/// Maximum length of a reverse-DNS identifier in bytes.
pub const REVERSE_DNS_MAX_LEN: usize = 128;
/// Maximum length of one segment in bytes (the DNS label limit).
pub const REVERSE_DNS_MAX_SEGMENT_LEN: usize = 63;

/// A validated reverse-DNS identifier.
///
/// - At least 2 segments separated by `.`; no empty segment, so no leading, trailing or doubled
///   `.`.
/// - Each segment starts with a lowercase ASCII letter, contains only `[a-z0-9_-]`, does not end
///   with `-`, and is at most [`REVERSE_DNS_MAX_SEGMENT_LEN`] bytes.
/// - At most [`REVERSE_DNS_MAX_LEN`] bytes in total.
///
/// An invalid literal in a `const` item does not compile:
///
/// ```compile_fail,E0080
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// const BAD: ReverseDns = ReverseDns::new("Com.example");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReverseDns(Cow<'static, str>);

impl ReverseDns {
    /// Validates a literal. Meant for `const` items, where an invalid value fails compilation:
    ///
    /// ```
    /// use aster_forge_utils::reverse_dns::ReverseDns;
    ///
    /// const AUDIT: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");
    /// assert_eq!(AUDIT.as_str(), "com.astercosm.forge.audit");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `value` breaks a rule; in a `const` item that is a compile error. Use
    /// [`Self::parse`] for values that are not literals.
    #[must_use]
    #[expect(
        clippy::panic,
        reason = "an invalid literal must fail const evaluation; runtime values use `parse`"
    )]
    pub const fn new(value: &'static str) -> Self {
        match validate(value.as_bytes()) {
            Ok(()) => Self(Cow::Borrowed(value)),
            Err(error) => panic!("{}", error.rule()),
        }
    }

    /// Validates a runtime value (configuration, database rows, plugin manifests).
    ///
    /// # Errors
    ///
    /// [`ReverseDnsError`] naming the first rule `value` breaks; it never contains `value`.
    pub fn parse(value: &str) -> Result<Self, ReverseDnsError> {
        validate(value.as_bytes())?;
        Ok(Self(Cow::Owned(value.to_owned())))
    }

    /// The identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `self` followed by `suffix`, one or more segments (`com.astercosm.drive` joined with
    /// `config_reload` is `com.astercosm.drive.config_reload`): the one way to name something under
    /// a namespace. The result is validated as a whole.
    ///
    /// # Errors
    ///
    /// [`ReverseDnsError`] when `suffix` breaks a segment rule or the result is longer than
    /// [`REVERSE_DNS_MAX_LEN`] bytes; it never contains `suffix`.
    pub fn join(&self, suffix: &str) -> Result<Self, ReverseDnsError> {
        Self::parse(&format!("{}.{suffix}", self.as_str()))
    }

    /// The segments, from the most general (`com`) to the most specific.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('.')
    }

    /// Whether `self` is `namespace` or lies under it, compared on whole segments:
    /// `com.astercosm.forge.audit` is within `com.astercosm.forge`, but `com.astercosm.forgery`
    /// is not.
    #[must_use]
    pub fn is_within(&self, namespace: &Self) -> bool {
        let namespace = namespace.as_str();
        self.as_str()
            .strip_prefix(namespace)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }
}

impl fmt::Display for ReverseDns {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The rule a value broke. Segment positions count from 1; the input itself is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReverseDnsError {
    /// Longer than [`REVERSE_DNS_MAX_LEN`] bytes.
    #[error("a reverse-DNS identifier must be at most 128 bytes")]
    TooLong,
    /// Fewer than 2 segments.
    #[error("a reverse-DNS identifier must have at least 2 segments separated by '.'")]
    TooFewSegments,
    /// A segment is empty (a leading, trailing or doubled `.`, or an empty value).
    #[error("segment {segment} of a reverse-DNS identifier is empty")]
    EmptySegment {
        /// The segment's position, from 1.
        segment: usize,
    },
    /// A segment is longer than [`REVERSE_DNS_MAX_SEGMENT_LEN`] bytes.
    #[error("segment {segment} of a reverse-DNS identifier is longer than 63 bytes")]
    SegmentTooLong {
        /// The segment's position, from 1.
        segment: usize,
    },
    /// A segment does not start with a lowercase ASCII letter.
    #[error(
        "segment {segment} of a reverse-DNS identifier must start with a lowercase ASCII letter"
    )]
    InvalidSegmentStart {
        /// The segment's position, from 1.
        segment: usize,
    },
    /// A segment contains a byte outside `[a-z0-9_-]`.
    #[error("segment {segment} of a reverse-DNS identifier may contain only a-z, 0-9, '_' and '-'")]
    InvalidCharacter {
        /// The segment's position, from 1.
        segment: usize,
    },
    /// A segment ends with `-`.
    #[error("segment {segment} of a reverse-DNS identifier must not end with '-'")]
    TrailingHyphen {
        /// The segment's position, from 1.
        segment: usize,
    },
}

impl ReverseDnsError {
    /// The rule without the segment position, for const evaluation.
    const fn rule(self) -> &'static str {
        match self {
            Self::TooLong => "a reverse-DNS identifier must be at most 128 bytes",
            Self::TooFewSegments => {
                "a reverse-DNS identifier must have at least 2 segments separated by '.'"
            }
            Self::EmptySegment { .. } => "a reverse-DNS identifier segment is empty",
            Self::SegmentTooLong { .. } => {
                "a reverse-DNS identifier segment is longer than 63 bytes"
            }
            Self::InvalidSegmentStart { .. } => {
                "a reverse-DNS identifier segment must start with a lowercase ASCII letter"
            }
            Self::InvalidCharacter { .. } => {
                "a reverse-DNS identifier segment may contain only a-z, 0-9, '_' and '-'"
            }
            Self::TrailingHyphen { .. } => "a reverse-DNS identifier segment must not end with '-'",
        }
    }
}

/// Whether `value` is a valid reverse-DNS identifier (the rules of [`ReverseDns`]), for `const`
/// checks of names built on it.
#[must_use]
pub const fn is_reverse_dns(value: &str) -> bool {
    validate(value.as_bytes()).is_ok()
}

/// Checks every rule, the total length first so no work depends on an unbounded input.
const fn validate(bytes: &[u8]) -> Result<(), ReverseDnsError> {
    if bytes.len() > REVERSE_DNS_MAX_LEN {
        return Err(ReverseDnsError::TooLong);
    }
    // Both counters are bounded by `REVERSE_DNS_MAX_LEN`, so neither ever saturates.
    let mut segment: usize = 1;
    let mut rest = bytes;
    loop {
        // One segment: up to the next `.` or the end.
        let mut len: usize = 0;
        let mut last = 0;
        while let [byte, tail @ ..] = rest {
            if *byte == b'.' {
                break;
            }
            if len == 0 && !byte.is_ascii_lowercase() {
                return Err(ReverseDnsError::InvalidSegmentStart { segment });
            }
            if !matches!(*byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-') {
                return Err(ReverseDnsError::InvalidCharacter { segment });
            }
            len = len.saturating_add(1);
            last = *byte;
            rest = tail;
        }
        if len == 0 {
            return Err(ReverseDnsError::EmptySegment { segment });
        }
        if len > REVERSE_DNS_MAX_SEGMENT_LEN {
            return Err(ReverseDnsError::SegmentTooLong { segment });
        }
        if last == b'-' {
            return Err(ReverseDnsError::TrailingHyphen { segment });
        }
        // `rest` is empty or starts with the `.` that ended the segment.
        let [_, tail @ ..] = rest else {
            break;
        };
        rest = tail;
        segment = segment.saturating_add(1);
    }
    // `segment` is now the number of segments.
    if segment < 2 {
        return Err(ReverseDnsError::TooFewSegments);
    }
    Ok(())
}

#[cfg(feature = "serde")]
impl serde::Serialize for ReverseDns {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Deserialization validates like [`ReverseDns::parse`], on the borrowed string: the length is
/// checked before this type copies anything.
#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ReverseDns {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(ReverseDnsVisitor)
    }
}

#[cfg(feature = "serde")]
struct ReverseDnsVisitor;

#[cfg(feature = "serde")]
impl serde::de::Visitor<'_> for ReverseDnsVisitor {
    type Value = ReverseDns;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a reverse-DNS identifier")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<ReverseDns, E> {
        ReverseDns::parse(value).map_err(E::custom)
    }
}

#[cfg(test)]
mod tests;
