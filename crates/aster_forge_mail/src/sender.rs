//! Product-neutral mail sender implementations.
//!
//! This module owns the repeated mechanics for in-memory test delivery and SMTP delivery through
//! `lettre`. Product crates still decide how runtime settings are read, how delivery errors map to
//! their API error model, which test email copy they send, and how deliveries are audited.

use std::any::Any;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_utils::tls::{TlsBackend, TlsBackendChoiceError, resolve_tls_backend};
use async_trait::async_trait;
use lettre::message::{Mailbox, MultiPart, SinglePart, header::ContentType};
use lettre::transport::smtp::AsyncSmtpTransportBuilder;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use tokio::time::timeout;

use crate::{MailMessage, MailRecipient, MailRuntimeSettings, RenderedMail};

/// Default timeout applied to one SMTP send attempt.
pub const DEFAULT_SMTP_SEND_TIMEOUT_SECS: u64 = 15;

/// The port on which [`SmtpMailSender`] uses implicit TLS (SMTPS); any other port with
/// encryption enabled uses STARTTLS, required.
#[cfg(any(feature = "rustls", feature = "native-tls"))]
const IMPLICIT_TLS_PORT: u16 = 465;

/// The TLS backends this build compiled in. Rustls is the default feature; native TLS is used
/// only when the product chooses it, by enabling only `native-tls` or by passing
/// [`TlsBackend::Native`].
///
/// With exactly one backend compiled in, a sender built without a choice uses that one. With both
/// compiled in (Cargo feature unification can do that), [`SmtpMailSenderBuilder::build`]
/// requires [`SmtpMailSenderBuilder::tls_backend`] and otherwise fails with
/// [`SmtpMailSenderBuildError::TlsBackendNotChosen`]: Forge never falls back to native TLS.
/// Without any TLS feature plaintext SMTP still works, and settings that require TLS fail with
/// [`MailDeliveryError::TlsBackendNotCompiled`].
const COMPILED_TLS_BACKENDS: &[TlsBackend] = &[
    #[cfg(feature = "rustls")]
    TlsBackend::Rustls,
    #[cfg(feature = "native-tls")]
    TlsBackend::Native,
];

/// Why [`SmtpMailSenderBuilder::build`] made no sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SmtpMailSenderBuildError {
    /// Both the rustls and the native-tls backends are compiled in, and the builder was given no
    /// [`TlsBackend`]. Forge does not pick one: native TLS is never an implicit default.
    TlsBackendNotChosen,
    /// The builder chose a [`TlsBackend`] that `aster_forge_mail` was built without.
    TlsBackendNotCompiled {
        /// The chosen backend.
        backend: TlsBackend,
    },
}

impl fmt::Display for SmtpMailSenderBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TlsBackendNotChosen => formatter.write_str(
                "both SMTP TLS backends are compiled in (rustls and native-tls) and none was \
                 chosen; call SmtpMailSenderBuilder::tls_backend(TlsBackend::Rustls) or \
                 SmtpMailSenderBuilder::tls_backend(TlsBackend::Native) \
                 (aster_forge_utils::tls::TlsBackend)",
            ),
            Self::TlsBackendNotCompiled { backend } => write!(
                formatter,
                "the {backend} SMTP TLS backend was chosen but aster_forge_mail was built \
                 without its `{backend}` feature"
            ),
        }
    }
}

impl Error for SmtpMailSenderBuildError {}

/// Error returned by shared mail senders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailDeliveryError {
    /// Required runtime mail settings are missing.
    NotConfigured(String),
    /// The message envelope or body is invalid.
    InvalidMessage(String),
    /// SMTP transport configuration failed.
    Config(String),
    /// SMTP transport attempted delivery and failed.
    Delivery(String),
    /// Local sender state failed.
    Internal(String),
    /// The SMTP settings require TLS (encryption enabled: implicit TLS on port 465, STARTTLS
    /// otherwise) but this build has no TLS backend. Plaintext settings still deliver.
    TlsBackendNotCompiled,
}

