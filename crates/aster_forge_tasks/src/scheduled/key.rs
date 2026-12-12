//! The identity of a scheduled task: a product namespace and a task name.
//!
//! [`ScheduledTaskKey`] is built only from validated parts: the namespace is a
//! [`ReverseDns`] (`com.astercosm.drive`) and the name a [`ScheduledTaskName`]
//! (`trash-cleanup`, or `com.astercosm.forge.audit.upkeep` for a task a Forge domain builds).
//! Neither may contain `:`, so the persisted id `<namespace>:<name>` is
//! unambiguous by construction (`("a:b", "c")` and `("a", "b:c")` cannot both exist), and the
//! limits make every id fit the id column: [`REVERSE_DNS_MAX_LEN`] + 1 +
//! [`SCHEDULED_TASK_NAME_MAX_LEN`] = [`SCHEDULED_TASK_ID_MAX_LEN`]. Products declare their keys as
//! constants, so a malformed namespace or name fails to compile; a task kind's wire value is a
//! `ScheduledTaskName` built at compile time by [`crate::runtime_task_registry!`].

use std::borrow::Cow;
use std::fmt;

use aster_forge_utils::reverse_dns::{REVERSE_DNS_MAX_LEN, ReverseDns};

/// The longest persisted scheduled task id, `<namespace>:<name>`, in bytes: the width of the id
/// column.
pub const SCHEDULED_TASK_ID_MAX_LEN: usize = 191;

/// The longest scheduled task name in bytes: what the id leaves after the longest namespace
/// ([`REVERSE_DNS_MAX_LEN`]) and the `:` separator.
pub const SCHEDULED_TASK_NAME_MAX_LEN: usize = SCHEDULED_TASK_ID_MAX_LEN - REVERSE_DNS_MAX_LEN - 1;

/// The separator between namespace and name in the persisted id. Neither part can contain it.
const ID_SEPARATOR: char = ':';

/// A validated scheduled task name: one or more reverse-DNS segments joined by `.`.
///
/// - Each segment starts with a lowercase ASCII letter, contains only `[a-z0-9_-]`, and does not
///   end with `-` (the rules of a [`ReverseDns`] segment), so a name never contains `:`.
/// - At most [`SCHEDULED_TASK_NAME_MAX_LEN`] bytes.
///
/// A product names its own tasks with one segment (`trash-cleanup`); a task a Forge domain builds
/// carries a reverse-DNS name of its own (`com.astercosm.forge.audit.upkeep`), so it never
/// collides with a product's task in the product's namespace.
///
/// An invalid literal in a `const` item does not compile:
///
/// ```compile_fail,E0080
/// use aster_forge_tasks::ScheduledTaskName;
///
/// const BAD: ScheduledTaskName = ScheduledTaskName::new("trash:cleanup");
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_tasks::ScheduledTaskName;
///
/// const BAD: ScheduledTaskName = ScheduledTaskName::new("Trash-cleanup");
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_tasks::ScheduledTaskName;
///
/// const BAD: ScheduledTaskName = ScheduledTaskName::new("");
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_tasks::ScheduledTaskName;
///
/// // 63 bytes, one over the limit.
/// const BAD: ScheduledTaskName =
///     ScheduledTaskName::new("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScheduledTaskName(Cow<'static, str>);

impl ScheduledTaskName {
    /// Validates a literal. Meant for `const` items, where an invalid value fails compilation:
    ///
    /// ```
    /// use aster_forge_tasks::ScheduledTaskName;
    ///
    /// const TRASH_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("trash-cleanup");
    /// assert_eq!(TRASH_CLEANUP.as_str(), "trash-cleanup");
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
        match validate_name(value.as_bytes()) {
            Ok(()) => Self(Cow::Borrowed(value)),
            Err(error) => panic!("{}", error.rule()),
        }
    }

    /// Validates a runtime value, such as a task kind's wire value.
    ///
    /// # Errors
    ///
    /// [`ScheduledTaskNameError`] naming the first rule `value` breaks; it never contains `value`.
    pub fn parse(value: &str) -> Result<Self, ScheduledTaskNameError> {
        validate_name(value.as_bytes())?;
        Ok(Self(Cow::Owned(value.to_owned())))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ScheduledTaskName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The rule a scheduled task name broke. The input itself is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScheduledTaskNameError {
    /// The name is empty.
    #[error("a scheduled task name must not be empty")]
    Empty,
    /// Longer than [`SCHEDULED_TASK_NAME_MAX_LEN`] bytes.
    #[error("a scheduled task name must be at most 62 bytes")]
    TooLong,
    /// A segment does not start with a lowercase ASCII letter (also an empty segment: a leading,
    /// trailing or doubled `.`).
    #[error("each segment of a scheduled task name must start with a lowercase ASCII letter")]
    InvalidStart,
    /// The name contains a byte outside `[a-z0-9_.-]` (such as `:` or an uppercase letter).
    #[error("a scheduled task name may contain only a-z, 0-9, '_', '-' and '.'")]
    InvalidCharacter,
    /// A segment ends with `-`.
    #[error("no segment of a scheduled task name may end with '-'")]
    TrailingHyphen,
}

impl ScheduledTaskNameError {
    /// The rule, for const evaluation.
    const fn rule(self) -> &'static str {
        match self {
            Self::Empty => "a scheduled task name must not be empty",
            Self::TooLong => "a scheduled task name must be at most 62 bytes",
            Self::InvalidStart => {
                "each segment of a scheduled task name must start with a lowercase ASCII letter"
            }
            Self::InvalidCharacter => {
                "a scheduled task name may contain only a-z, 0-9, '_', '-' and '.'"
            }
            Self::TrailingHyphen => "no segment of a scheduled task name may end with '-'",
        }
    }
}

