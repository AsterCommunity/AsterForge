//! The mail runtime settings as setting types (#512): a product declares each as an
//! `aster_forge_config::system::ConfigKey` of the type, which checks a saved value and reads a stored one.
//!
//! Each type's `FromStr` is the rule, and its `Display` is the stored form, the same text the
//! normalizers these types replace stored: an existing row parses as it is and is never rewritten.
//! The on/off encryption setting is an `aster_forge_utils::setting::Switch`.

use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_validation::email::NormalizedEmail;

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
                self.0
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
                    MailConfigProblem::InvalidEmail(error.kind()),
                )
            })
    }
}

text_setting!(MailFromAddress, ConfigValueType::String);

/// The sender's display name: trimmed, at most [`MAIL_FROM_NAME_MAX_LEN`] bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct MailFromName(String);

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
        Ok(Self(name.to_owned()))
    }
}

text_setting!(MailFromName, ConfigValueType::String);

/// A mail template's subject: trimmed, one line, not empty, at most
/// [`MAIL_TEMPLATE_MAX_SUBJECT_LEN`] bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MailTemplateSubject(String);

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
        Ok(Self(subject.to_owned()))
    }
}

text_setting!(MailTemplateSubject, ConfigValueType::String);

/// A mail template's HTML body: line breaks stored as `\n`, not blank, at most
/// [`MAIL_TEMPLATE_MAX_BODY_LEN`] bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MailTemplateBody(String);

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
        Ok(Self(body))
    }
}

text_setting!(MailTemplateBody, ConfigValueType::Multiline);

#[cfg(test)]
mod tests;