impl fmt::Display for MailDeliveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(message)
            | Self::InvalidMessage(message)
            | Self::Config(message)
            | Self::Delivery(message)
            | Self::Internal(message) => formatter.write_str(message),
            Self::TlsBackendNotCompiled => formatter.write_str(
                "the SMTP settings require TLS but aster_forge_mail was built without a TLS \
                 backend; enable its `rustls` or `native-tls` feature",
            ),
        }
    }
}

impl Error for MailDeliveryError {}

/// Result type returned by shared mail senders.
pub type MailSendResult<T> = std::result::Result<T, MailDeliveryError>;

/// Product-neutral mail sender trait.
#[async_trait]
pub trait MailSender: Send + Sync {
    /// Sends a fully rendered message.
    async fn send(&self, message: MailMessage) -> MailSendResult<()>;

    /// Exposes concrete sender type for test downcasting.
    fn as_any(&self) -> &dyn Any;
}

/// Creates an in-memory sender for tests and local service wiring.
#[must_use]
pub fn memory_sender() -> Arc<dyn MailSender> {
    Arc::new(MemoryMailSender::default())
}

/// Downcasts a sender reference to [`MemoryMailSender`].
pub fn memory_sender_ref(sender: &Arc<dyn MailSender>) -> Option<&MemoryMailSender> {
    sender.as_ref().as_any().downcast_ref::<MemoryMailSender>()
}

/// In-memory sender that stores sent messages.
#[derive(Default)]
pub struct MemoryMailSender {
    outbox: Mutex<Vec<MailMessage>>,
}

impl MemoryMailSender {
    /// Returns all messages captured by this sender.
    pub fn messages(&self) -> Vec<MailMessage> {
        match self.outbox.lock() {
            Ok(outbox) => outbox.clone(),
            Err(error) => {
                tracing::error!(%error, "memory mail sender lock poisoned");
                Vec::new()
            }
        }
    }

    /// Returns the last captured message.
    pub fn last_message(&self) -> Option<MailMessage> {
        match self.outbox.lock() {
            Ok(outbox) => outbox.last().cloned(),
            Err(error) => {
                tracing::error!(%error, "memory mail sender lock poisoned");
                None
            }
        }
    }
}

#[async_trait]
impl MailSender for MemoryMailSender {
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        self.outbox
            .lock()
            .map_err(|error| {
                MailDeliveryError::Internal(format!("memory mail sender poisoned: {error}"))
            })?
            .push(message);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// SMTP sender that reads runtime settings immediately before each delivery.
///
/// Built once at startup with [`SmtpMailSender::builder`], which resolves the TLS backend.
pub struct SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    settings_provider: F,
    timeout: Duration,
    tls_backend: Option<TlsBackend>,
}

impl<F> SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    /// Starts a sender that calls `settings_provider` before each delivery, with the default
    /// send timeout ([`DEFAULT_SMTP_SEND_TIMEOUT_SECS`]) and no explicit TLS backend.
    pub fn builder(settings_provider: F) -> SmtpMailSenderBuilder<F> {
        SmtpMailSenderBuilder {
            settings_provider,
            timeout: Duration::from_secs(DEFAULT_SMTP_SEND_TIMEOUT_SECS),
            tls_backend: None,
        }
    }

    /// The TLS backend used when the settings require TLS: the explicit choice, or the only
    /// compiled backend; `None` when no TLS backend is compiled in.
    #[must_use]
    pub const fn tls_backend(&self) -> Option<TlsBackend> {
        self.tls_backend
    }
}

/// Configures an [`SmtpMailSender`]; see [`SmtpMailSender::builder`].
#[must_use]
pub struct SmtpMailSenderBuilder<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    settings_provider: F,
    timeout: Duration,
    tls_backend: Option<TlsBackend>,
}

