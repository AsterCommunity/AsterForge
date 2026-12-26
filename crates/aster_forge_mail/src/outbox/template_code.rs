//! The product's mail template code and its format rules.

use std::borrow::Cow;
use std::fmt;

#[cfg(feature = "store")]
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use super::MailOutboxFieldProblem;

/// A product's mail template code: what an outbox row stores in `template_code`, what a
/// [`crate::MailTemplateDefinition`] registers, and what dispatch passes to logs and hooks.
///
/// Products own their codes (an enum or constants converted to this type); Forge only checks
/// that a code can be stored and read back unchanged on every backend:
///
/// - 1 to [`Self::MAX_BYTES`] (64) bytes, the width of the `template_code` column;
/// - a lowercase ASCII letter, then lowercase ASCII letters, digits and `_` (snake case, like
///   `password_reset`).
///
/// ASCII makes the byte limit exact on `PostgreSQL` and `MySQL`, whose `varchar(64)` counts
/// characters. Lowercase only means no two codes compare equal under `MySQL`'s case-insensitive
/// default collation. No whitespace, punctuation or control characters, so the stored value stays
/// readable and is safe as a log field or metric label.
///
/// Codes are static product constants: [`Self::new`] validates a literal at compile time, and
/// [`Self::parse`] validates runtime input (configuration, a stored row). Don't build codes from
/// user input or other unbounded values; they are a metric label.
///
/// The code borrows a static literal or owns one parsed at runtime (a stored row), so it is
/// `Clone` and not `Copy`: a `const fn` building one from a match arm constructs a new value on
/// each call (a `Cow::Borrowed` of a literal, no copy of the text), and hashing or comparing
/// borrows it. Passing one across the outbox or a hook clones the enum, never the borrowed string.
///
/// An invalid literal in a `const` item does not compile:
///
/// ```compile_fail,E0080
/// use aster_forge_mail::MailTemplateCode;
///
/// const BAD: MailTemplateCode = MailTemplateCode::new("Password-Reset");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "store", derive(DeriveValueType))]
#[cfg_attr(
    feature = "store",
    sea_orm(
        value_type = "String",
        from_str = "MailTemplateCode::parse",
        column_type = "String(sea_orm::sea_query::StringLen::N(64))"
    )
)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(ToSchema),
    schema(value_type = String, example = "password_reset")
)]
pub struct MailTemplateCode(Cow<'static, str>);

impl MailTemplateCode {
    /// The longest code in bytes: the width of the outbox `template_code` column.
    pub const MAX_BYTES: usize = 64;

    /// Validates a literal. Meant for `const` items, where an invalid code fails compilation:
    ///
    /// ```
    /// use aster_forge_mail::MailTemplateCode;
    ///
    /// const PASSWORD_RESET: MailTemplateCode = MailTemplateCode::new("password_reset");
    /// assert_eq!(PASSWORD_RESET.as_str(), "password_reset");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `code` breaks a rule; in a `const` item that is a compile error. Use
    /// [`Self::parse`] for values that are not literals.
    #[must_use]
    #[expect(
        clippy::panic,
        reason = "an invalid literal must fail const evaluation; runtime values use `parse`"
    )]
    pub const fn new(code: &'static str) -> Self {
        match validate_template_code(code.as_bytes()) {
            Ok(()) => Self(Cow::Borrowed(code)),
            Err(problem) => panic!("{}", template_code_rule(problem)),
        }
    }

    /// Validates a runtime value.
    ///
    /// # Errors
    ///
    /// The [`MailOutboxFieldProblem`] naming the first rule `code` breaks: `Empty`,
    /// `TooLong`, `InvalidStart` or `InvalidCharacter`. It never contains `code`.
    pub fn parse(code: &str) -> Result<Self, MailOutboxFieldProblem> {
        validate_template_code(code.as_bytes())?;
        Ok(Self(Cow::Owned(code.to_owned())))
    }

    /// The code as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MailTemplateCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A row's template code as the `template_code` log field (`%LoggedTemplateCode(code)`): a valid
/// code as it is, anything else escaped as a string literal. A row's code is the product's
/// stored text, and an old row may predate the code rules, so a line break in it cannot forge a
/// log record.
#[cfg(feature = "runtime-component")]
pub(super) struct LoggedTemplateCode<'a>(pub(super) &'a str);

#[cfg(feature = "runtime-component")]
impl fmt::Display for LoggedTemplateCode<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if validate_template_code(self.0.as_bytes()).is_ok() {
            formatter.write_str(self.0)
        } else {
            write!(formatter, "{:?}", self.0)
        }
    }
}

impl Serialize for MailTemplateCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MailTemplateCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = <Cow<'de, str>>::deserialize(deserializer)?;
        Self::parse(&code).map_err(|problem| {
            serde::de::Error::custom(format_args!("mail template code {problem}"))
        })
    }
}

/// The rule a template code broke, for const evaluation.
const fn template_code_rule(problem: MailOutboxFieldProblem) -> &'static str {
    match problem {
        MailOutboxFieldProblem::Empty => "a mail template code must not be empty",
        MailOutboxFieldProblem::TooLong { .. } => "a mail template code must be at most 64 bytes",
        MailOutboxFieldProblem::InvalidStart => {
            "a mail template code must start with a lowercase ASCII letter"
        }
        MailOutboxFieldProblem::InvalidCharacter => {
            "a mail template code may contain only a-z, 0-9 and '_'"
        }
        // Not a rule of template codes; `validate_template_code` never returns it.
        MailOutboxFieldProblem::NotAnEmailAddress => "a mail template code is malformed",
    }
}

/// Checks every template code rule, the length first so no work depends on an unbounded input.
const fn validate_template_code(bytes: &[u8]) -> Result<(), MailOutboxFieldProblem> {
    let [first, rest @ ..] = bytes else {
        return Err(MailOutboxFieldProblem::Empty);
    };
    if bytes.len() > MailTemplateCode::MAX_BYTES {
        return Err(MailOutboxFieldProblem::TooLong {
            max_bytes: MailTemplateCode::MAX_BYTES,
        });
    }
    if !first.is_ascii_lowercase() {
        return Err(MailOutboxFieldProblem::InvalidStart);
    }
    let mut tail = rest;
    while let [byte, more @ ..] = tail {
        if !matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_') {
            return Err(MailOutboxFieldProblem::InvalidCharacter);
        }
        tail = more;
    }
    Ok(())
}
