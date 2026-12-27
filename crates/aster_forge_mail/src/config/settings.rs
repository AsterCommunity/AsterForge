//! The mail runtime settings as setting types (#512): a product declares each as an
//! `aster_forge_config::system::ConfigKey` of the type, which checks a saved value and reads a stored one.
//!
//! Each type's `FromStr` is the rule, and its `Display` is the stored form, the same text the
//! normalizers these types replace stored: an existing row parses as it is and is never rewritten.
//! The on/off encryption setting is an `aster_forge_utils::setting::Switch`; products map its
//! value to [`crate::MailSecurity`] once where runtime settings are built.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::text::{is_blank, is_trimmed};

use super::{
    MAIL_FROM_NAME_MAX_LEN, MAIL_TEMPLATE_MAX_BODY_LEN, MAIL_TEMPLATE_MAX_SUBJECT_LEN,
    MailConfigError, MailConfigField, MailConfigProblem,
};

/// Implements `Display`, `as_str`, `into_string` and `SettingValue` for a text setting.
macro_rules! text_setting {
    ($name:ident, $value_type:expr) => {
        impl $name {
            /// The value, as it is stored.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// The value, as it is stored.
            #[must_use]
            pub fn into_string(self) -> String {
                self.0.into()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl SettingValue for $name {
            const VALUE_TYPE: ConfigValueType = $value_type;
        }
    };
}

/// The SMTP relay host: trimmed and lower-cased, without inner whitespace. Empty means not
/// configured.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SmtpHost(String);

impl FromStr for SmtpHost {
    type Err = MailConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let host = value.trim().to_ascii_lowercase();
        if host.contains(char::is_whitespace) {
            return Err(MailConfigError::new(
                MailConfigField::SmtpHost,
                MailConfigProblem::ContainsWhitespace,
            ));
        }
        Ok(Self(host))
    }
}

text_setting!(SmtpHost, ConfigValueType::String);

/// The sender address: an email address by Forge's rules, stored as
/// [`NormalizedEmail`] writes it. Empty means not configured.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct MailFromAddress(String);

impl FromStr for MailFromAddress {
    type Err = MailConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().is_empty() {
            return Ok(Self::default());
        }
        NormalizedEmail::parse(value)
            .map(|address| Self(address.into_string()))
            .map_err(|error| {
                MailConfigError::new(
                    MailConfigField::FromAddress,
                    MailConfigProblem::InvalidEmail(error),
                )
            })
    }
}

text_setting!(MailFromAddress, ConfigValueType::String);

/// The sender's display name: trimmed, at most [`MAIL_FROM_NAME_MAX_LEN`] bytes.
///
/// A built-in default is a constant, checked when it is compiled:
///
/// ```
/// use aster_forge_mail::MailFromName;
///
/// const DEFAULT_FROM_NAME: MailFromName = MailFromName::from_static("Aster");
/// assert_eq!(DEFAULT_FROM_NAME.as_str(), "Aster");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct MailFromName(Cow<'static, str>);

impl MailFromName {
    /// `name` as it is stored: a constant, without copying it. Takes exactly the names
    /// [`FromStr`] stores unchanged: trimmed, at most [`MAIL_FROM_NAME_MAX_LEN`] bytes. In a
    /// `const` item (or a `const { }` block) a name that breaks the rule does not compile:
    ///
    /// ```compile_fail,E0080
    /// const NAME: aster_forge_mail::MailFromName =
    ///     aster_forge_mail::MailFromName::from_static(" Aster ");
    /// # fn main() { let _ = NAME; }
    /// ```
    ///
    /// (a trimmed name compiles:)
    ///
    /// ```
    /// const NAME: aster_forge_mail::MailFromName =
    ///     aster_forge_mail::MailFromName::from_static("Aster");
    /// # fn main() { let _ = NAME; }
    /// ```
    ///
    /// # Panics
    ///
    /// When `name` breaks the rule: evaluated in a constant, a compile error. A name known only at
    /// run time is parsed ([`FromStr`]) instead.
    ///
    /// A call inside a `const fn` is checked only when that function runs in a constant: called at
    /// run time (a `match self` arm returning the value), it panics then, so wrap each such call
    /// in `const { }`.
    #[must_use]
    pub const fn from_static(name: &'static str) -> Self {
        assert!(
            is_trimmed(name),
            "MailFromName::from_static: the name must be trimmed (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            name.len() <= MAIL_FROM_NAME_MAX_LEN,
            "MailFromName::from_static: the name exceeds MAIL_FROM_NAME_MAX_LEN bytes (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        Self(Cow::Borrowed(name))
    }
}

impl FromStr for MailFromName {
    type Err = MailConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let name = value.trim();
        if name.len() > MAIL_FROM_NAME_MAX_LEN {
            return Err(MailConfigError::new(
                MailConfigField::FromName,
                MailConfigProblem::TooLong {
                    max_bytes: MAIL_FROM_NAME_MAX_LEN,
                },
            ));
        }
        Ok(Self(Cow::Owned(name.to_owned())))
    }
}