impl<F> SmtpMailSenderBuilder<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    /// Bounds one SMTP send attempt.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Chooses the TLS backend. Required when both backends are compiled in.
    pub const fn tls_backend(mut self, backend: TlsBackend) -> Self {
        self.tls_backend = Some(backend);
        self
    }

    /// Resolves the TLS backend and builds the sender.
    ///
    /// # Errors
    ///
    /// [`SmtpMailSenderBuildError::TlsBackendNotChosen`] when both TLS backends are compiled in
    /// and [`Self::tls_backend`] was not called, [`SmtpMailSenderBuildError::TlsBackendNotCompiled`]
    /// when the chosen backend is not compiled in.
    pub fn build(self) -> Result<SmtpMailSender<F>, SmtpMailSenderBuildError> {
        Ok(SmtpMailSender {
            tls_backend: resolved_tls_backend(self.tls_backend)?,
            settings_provider: self.settings_provider,
            timeout: self.timeout,
        })
    }
}

/// The explicit choice if compiled in, or the only compiled backend; never a silent pick
/// between two.
fn resolved_tls_backend(
    chosen: Option<TlsBackend>,
) -> Result<Option<TlsBackend>, SmtpMailSenderBuildError> {
    resolve_tls_backend(chosen, COMPILED_TLS_BACKENDS).map_err(|error| match error {
        TlsBackendChoiceError::NotChosen => SmtpMailSenderBuildError::TlsBackendNotChosen,
        TlsBackendChoiceError::NotCompiled { backend } => {
            SmtpMailSenderBuildError::TlsBackendNotCompiled { backend }
        }
    })
}

