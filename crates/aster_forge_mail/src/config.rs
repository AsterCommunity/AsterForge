//! Product-neutral mail runtime configuration normalization.
//!
//! Product crates still own the concrete configuration keys, default values, runtime config
//! reading, and API error mapping. This module keeps recurring validation and normalization rules
//! for mail-related config values, plus the product-neutral runtime settings model used by shared
//! sender implementations.

use std::fmt;

use aster_forge_utils::setting::{Bounded, Bounds, CountBounds, Switch};
use aster_forge_validation::ValidationErrorKind;
use aster_forge_validation::email::NormalizedEmail;

use crate::redacted::Redacted;

/// Maximum subject length accepted by the shared mail template normalizer.
pub const MAIL_TEMPLATE_MAX_SUBJECT_LEN: usize = 255;

/// Maximum HTML body length accepted by the shared mail template normalizer.
pub const MAIL_TEMPLATE_MAX_BODY_LEN: usize = 64 * 1024;

/// Maximum sender display name length accepted by the shared normalizer.
pub const MAIL_FROM_NAME_MAX_LEN: usize = 128;

/// Default SMTP port used by Aster services when runtime config is absent.
pub const DEFAULT_MAIL_SMTP_PORT: SmtpPort = SmtpPort::new::<587>();

/// Default SMTP encryption policy used by Aster services when runtime config is absent.
pub const DEFAULT_MAIL_SECURITY: bool = true;

/// Runtime SMTP settings shared by Aster service mail senders.
///
/// Product crates still own config keys, persistence, validation error mapping,
/// and transport error mapping. This struct only keeps the repeated SMTP
/// readiness rules and sender envelope values in one place.
///
/// `Debug` never prints the password: it shows `Some(<redacted>)` when one is set (by the same
/// trim rule as [`Self::is_ready_for_delivery`]) and `None` otherwise.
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
    /// Whether TLS/STARTTLS transport should be used.
    pub encryption_enabled: bool,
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
            encryption_enabled,
        } = self;
        formatter
            .debug_struct("MailRuntimeSettings")
            .field("smtp_host", smtp_host)
            .field("smtp_port", &smtp_port.get::<u16>())
            .field("smtp_username", smtp_username)
            .field(
                "smtp_password",
                &Redacted::presence(!smtp_password.trim().is_empty()),
            )
            .field("from_address", from_address)
            .field("from_name", from_name)
            .field("encryption_enabled", encryption_enabled)
            .finish()
    }
}

/// A mail setting the shared normalizers refused. `Display` names the setting and the rule broken,
/// never the value; the product maps it to its own configuration key (for example with
/// `aster_forge_config::ConfigCoreError::rejected_value`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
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
}

/// The mail setting a [`MailConfigError`] refers to, one per normalizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailConfigField {
    /// [`normalize_smtp_host_config_value`].
    SmtpHost,
    /// [`normalize_mail_address_config_value`].
    FromAddress,
    /// [`normalize_mail_name_config_value`].
    FromName,
    /// [`normalize_mail_security_config_value`].
    Security,
    /// [`normalize_mail_template_subject_config_value`].
    TemplateSubject,
    /// [`normalize_mail_template_body_config_value`].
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
            Self::Security => "security",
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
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
    /// The value is not one of the accepted boolean spellings.
    #[error("must be true or false (also 1/0, yes/no, on/off)")]
    NotABoolean,
    /// The value is not an email address by Forge's rules
    /// ([`NormalizedEmail::parse`]); the kind says which rule.
    #[error("must be a valid email address ({0})")]
    InvalidEmail(ValidationErrorKind),
}

/// Result type returned by shared mail configuration helpers.
pub type MailConfigResult<T> = std::result::Result<T, MailConfigError>;

/// The range of an SMTP port: 1 to 65535.
#[derive(Debug)]
pub enum SmtpPortBounds {}

impl Bounds for SmtpPortBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 65_535;
    const NAME: &'static str = "SMTP port";
}

impl CountBounds for SmtpPortBounds {}

/// An SMTP port: 1 to 65535, used as a `u16` with `get::<u16>()`. A product reads the stored
/// value with `aster_forge_config::read_parsed::<SmtpPort>` and normalizes a saved one with
/// `aster_forge_config::normalize_parsed::<SmtpPort>`, like any typed setting (#478, #505); a
/// value that does not parse refuses startup instead of falling back to a default.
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