text_setting!(MailFromName, ConfigValueType::String);

/// A mail template's subject: trimmed, one line, not empty, at most
/// [`MAIL_TEMPLATE_MAX_SUBJECT_LEN`] bytes.
///
/// A bundled subject is a constant, checked when it is compiled:
///
/// ```
/// use aster_forge_mail::MailTemplateSubject;
///
/// const RESET_SUBJECT: MailTemplateSubject = MailTemplateSubject::from_static("Reset your password");
/// assert_eq!(RESET_SUBJECT.as_str(), "Reset your password");
/// ```
///
/// A `const fn` that picks a subject at run time wraps each call in `const { }`, so every subject
/// is still checked when it is compiled:
///
/// ```
/// use aster_forge_mail::MailTemplateSubject;
///
/// enum Template {
///     PasswordReset,
///     Invitation,
/// }
///
/// impl Template {
///     const fn subject(&self) -> MailTemplateSubject {
///         match self {
///             // A bundled file ending in a newline is trimmed in the constant.
///             Self::PasswordReset => const {
///                 MailTemplateSubject::from_static("Reset your password\n".trim_ascii_end())
///             },
///             Self::Invitation => const { MailTemplateSubject::from_static("You are invited") },
///         }
///     }
/// }
/// assert_eq!(Template::PasswordReset.subject().as_str(), "Reset your password");
/// assert_eq!(Template::Invitation.subject().as_str(), "You are invited");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MailTemplateSubject(Cow<'static, str>);

impl MailTemplateSubject {
    /// `subject` as it is stored: a constant, without copying it. Takes exactly the subjects
    /// [`FromStr`] stores unchanged: trimmed, one line, not empty, at most
    /// [`MAIL_TEMPLATE_MAX_SUBJECT_LEN`] bytes. In a `const` item (or a `const { }` block) a
    /// subject that breaks the rule does not compile:
    ///
    /// ```compile_fail,E0080
    /// const SUBJECT: aster_forge_mail::MailTemplateSubject =
    ///     aster_forge_mail::MailTemplateSubject::from_static("Reset\nyour password");
    /// # fn main() { let _ = SUBJECT; }
    /// ```
    ///
    /// (one line compiles:)
    ///
    /// ```
    /// const SUBJECT: aster_forge_mail::MailTemplateSubject =
    ///     aster_forge_mail::MailTemplateSubject::from_static("Reset your password");
    /// # fn main() { let _ = SUBJECT; }
    /// ```
    ///
    /// # Panics
    ///
    /// When `subject` breaks the rule: evaluated in a constant, a compile error. A subject known
    /// only at run time is parsed ([`FromStr`]) instead.
    ///
    /// A call inside a `const fn` is checked only when that function runs in a constant: called at
    /// run time (a `match self` arm returning the value), it panics then, so wrap each such call
    /// in `const { }`.
    #[must_use]
    pub const fn from_static(subject: &'static str) -> Self {
        assert!(
            !subject.is_empty(),
            "MailTemplateSubject::from_static: the subject is empty (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            is_trimmed(subject),
            "MailTemplateSubject::from_static: the subject must be trimmed (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            !has_byte(subject, b'\r') && !has_byte(subject, b'\n'),
            "MailTemplateSubject::from_static: the subject must be one line (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            subject.len() <= MAIL_TEMPLATE_MAX_SUBJECT_LEN,
            "MailTemplateSubject::from_static: the subject exceeds MAIL_TEMPLATE_MAX_SUBJECT_LEN bytes (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        Self(Cow::Borrowed(subject))
    }
}

impl FromStr for MailTemplateSubject {
    type Err = MailConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let refuse = |problem| MailConfigError::new(MailConfigField::TemplateSubject, problem);
        let subject = value.trim();
        if subject.is_empty() {
            return Err(refuse(MailConfigProblem::Empty));
        }
        if subject.contains(['\r', '\n']) {
            return Err(refuse(MailConfigProblem::MultipleLines));
        }
        if subject.len() > MAIL_TEMPLATE_MAX_SUBJECT_LEN {
            return Err(refuse(MailConfigProblem::TooLong {
                max_bytes: MAIL_TEMPLATE_MAX_SUBJECT_LEN,
            }));
        }
        Ok(Self(Cow::Owned(subject.to_owned())))
    }
}