#[async_trait]
impl<F> MailSender for SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        let settings = (self.settings_provider)();
        validate_runtime_settings(&settings)?;

        let to_address = message.to.address.clone();
        let subject = message.subject.clone();
        tracing::debug!(
            smtp_host = %settings.smtp_host,
            smtp_port = settings.smtp_port,
            encryption_enabled = settings.encryption_enabled,
            to = ?to_address,
            subject = ?subject,
            timeout_secs = self.timeout.as_secs(),
            "mail: preparing runtime SMTP delivery"
        );

        let email = build_lettre_message(message)?;
        let mailer = build_transport(&settings, self.tls_backend)?;
        match timeout(self.timeout, mailer.send(email)).await {
            Ok(Ok(_)) => {
                tracing::debug!(
                    smtp_host = %settings.smtp_host,
                    smtp_port = settings.smtp_port,
                    to = ?to_address,
                    subject = ?subject,
                    timeout_secs = self.timeout.as_secs(),
                    "mail: SMTP delivery completed"
                );
                Ok(())
            }
            Ok(Err(error)) => {
                tracing::debug!(
                    smtp_host = %settings.smtp_host,
                    smtp_port = settings.smtp_port,
                    to = ?to_address,
                    subject = ?subject,
                    error = %error,
                    timeout_secs = self.timeout.as_secs(),
                    "mail: SMTP delivery failed"
                );
                Err(MailDeliveryError::Delivery(error.to_string()))
            }
            Err(_) => {
                tracing::debug!(
                    smtp_host = %settings.smtp_host,
                    smtp_port = settings.smtp_port,
                    to = ?to_address,
                    subject = ?subject,
                    timeout_secs = self.timeout.as_secs(),
                    "mail: SMTP delivery timed out"
                );
                Err(MailDeliveryError::Delivery(format!(
                    "mail delivery timed out after {} seconds",
                    self.timeout.as_secs()
                )))
            }
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Sends a rendered message through a sender using the provided runtime settings for the sender
/// envelope.
///
/// # Errors
///
/// Returns [`MailDeliveryError`] when settings are incomplete, the message is invalid, or delivery fails.
pub async fn send_rendered_with(
    mail_sender: &Arc<dyn MailSender>,
    settings: &MailRuntimeSettings,
    to: MailRecipient,
    rendered: RenderedMail,
) -> MailSendResult<()> {
    let from = MailRecipient {
        address: settings.from_address.clone(),
        display_name: (!settings.from_name.is_empty()).then_some(settings.from_name.clone()),
    };
    tracing::debug!(
        from = ?from.address,
        to = ?to.address,
        subject = ?rendered.subject,
        "mail: dispatching rendered message through configured sender"
    );

    mail_sender
        .send(MailMessage {
            from,
            to,
            subject: rendered.subject,
            text_body: rendered.text_body,
            html_body: rendered.html_body,
        })
        .await
}

fn validate_runtime_settings(settings: &MailRuntimeSettings) -> MailSendResult<()> {
    if !settings.is_configured() {
        return Err(MailDeliveryError::NotConfigured(
            "mail service is not configured".to_string(),
        ));
    }
    if !settings.is_ready_for_delivery() {
        return Err(MailDeliveryError::NotConfigured(
            "mail SMTP username and password must both be set or both be empty".to_string(),
        ));
    }
    Ok(())
}

/// Returns whether SMTP auth credentials should be attached to the transport.
///
/// This must use the same trim semantics as
/// [`MailRuntimeSettings::is_ready_for_delivery`]: a whitespace-only username
/// counts as "no auth" there, so attaching it here would burn outbox retry
/// budget on deliveries that can never authenticate.
fn smtp_auth_enabled(settings: &MailRuntimeSettings) -> bool {
    !settings.smtp_username.trim().is_empty()
}

/// The transport for `settings`: plaintext, or TLS through `backend` (implicit on port 465,
/// required STARTTLS otherwise). Settings that need TLS without a backend fail here, before any
/// connection.
fn build_transport(
    settings: &MailRuntimeSettings,
    backend: Option<TlsBackend>,
) -> MailSendResult<AsyncSmtpTransport<Tokio1Executor>> {
    tracing::debug!(
        smtp_host = %settings.smtp_host,
        smtp_port = settings.smtp_port,
        encryption_enabled = settings.encryption_enabled,
        tls_backend = ?backend,
        auth_enabled = smtp_auth_enabled(settings),
        "mail: building SMTP transport"
    );
    let plaintext = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.smtp_host)
        .port(settings.smtp_port);
    let mut transport = match (settings.encryption_enabled, backend) {
        (false, _) => plaintext,
        (true, None) => return Err(MailDeliveryError::TlsBackendNotCompiled),
        (true, Some(backend)) => with_tls(plaintext, settings, backend)?,
    };

    if smtp_auth_enabled(settings) {
        transport = transport.credentials(Credentials::new(
            settings.smtp_username.clone(),
            settings.smtp_password.clone(),
        ));
    }

    Ok(transport.build())
}

/// `transport` with TLS through `backend`, chosen explicitly: lettre's `relay` and
/// `starttls_relay` would pick rustls silently when both backends are compiled in. A backend this
/// build lacks is refused; [`SmtpMailSenderBuilder::build`] only resolves compiled ones.
#[cfg(any(feature = "rustls", feature = "native-tls"))]
fn with_tls(
    transport: AsyncSmtpTransportBuilder,
    settings: &MailRuntimeSettings,
    backend: TlsBackend,
) -> MailSendResult<AsyncSmtpTransportBuilder> {
    use lettre::transport::smtp::client::{Tls, TlsParameters};

    let domain = settings.smtp_host.clone();
    let parameters = match backend {
        #[cfg(feature = "rustls")]
        TlsBackend::Rustls => TlsParameters::new_rustls(domain),
        #[cfg(feature = "native-tls")]
        TlsBackend::Native => TlsParameters::new_native(domain),
        #[cfg(not(all(feature = "rustls", feature = "native-tls")))]
        _ => return Err(MailDeliveryError::TlsBackendNotCompiled),
    }
    .map_err(|error| MailDeliveryError::Config(error.to_string()))?;
    Ok(transport.tls(if settings.smtp_port == IMPLICIT_TLS_PORT {
        Tls::Wrapper(parameters)
    } else {
        Tls::Required(parameters)
    }))
}