const fn validate_name(bytes: &[u8]) -> Result<(), ScheduledTaskNameError> {
    if bytes.is_empty() {
        return Err(ScheduledTaskNameError::Empty);
    }
    if bytes.len() > SCHEDULED_TASK_NAME_MAX_LEN {
        return Err(ScheduledTaskNameError::TooLong);
    }
    let mut tail = bytes;
    let mut segment_starts = true;
    let mut previous = b'.';
    while let [byte, more @ ..] = tail {
        if segment_starts {
            if !byte.is_ascii_lowercase() {
                return Err(ScheduledTaskNameError::InvalidStart);
            }
            segment_starts = false;
        } else if *byte == b'.' {
            if previous == b'-' {
                return Err(ScheduledTaskNameError::TrailingHyphen);
            }
            segment_starts = true;
        } else if !(byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || *byte == b'_'
            || *byte == b'-')
        {
            return Err(ScheduledTaskNameError::InvalidCharacter);
        }
        previous = *byte;
        tail = more;
    }
    if segment_starts {
        return Err(ScheduledTaskNameError::InvalidStart);
    }
    if previous == b'-' {
        return Err(ScheduledTaskNameError::TrailingHyphen);
    }
    Ok(())
}

/// The identity of one scheduled task: its product namespace and its name.
///
/// Both parts are validated by their types, so a key is always valid and its [`Self::id`] is
/// unambiguous and fits the id column. Products declare it as a constant:
///
/// ```
/// use aster_forge_tasks::{ScheduledTaskKey, ScheduledTaskName};
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// const DRIVE: ReverseDns = ReverseDns::new("com.astercosm.drive");
/// const TRASH_CLEANUP: ScheduledTaskKey =
///     ScheduledTaskKey::new(DRIVE, ScheduledTaskName::new("trash-cleanup"));
/// assert_eq!(TRASH_CLEANUP.id(), "com.astercosm.drive:trash-cleanup");
/// ```
///
/// A malformed namespace does not compile either:
///
/// ```compile_fail,E0080
/// use aster_forge_tasks::{ScheduledTaskKey, ScheduledTaskName};
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// const BAD: ScheduledTaskKey = ScheduledTaskKey::new(
///     ReverseDns::new("aster_drive"),
///     ScheduledTaskName::new("trash-cleanup"),
/// );
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScheduledTaskKey {
    namespace: ReverseDns,
    name: ScheduledTaskName,
}

impl ScheduledTaskKey {
    /// The key of task `name` in product namespace `namespace`.
    #[must_use]
    pub const fn new(namespace: ReverseDns, name: ScheduledTaskName) -> Self {
        Self { namespace, name }
    }

    /// The product namespace.
    #[must_use]
    pub const fn namespace(&self) -> &ReverseDns {
        &self.namespace
    }

    /// The task name.
    #[must_use]
    pub const fn name(&self) -> &ScheduledTaskName {
        &self.name
    }

    /// The persisted id, `<namespace>:<name>`: at most [`SCHEDULED_TASK_ID_MAX_LEN`] bytes, and
    /// distinct keys never share an id.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}{ID_SEPARATOR}{}", self.namespace, self.name)
    }
}

impl fmt::Display for ScheduledTaskKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}{ID_SEPARATOR}{}", self.namespace, self.name)
    }
}

#[cfg(test)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
mod tests {
    use super::*;

    fn name_of_len(len: usize) -> String {
        "a".repeat(len)
    }

    fn namespace_of_len(len: usize) -> String {
        // `a.` repeated, then `a`s to reach `len`: every segment stays within 63 bytes.
        let mut value = String::from("com.");
        while value.len() + 61 < len {
            value.push_str(&"a".repeat(60));
            value.push('.');
        }
        value.push_str(&"a".repeat(len - value.len()));
        value
    }

    #[test]
    fn the_limits_add_up_to_the_id_column() {
        assert_eq!(SCHEDULED_TASK_NAME_MAX_LEN, 62);
        assert_eq!(
            REVERSE_DNS_MAX_LEN + ID_SEPARATOR.len_utf8() + SCHEDULED_TASK_NAME_MAX_LEN,
            SCHEDULED_TASK_ID_MAX_LEN
        );
    }