text_setting!(MailTemplateSubject, ConfigValueType::String);

/// A mail template's HTML body: line breaks stored as `\n`, not blank, at most
/// [`MAIL_TEMPLATE_MAX_BODY_LEN`] bytes.
///
/// A bundled body is a constant, checked when it is compiled (`include_str!` of a template file
/// with `\n` line breaks works the same way):
///
/// ```
/// use aster_forge_mail::MailTemplateBody;
///
/// const RESET_BODY: MailTemplateBody = MailTemplateBody::from_static("<p>{{link}}</p>\n");
/// assert_eq!(RESET_BODY.as_str(), "<p>{{link}}</p>\n");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MailTemplateBody(Cow<'static, str>);

impl MailTemplateBody {
    /// `body` as it is stored: a constant, without copying it. Takes exactly the bodies
    /// [`FromStr`] stores unchanged: line breaks as `\n` (no `\r`), not blank, at most
    /// [`MAIL_TEMPLATE_MAX_BODY_LEN`] bytes. In a `const` item (or a `const { }` block) a body
    /// that breaks the rule does not compile:
    ///
    /// ```compile_fail,E0080
    /// const BODY: aster_forge_mail::MailTemplateBody =
    ///     aster_forge_mail::MailTemplateBody::from_static("<p>reset</p>\r\n");
    /// # fn main() { let _ = BODY; }
    /// ```
    ///
    /// (`\n` line breaks compile:)
    ///
    /// ```
    /// const BODY: aster_forge_mail::MailTemplateBody =
    ///     aster_forge_mail::MailTemplateBody::from_static("<p>reset</p>\n");
    /// # fn main() { let _ = BODY; }
    /// ```
    ///
    /// # Panics
    ///
    /// When `body` breaks the rule: evaluated in a constant, a compile error. A body known only at
    /// run time is parsed ([`FromStr`]) instead.
    ///
    /// A call inside a `const fn` is checked only when that function runs in a constant: called at
    /// run time (a `match self` arm returning the value), it panics then, so wrap each such call
    /// in `const { }`.
    #[must_use]
    pub const fn from_static(body: &'static str) -> Self {
        assert!(
            !has_byte(body, b'\r'),
            "MailTemplateBody::from_static: the body must use \\n line breaks, not \\r (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            !is_blank(body),
            "MailTemplateBody::from_static: the body is blank (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            body.len() <= MAIL_TEMPLATE_MAX_BODY_LEN,
            "MailTemplateBody::from_static: the body exceeds MAIL_TEMPLATE_MAX_BODY_LEN bytes (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        Self(Cow::Borrowed(body))
    }
}

impl FromStr for MailTemplateBody {
    type Err = MailConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let refuse = |problem| MailConfigError::new(MailConfigField::TemplateBody, problem);
        let body = value.replace("\r\n", "\n").replace('\r', "\n");
        if body.trim().is_empty() {
            return Err(refuse(MailConfigProblem::Empty));
        }
        if body.len() > MAIL_TEMPLATE_MAX_BODY_LEN {
            return Err(refuse(MailConfigProblem::TooLong {
                max_bytes: MAIL_TEMPLATE_MAX_BODY_LEN,
            }));
        }
        Ok(Self(Cow::Owned(body)))
    }
}

/// Whether `text` holds the ASCII byte `byte`, in `const`.
const fn has_byte(text: &str, byte: u8) -> bool {
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == byte {
            return true;
        }
        rest = tail;
    }
    false
}

text_setting!(MailTemplateBody, ConfigValueType::Multiline);

#[cfg(test)]
mod tests;