/// No backend is compiled in, so no backend can carry TLS.
#[cfg(not(any(feature = "rustls", feature = "native-tls")))]
fn with_tls(
    _transport: AsyncSmtpTransportBuilder,
    _settings: &MailRuntimeSettings,
    _backend: TlsBackend,
) -> MailSendResult<AsyncSmtpTransportBuilder> {
    Err(MailDeliveryError::TlsBackendNotCompiled)
}

fn build_lettre_message(message: MailMessage) -> MailSendResult<Message> {
    let from = mailbox(message.from)?;
    let to = mailbox(message.to)?;

    Message::builder()
        .from(from)
        .to(to)
        .subject(message.subject)
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(message.text_body))
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .body(message.html_body),
                ),
        )
        .map_err(|error| MailDeliveryError::Config(error.to_string()))
}

fn mailbox(recipient: MailRecipient) -> MailSendResult<Mailbox> {
    let address = recipient
        .address
        .parse::<Address>()
        .map_err(|error| MailDeliveryError::InvalidMessage(error.to_string()))?;
    Ok(Mailbox::new(recipient.display_name, address))
}

#[cfg(test)]
mod tests {
    mod security_regressions;
    use super::{
        MailDeliveryError, MemoryMailSender, SmtpMailSender, TlsBackend, send_rendered_with,
    };
    use crate::{
        DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailMessage, MailRecipient,
        MailRuntimeSettings, MailSender, RenderedMail,
    };

    /// A sender with the first compiled TLS backend chosen (required when both are compiled in).
    fn sender<F>(settings_provider: F) -> SmtpMailSender<F>
    where
        F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
    {
        let compiled: &[TlsBackend] = &[
            #[cfg(feature = "rustls")]
            TlsBackend::Rustls,
            #[cfg(feature = "native-tls")]
            TlsBackend::Native,
        ];
        let builder = SmtpMailSender::builder(settings_provider);
        match compiled.first() {
            Some(&backend) => builder.tls_backend(backend),
            None => builder,
        }
        .build()
        .expect("a sender with a backend chosen")
    }

    fn settings() -> MailRuntimeSettings {
        MailRuntimeSettings {
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: DEFAULT_MAIL_SMTP_PORT,
            smtp_username: String::new(),
            smtp_password: String::new(),
            from_address: "ops@example.com".to_string(),
            from_name: "Aster Ops".to_string(),
            encryption_enabled: DEFAULT_MAIL_SECURITY,
        }
    }

    #[tokio::test]
    async fn memory_sender_captures_messages() {
        let sender = MemoryMailSender::default();
        sender
            .send(MailMessage {
                from: MailRecipient {
                    address: "ops@example.com".to_string(),
                    display_name: None,
                },
                to: MailRecipient {
                    address: "user@example.com".to_string(),
                    display_name: None,
                },
                subject: "Hello".to_string(),
                text_body: "Hello".to_string(),
                html_body: "<p>Hello</p>".to_string(),
            })
            .await
            .unwrap();

        assert_eq!(sender.messages().len(), 1);
        assert_eq!(sender.last_message().unwrap().subject, "Hello");
    }

    #[tokio::test]
    async fn send_rendered_with_uses_runtime_sender_identity() {
        let sender = crate::memory_sender();
        send_rendered_with(
            &sender,
            &settings(),
            MailRecipient {
                address: "user@example.com".to_string(),
                display_name: Some("User".to_string()),
            },
            RenderedMail {
                subject: "Subject".to_string(),
                text_body: "Text".to_string(),
                html_body: "<p>Text</p>".to_string(),
            },
        )
        .await
        .unwrap();

        let message = crate::memory_sender_ref(&sender)
            .and_then(MemoryMailSender::last_message)
            .unwrap();
        assert_eq!(message.from.address, "ops@example.com");
        assert_eq!(message.from.display_name.as_deref(), Some("Aster Ops"));
        assert_eq!(message.to.display_name.as_deref(), Some("User"));
    }