    #[test]
    fn names_at_the_limit_pass_and_one_over_fails() {
        let at_limit = name_of_len(SCHEDULED_TASK_NAME_MAX_LEN);
        assert_eq!(
            ScheduledTaskName::parse(&at_limit)
                .expect("at the limit")
                .as_str(),
            at_limit
        );
        assert_eq!(
            ScheduledTaskName::parse(&name_of_len(SCHEDULED_TASK_NAME_MAX_LEN + 1)),
            Err(ScheduledTaskNameError::TooLong)
        );
        assert_eq!(
            ScheduledTaskName::parse("a").expect("one byte").as_str(),
            "a"
        );
    }

    #[test]
    fn names_break_exactly_one_named_rule() {
        for (value, error) in [
            ("", ScheduledTaskNameError::Empty),
            ("1cleanup", ScheduledTaskNameError::InvalidStart),
            ("-cleanup", ScheduledTaskNameError::InvalidStart),
            ("_cleanup", ScheduledTaskNameError::InvalidStart),
            ("Cleanup", ScheduledTaskNameError::InvalidStart),
            ("trash:cleanup", ScheduledTaskNameError::InvalidCharacter),
            (".cleanup", ScheduledTaskNameError::InvalidStart),
            ("trash.", ScheduledTaskNameError::InvalidStart),
            ("trash..cleanup", ScheduledTaskNameError::InvalidStart),
            ("trash.1cleanup", ScheduledTaskNameError::InvalidStart),
            ("trash-.cleanup", ScheduledTaskNameError::TrailingHyphen),
            ("trashCleanup", ScheduledTaskNameError::InvalidCharacter),
            ("trash cleanup", ScheduledTaskNameError::InvalidCharacter),
            ("trash/cleanup", ScheduledTaskNameError::InvalidCharacter),
            (
                "trash-clean\u{e9}",
                ScheduledTaskNameError::InvalidCharacter,
            ),
            ("trash-", ScheduledTaskNameError::TrailingHyphen),
        ] {
            assert_eq!(ScheduledTaskName::parse(value), Err(error), "{value:?}");
            assert!(!error.to_string().contains(value) || value.is_empty());
        }
        for value in [
            "trash-cleanup",
            "mfa_flow_cleanup",
            "a1",
            "task-2",
            "a_",
            "com.astercosm.forge.audit.upkeep",
        ] {
            assert_eq!(
                ScheduledTaskName::parse(value).expect(value).as_str(),
                value
            );
        }
    }

    /// The name rules are exactly the rules of `ReverseDns` segments, within the name's length:
    /// a value is a valid name iff `x.<value>` is a valid `ReverseDns`.
    #[test]
    fn name_rules_equal_reverse_dns_segments() {
        let alphabet: Vec<char> = "az09_-.:A \u{e9}".chars().collect();
        let mut values = vec![String::new()];
        for _ in 0..3 {
            let mut next = Vec::new();
            for value in &values {
                for character in &alphabet {
                    next.push(format!("{value}{character}"));
                }
            }
            values.extend(next);
        }
        for value in values {
            assert_eq!(
                ScheduledTaskName::parse(&value).is_ok(),
                ReverseDns::parse(&format!("x.{value}")).is_ok(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn the_longest_key_fills_the_id_column_exactly() {
        let namespace = namespace_of_len(REVERSE_DNS_MAX_LEN);
        let key = ScheduledTaskKey::new(
            ReverseDns::parse(&namespace).expect("longest namespace"),
            ScheduledTaskName::parse(&name_of_len(SCHEDULED_TASK_NAME_MAX_LEN))
                .expect("longest name"),
        );
        assert_eq!(key.id().len(), SCHEDULED_TASK_ID_MAX_LEN);
        assert_eq!(key.to_string(), key.id());
        assert!(ReverseDns::parse(&namespace_of_len(REVERSE_DNS_MAX_LEN + 1)).is_err());
    }

    /// The pair that collided under the old `format!("{namespace}:{name}")` cannot be built, and
    /// distinct keys have distinct ids: splitting an id at its only `:` gives the parts back.
    #[test]
    fn ids_are_unambiguous() {
        assert!(ReverseDns::parse("a:b.c").is_err());
        assert!(ScheduledTaskName::parse("b:c").is_err());
        let keys = [
            ("com.example", "a"),
            ("com.example", "b"),
            ("com.example.a", "b"),
            ("com.example_a", "b"),
            ("com.example", "a.b"),
            ("org.example", "a"),
        ]
        .map(|(namespace, name)| {
            ScheduledTaskKey::new(
                ReverseDns::parse(namespace).expect("namespace"),
                ScheduledTaskName::parse(name).expect("name"),
            )
        });
        for key in &keys {
            let id = key.id();
            assert_eq!(id.matches(ID_SEPARATOR).count(), 1);
            let (namespace, name) = id.split_once(ID_SEPARATOR).expect("separator");
            assert_eq!(namespace, key.namespace().as_str());
            assert_eq!(name, key.name().as_str());
        }
        let mut ids: Vec<String> = keys.iter().map(ScheduledTaskKey::id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), keys.len());
    }
}
