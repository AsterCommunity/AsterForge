//! Product-neutral mail runtime configuration.

use std::fmt;

use aster_forge_utils::setting::{Bounded, Bounds, CountBounds};
use aster_forge_validation::ValidationError;

use crate::redacted::Redacted;

mod settings;

pub use settings::{
    MailFromAddress, MailFromName, MailTemplateBody, MailTemplateSubject, SmtpHost,
};

/// Maximum subject length of a [`MailTemplateSubject`].
pub const MAIL_TEMPLATE_MAX_SUBJECT_LEN: usize = 255;

/// Maximum HTML body length of a [`MailTemplateBody`].
pub const MAIL_TEMPLATE_MAX_BODY_LEN: usize = 64 * 1024;

/// Maximum length of a [`MailFromName`].
pub const MAIL_FROM_NAME_MAX_LEN: usize = 128;

/// Default SMTP port used by Aster services when runtime config is absent.
pub const DEFAULT_MAIL_SMTP_PORT: SmtpPort = SmtpPort::new::<587>();

/// How the SMTP transport secures its connection.
///
/// A product's `mail_security` setting is a boolean toggle in configuration (`Switch`); map
/// `true` to [`Self::Auto`] and `false` to [`Self::Plaintext`] once where its runtime settings
/// are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailSecurity {
    /// Plaintext SMTP: the connection is not encrypted, and a build without a TLS backend can
    /// deliver the message.
    Plaintext,
    /// Encrypt the connection: implicit TLS on port 465 and required STARTTLS on any other port,
    /// never falling back to plaintext. A build without a TLS backend refuses these settings
    /// before connecting ([`crate::MailDeliveryError::Tls`]).
    Auto,
}

impl MailSecurity {
    /// Whether this policy encrypts the SMTP connection.
    #[must_use]
    pub const fn encrypts(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Default SMTP security policy used by Aster services when runtime config is absent:
/// [`MailSecurity::Auto`].
pub const DEFAULT_MAIL_SECURITY: MailSecurity = MailSecurity::Auto;

/// Runtime SMTP settings shared by Aster service mail senders.
///
/// Product crates still own config keys, persistence, validation error mapping,
/// and transport error mapping. This struct only keeps the repeated SMTP
/// readiness rules and sender envelope values in one place.
///
/// `Debug` never prints the password: it shows `Some(<redacted>)` when one is set (by the same
/// trim rule as [`Self::is_ready_for_delivery`]) and `None` otherwise.
///
/// Product crates still own the concrete configuration keys, default values and API error
/// mapping. This crate keeps the mail settings' types (each the rule and the stored form of one
/// setting, declared by a product as an `aster_forge_config::system::ConfigKey`) and this
/// product-neutral runtime settings model, which the shared sender implementations use.
#[derive(Clone, PartialEq, Eq)]
pub struct MailRuntimeSettings {
    /// SMTP relay host.
    pub smtp_host: String,
    /// SMTP relay port.
    pub smtp_port: SmtpPort,
    /// Optional SMTP username.
    pub smtp_username: String,
    /// Optional SMTP password.
    pub smtp_password: String,
    /// Sender email address.
    pub from_address: String,
    /// Sender display name.
    pub from_name: String,
    /// How the SMTP transport secures its connection.
    pub security: MailSecurity,
}

impl MailRuntimeSettings {
    /// Returns whether the minimum outbound mail settings are configured.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        !self.smtp_host.trim().is_empty() && !self.from_address.trim().is_empty()
    }

    /// Returns whether settings are ready for a delivery attempt.
    ///
    /// The SMTP auth fields are intentionally all-or-nothing so products do not
    /// accidentally attempt passwordless auth or send a password without a user.
    #[must_use]
    pub fn is_ready_for_delivery(&self) -> bool {
        self.is_configured()
            && self.smtp_username.trim().is_empty() == self.smtp_password.trim().is_empty()
    }
}

impl fmt::Debug for MailRuntimeSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructured so a new field cannot be left out (or printed) by accident.
        let Self {
            smtp_host,
            smtp_port,
            smtp_username,
            smtp_password,
            from_address,
            from_name,
            security,
        } = self;
        formatter
            .debug_struct("MailRuntimeSettings")
            .field("smtp_host", smtp_host)
            .field("smtp_port", &smtp_port.get::<u16>())
            .field("smtp_username", smtp_username)
            // Whether a password is configured is useful to see, the password is not.
            .field(
                "smtp_password",
                &(!smtp_password.trim().is_empty()).then_some(Redacted),
            )
            .field("from_address", from_address)
            .field("from_name", from_name)
            .field("security", security)
            .finish()
    }
}