/// Normalizes an SMTP host value.
///
/// Empty values are allowed so products can represent "mail is not configured"
/// without introducing product-specific sentinel values.
///
/// # Errors
///
/// Returns [`MailConfigError`] when the supplied value violates the corresponding mail setting contract.
pub fn normalize_smtp_host_config_value(value: &str) -> MailConfigResult<String> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Ok(String::new());
    }
    if normalized.contains(char::is_whitespace) {
        return Err(MailConfigError::new(
            MailConfigField::SmtpHost,
            MailConfigProblem::ContainsWhitespace,
        ));
    }
    Ok(normalized)
}

/// Normalizes a sender email address value.
///
/// Empty values are allowed so products can leave outbound mail disabled until
/// an operator configures both SMTP host and sender address.
///
/// # Errors
///
/// Returns [`MailConfigError`] when the supplied value violates the corresponding mail setting contract.
pub fn normalize_mail_address_config_value(value: &str) -> MailConfigResult<String> {
    if value.trim().is_empty() {
        return Ok(String::new());
    }
    NormalizedEmail::parse(value)
        .map(NormalizedEmail::into_string)
        .map_err(|error| {
            MailConfigError::new(
                MailConfigField::FromAddress,
                MailConfigProblem::InvalidEmail(error.kind()),
            )
        })
}

/// Normalizes a sender display name value.
///
/// # Errors
///
/// Returns [`MailConfigError`] when the supplied value violates the corresponding mail setting contract.
pub fn normalize_mail_name_config_value(value: &str) -> MailConfigResult<String> {
    let normalized = value.trim();
    if normalized.len() > MAIL_FROM_NAME_MAX_LEN {
        return Err(MailConfigError::new(
            MailConfigField::FromName,
            MailConfigProblem::TooLong {
                max_bytes: MAIL_FROM_NAME_MAX_LEN,
            },
        ));
    }
    Ok(normalized.to_string())
}

/// Normalizes a mail security config value: an on/off spelling ([`Switch`]), stored as `true` or
/// `false`.
///
/// # Errors
///
/// Returns [`MailConfigError`] when the supplied value violates the corresponding mail setting contract.
pub fn normalize_mail_security_config_value(value: &str) -> MailConfigResult<String> {
    match value.parse::<Switch>() {
        Ok(value) => Ok(value.to_string()),
        Err(_) => Err(MailConfigError::new(
            MailConfigField::Security,
            MailConfigProblem::NotABoolean,
        )),
    }
}

/// Normalizes a mail template subject.
///
/// # Errors
///
/// Returns [`MailConfigError`] when the supplied value violates the corresponding mail setting contract.
pub fn normalize_mail_template_subject_config_value(value: &str) -> MailConfigResult<String> {
    let refuse = |problem| MailConfigError::new(MailConfigField::TemplateSubject, problem);
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err(refuse(MailConfigProblem::Empty));
    }
    if normalized.contains(['\r', '\n']) {
        return Err(refuse(MailConfigProblem::MultipleLines));
    }
    if normalized.len() > MAIL_TEMPLATE_MAX_SUBJECT_LEN {
        return Err(refuse(MailConfigProblem::TooLong {
            max_bytes: MAIL_TEMPLATE_MAX_SUBJECT_LEN,
        }));
    }
    Ok(normalized.to_string())
}

/// Normalizes a mail template HTML body.
///
/// # Errors
///
/// Returns [`MailConfigError`] when the supplied value violates the corresponding mail setting contract.
pub fn normalize_mail_template_body_config_value(value: &str) -> MailConfigResult<String> {
    let refuse = |problem| MailConfigError::new(MailConfigField::TemplateBody, problem);
    let normalized = normalize_multiline(value);
    if normalized.trim().is_empty() {
        return Err(refuse(MailConfigProblem::Empty));
    }
    if normalized.len() > MAIL_TEMPLATE_MAX_BODY_LEN {
        return Err(refuse(MailConfigProblem::TooLong {
            max_bytes: MAIL_TEMPLATE_MAX_BODY_LEN,
        }));
    }
    Ok(normalized)
}