    #[test]
    fn smtp_auth_enabled_matches_readiness_trim_semantics() {
        let mut trimmed = settings();
        // Whitespace-only usernames count as "no auth" in readiness
        // validation (config.rs trims), so transport construction must not
        // attach credentials for them either.
        trimmed.smtp_username = " ".to_string();
        assert!(!super::smtp_auth_enabled(&trimmed));

        trimmed.smtp_username = " mailer ".to_string();
        assert!(super::smtp_auth_enabled(&trimmed));

        trimmed.smtp_username = String::new();
        assert!(!super::smtp_auth_enabled(&trimmed));
    }

    #[tokio::test]
    async fn smtp_sender_rejects_incomplete_settings_before_transport() {
        let sender = sender(|| MailRuntimeSettings {
            smtp_host: String::new(),
            smtp_port: DEFAULT_MAIL_SMTP_PORT,
            smtp_username: String::new(),
            smtp_password: String::new(),
            from_address: "ops@example.com".to_string(),
            from_name: String::new(),
            encryption_enabled: DEFAULT_MAIL_SECURITY,
        });

        let err = sender
            .send(MailMessage {
                from: MailRecipient {
                    address: "ops@example.com".to_string(),
                    display_name: None,
                },
                to: MailRecipient {
                    address: "user@example.com".to_string(),
                    display_name: None,
                },
                subject: "Subject".to_string(),
                text_body: "Text".to_string(),
                html_body: "<p>Text</p>".to_string(),
            })
            .await
            .unwrap_err();

        assert_eq!(
            err,
            MailDeliveryError::NotConfigured("mail service is not configured".to_string())
        );
    }
    #[tokio::test]
    async fn rendered_dispatch_escapes_log_fields_without_changing_the_message() {
        let logs = aster_forge_test::logs::CapturedLogs::default();
        let sender = crate::memory_sender();
        let mut config = settings();
        config.from_address = "sender\nFORGED_SENDER".into();
        let recipient = "recipient\nFORGED_RECIPIENT";
        let subject = "subject\nFORGED_SUBJECT";
        logs.capture_future(send_rendered_with(
            &sender,
            &config,
            MailRecipient {
                address: recipient.into(),
                display_name: None,
            },
            RenderedMail {
                subject: subject.into(),
                text_body: "text".into(),
                html_body: "html".into(),
            },
        ))
        .await
        .unwrap();
        let text = logs.text();
        assert!(
            text.contains("mail: dispatching rendered message"),
            "{text}"
        );
        assert_eq!(text.lines().count(), 1, "{text}");
        for marker in ["FORGED_SENDER", "FORGED_RECIPIENT", "FORGED_SUBJECT"] {
            assert!(text.contains(&format!("\\n{marker}")), "{text}");
        }
        let message = crate::memory_sender_ref(&sender)
            .and_then(MemoryMailSender::last_message)
            .unwrap();
        assert_eq!(message.from.address, config.from_address);
        assert_eq!(message.to.address, recipient);
        assert_eq!(message.subject, subject);
    }

    #[tokio::test]
    async fn invalid_recipient_and_subject_cannot_create_extra_log_records() {
        let logs = aster_forge_test::logs::CapturedLogs::default();
        let sender = sender(settings);
        let result = logs
            .capture_future(sender.send(MailMessage {
                from: MailRecipient {
                    address: "ops@example.com".into(),
                    display_name: None,
                },
                to: MailRecipient {
                    address: "invalid\nFORGED_RECIPIENT".into(),
                    display_name: None,
                },
                subject: "subject\nFORGED_SUBJECT".into(),
                text_body: "text".into(),
                html_body: "html".into(),
            }))
            .await;
        assert!(result.is_err());
        let text = logs.text();
        assert!(text.contains("mail: preparing"), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("\\nFORGED_RECIPIENT"));
        assert!(text.contains("\\nFORGED_SUBJECT"));
    }
}