/// A mail setting's refusal, the parse error of its type. `Display` names the setting and the rule
/// broken, never the value; the `aster_forge_config::system::ConfigKey` reading or checking the setting
/// names the key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid mail setting {field}: {problem}")]
pub struct MailConfigError {
    /// The refused setting.
    pub field: MailConfigField,
    /// Why it was refused.
    pub problem: MailConfigProblem,
}

impl MailConfigError {
    const fn new(field: MailConfigField, problem: MailConfigProblem) -> Self {
        Self { field, problem }
    }

    /// A stable code for metrics and log labels: the refused setting and the rule it broke,
    /// joined by `.` (`from_address.invalid_email`, say). It never holds the value, so a metric
    /// label built from it is bounded and safe. Products that branch on the refusal match
    /// [`Self::field`] and [`Self::problem`] instead; this is for labeling only.
    #[must_use]
    pub fn code(&self) -> &'static str {
        use MailConfigField as F;
        use MailConfigProblem as P;
        match (self.field, &self.problem) {
            (F::SmtpHost, P::Empty) => "smtp_host.empty",
            (F::SmtpHost, P::ContainsWhitespace) => "smtp_host.contains_whitespace",
            (F::SmtpHost, P::MultipleLines) => "smtp_host.multiple_lines",
            (F::SmtpHost, P::TooLong { .. }) => "smtp_host.too_long",
            (F::SmtpHost, P::InvalidEmail(_)) => "smtp_host.invalid_email",
            (F::FromAddress, P::Empty) => "from_address.empty",
            (F::FromAddress, P::ContainsWhitespace) => "from_address.contains_whitespace",
            (F::FromAddress, P::MultipleLines) => "from_address.multiple_lines",
            (F::FromAddress, P::TooLong { .. }) => "from_address.too_long",
            (F::FromAddress, P::InvalidEmail(_)) => "from_address.invalid_email",
            (F::FromName, P::Empty) => "from_name.empty",
            (F::FromName, P::ContainsWhitespace) => "from_name.contains_whitespace",
            (F::FromName, P::MultipleLines) => "from_name.multiple_lines",
            (F::FromName, P::TooLong { .. }) => "from_name.too_long",
            (F::FromName, P::InvalidEmail(_)) => "from_name.invalid_email",
            (F::TemplateSubject, P::Empty) => "template_subject.empty",
            (F::TemplateSubject, P::ContainsWhitespace) => "template_subject.contains_whitespace",
            (F::TemplateSubject, P::MultipleLines) => "template_subject.multiple_lines",
            (F::TemplateSubject, P::TooLong { .. }) => "template_subject.too_long",
            (F::TemplateSubject, P::InvalidEmail(_)) => "template_subject.invalid_email",
            (F::TemplateBody, P::Empty) => "template_body.empty",
            (F::TemplateBody, P::ContainsWhitespace) => "template_body.contains_whitespace",
            (F::TemplateBody, P::MultipleLines) => "template_body.multiple_lines",
            (F::TemplateBody, P::TooLong { .. }) => "template_body.too_long",
            (F::TemplateBody, P::InvalidEmail(_)) => "template_body.invalid_email",
        }
    }
}

/// The mail setting a [`MailConfigError`] refers to, one per setting type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailConfigField {
    /// [`SmtpHost`].
    SmtpHost,
    /// [`MailFromAddress`].
    FromAddress,
    /// [`MailFromName`].
    FromName,
    /// [`MailTemplateSubject`].
    TemplateSubject,
    /// [`MailTemplateBody`].
    TemplateBody,
}

impl MailConfigField {
    /// Stable snake-case label, as `Display` writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SmtpHost => "smtp_host",
            Self::FromAddress => "from_address",
            Self::FromName => "from_name",
            Self::TemplateSubject => "template_subject",
            Self::TemplateBody => "template_body",
        }
    }
}

impl fmt::Display for MailConfigField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a mail setting was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailConfigProblem {
    /// The value is empty or only whitespace.
    #[error("must not be empty")]
    Empty,
    /// The value contains whitespace (SMTP host).
    #[error("must not contain whitespace")]
    ContainsWhitespace,
    /// The value contains a line break (template subject).
    #[error("must be a single line")]
    MultipleLines,
    /// The value is longer than allowed.
    #[error("must be at most {max_bytes} bytes")]
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value is not an email address by Forge's rules
    /// ([`NormalizedEmail::parse`](aster_forge_validation::email::NormalizedEmail::parse)). Its
    /// message, which is this problem's `Display`, names the rule the address broke and never the
    /// address; its kind classifies it. It is no `source()`: the text is already here.
    #[error("{0}")]
    InvalidEmail(ValidationError),
}