fn normalize_multiline(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailConfigError, MailConfigField,
        MailConfigProblem, MailRuntimeSettings, SmtpPort, normalize_mail_address_config_value,
        normalize_mail_name_config_value, normalize_mail_security_config_value,
        normalize_mail_template_body_config_value, normalize_mail_template_subject_config_value,
        normalize_smtp_host_config_value,
    };

    #[test]
    fn refusals_name_the_setting_and_the_rule_never_the_value() {
        let refused = |field, problem| Err(MailConfigError { field, problem });
        assert_eq!(
            normalize_smtp_host_config_value("smtp example.com"),
            refused(
                MailConfigField::SmtpHost,
                MailConfigProblem::ContainsWhitespace
            )
        );
        assert_eq!(
            normalize_mail_address_config_value("secret-user@example"),
            refused(
                MailConfigField::FromAddress,
                MailConfigProblem::InvalidEmail(
                    aster_forge_validation::ValidationErrorKind::Malformed
                )
            )
        );
        assert_eq!(
            normalize_mail_name_config_value(&"a".repeat(129)),
            refused(
                MailConfigField::FromName,
                MailConfigProblem::TooLong { max_bytes: 128 }
            )
        );
        assert_eq!(
            normalize_mail_security_config_value("sometimes"),
            refused(MailConfigField::Security, MailConfigProblem::NotABoolean)
        );
        assert_eq!(
            normalize_mail_template_subject_config_value("a\nb"),
            refused(
                MailConfigField::TemplateSubject,
                MailConfigProblem::MultipleLines
            )
        );
        assert_eq!(
            normalize_mail_template_body_config_value(" "),
            refused(MailConfigField::TemplateBody, MailConfigProblem::Empty)
        );

        let error = normalize_mail_address_config_value("secret-user@example").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid mail setting from_address: must be a valid email address (malformed)"
        );
        assert!(!format!("{error:?}").contains("secret-user"));
    }

    #[test]
    fn smtp_host_normalizer_allows_empty_and_rejects_spaces() {
        assert_eq!(normalize_smtp_host_config_value("  ").unwrap(), "");
        assert_eq!(
            normalize_smtp_host_config_value(" SMTP.Example.COM ").unwrap(),
            "smtp.example.com"
        );
        assert!(normalize_smtp_host_config_value("smtp example.com").is_err());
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
            encryption_enabled: DEFAULT_MAIL_SECURITY,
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
            encryption_enabled: false,
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("hunter2-smtp"), "{debug}");
        assert_eq!(
            debug,
            "MailRuntimeSettings { smtp_host: \"smtp.example.com\", smtp_port: 2525, \
             smtp_username: \"relay-user\", smtp_password: Some(<redacted>), \
             from_address: \"ops@example.com\", from_name: \"Aster Ops\", \
             encryption_enabled: false }"
        );
        let pretty = format!("{settings:#?}");
        assert!(!pretty.contains("hunter2-smtp"), "{pretty}");

        // Whitespace only counts as no password, as it does for delivery readiness.
        settings.smtp_password = "  ".to_string();
        assert!(format!("{settings:?}").contains("smtp_password: None"));
        settings.smtp_password.clear();
        assert!(format!("{settings:?}").contains("smtp_password: None"));
    }

    #[test]
    fn mail_address_normalizer_allows_empty_and_validates_email_shape() {
        assert_eq!(normalize_mail_address_config_value("  ").unwrap(), "");
        assert_eq!(
            normalize_mail_address_config_value(" Ops@Example.COM ").unwrap(),
            "ops@example.com"
        );
        assert!(normalize_mail_address_config_value("ops@example").is_err());
    }

    #[test]
    fn mail_name_normalizer_trims_and_limits_length() {
        assert_eq!(
            normalize_mail_name_config_value("  Aster Ops  ").unwrap(),
            "Aster Ops"
        );
        assert!(normalize_mail_name_config_value(&"a".repeat(129)).is_err());
    }

    #[test]
    fn mail_security_normalizer_accepts_bool_like_values() {
        assert_eq!(
            normalize_mail_security_config_value(" yes ").unwrap(),
            "true"
        );
        assert_eq!(
            normalize_mail_security_config_value("OFF").unwrap(),
            "false"
        );
        assert!(normalize_mail_security_config_value("sometimes").is_err());
    }

    #[test]
    fn template_subject_normalizer_rejects_empty_multiline_and_long_values() {
        assert_eq!(
            normalize_mail_template_subject_config_value("  Hello  ").unwrap(),
            "Hello"
        );
        assert!(normalize_mail_template_subject_config_value("  ").is_err());
        assert!(normalize_mail_template_subject_config_value("hello\nworld").is_err());
        assert!(normalize_mail_template_subject_config_value(&"a".repeat(256)).is_err());
    }

    #[test]
    fn template_body_normalizer_converts_crlf_and_enforces_limits() {
        assert_eq!(
            normalize_mail_template_body_config_value("line1\r\nline2").unwrap(),
            "line1\nline2"
        );
        assert!(normalize_mail_template_body_config_value("  ").is_err());
        assert!(normalize_mail_template_body_config_value(&"a".repeat(64 * 1024 + 1)).is_err());
    }
}