/// The range of an SMTP port: 1 to 65535.
#[derive(Debug)]
pub enum SmtpPortBounds {}

impl Bounds for SmtpPortBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 65_535;
    const NAME: &'static str = "SMTP port";
}

impl CountBounds for SmtpPortBounds {}

/// An SMTP port: 1 to 65535, used as a `u16` with `get::<u16>()`. A product declares its port
/// setting as an `aster_forge_config::system::ConfigKey<SmtpPort>`, which reads the stored value and
/// checks a saved one, like any typed setting (#478, #505, #512); a value that does not parse
/// refuses startup instead of falling back to a default.
///
/// ```
/// use aster_forge_mail::SmtpPort;
///
/// let port: SmtpPort = " 465 ".parse()?;
/// assert_eq!(port.get::<u16>(), 465);
/// assert_eq!(
///     "0".parse::<SmtpPort>().unwrap_err().to_string(),
///     "SMTP port must be between 1 and 65535"
/// );
/// # Ok::<(), aster_forge_utils::setting::SettingError>(())
/// ```
///
/// A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const NONE: aster_forge_mail::SmtpPort = aster_forge_mail::SmtpPort::new::<0>();
/// ```
pub type SmtpPort = Bounded<SmtpPortBounds>;

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailRuntimeSettings, MailSecurity, SmtpPort,
    };

    #[test]
    fn mail_security_encrypts_only_auto() {
        assert!(MailSecurity::Auto.encrypts());
        assert!(!MailSecurity::Plaintext.encrypts());
        assert!(DEFAULT_MAIL_SECURITY.encrypts());
        assert_eq!(DEFAULT_MAIL_SECURITY, MailSecurity::Auto);
    }

    /// The port is a whole number from 1 to 65535, read back as it is stored.
    #[test]
    fn an_smtp_port_is_one_to_65535() {
        for (text, port) in [
            ("587", 587_u16),
            (" 465 ", 465),
            ("1", 1),
            ("65535", 65_535),
        ] {
            let parsed: SmtpPort = text.parse().unwrap();
            assert_eq!(parsed.get::<u16>(), port, "{text:?}");
            assert_eq!(parsed.to_string(), port.to_string());
        }
        for text in ["0", "65536", "-1", "smtp", ""] {
            let error = text.parse::<SmtpPort>().unwrap_err();
            assert!(error.is_for::<SmtpPort>(), "{text:?}: {error}");
            assert!(
                error.to_string().starts_with("SMTP port must be"),
                "{error}"
            );
        }
        assert_eq!(DEFAULT_MAIL_SMTP_PORT.get::<u16>(), 587);
    }

    #[test]
    fn mail_runtime_settings_report_readiness() {
        let mut settings = MailRuntimeSettings {
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: DEFAULT_MAIL_SMTP_PORT,
            smtp_username: String::new(),
            smtp_password: String::new(),
            from_address: "ops@example.com".to_string(),
            from_name: "Aster Ops".to_string(),
            security: DEFAULT_MAIL_SECURITY,
        };
        assert!(settings.is_configured());
        assert!(settings.is_ready_for_delivery());

        settings.smtp_password = "secret".to_string();
        assert!(!settings.is_ready_for_delivery());

        settings.smtp_username = "ops".to_string();
        assert!(settings.is_ready_for_delivery());

        settings.smtp_host.clear();
        assert!(!settings.is_configured());
        assert!(!settings.is_ready_for_delivery());
    }

    #[test]
    fn mail_runtime_settings_debug_hides_the_password_and_keeps_the_rest() {
        let mut settings = MailRuntimeSettings {
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: SmtpPort::new::<2525>(),
            smtp_username: "relay-user".to_string(),
            smtp_password: "hunter2-smtp".to_string(),
            from_address: "ops@example.com".to_string(),
            from_name: "Aster Ops".to_string(),
            security: MailSecurity::Plaintext,
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("hunter2-smtp"), "{debug}");
        assert_eq!(
            debug,
            "MailRuntimeSettings { smtp_host: \"smtp.example.com\", smtp_port: 2525, \
             smtp_username: \"relay-user\", smtp_password: Some(<redacted>), \
             from_address: \"ops@example.com\", from_name: \"Aster Ops\", \
             security: Plaintext }"
        );
        let pretty = format!("{settings:#?}");
        assert!(!pretty.contains("hunter2-smtp"), "{pretty}");

        // Whitespace only counts as no password, as it does for delivery readiness.
        settings.smtp_password = "  ".to_string();
        assert!(format!("{settings:?}").contains("smtp_password: None"));
        settings.smtp_password.clear();
        assert!(format!("{settings:?}").contains("smtp_password: None"));
    }
}
