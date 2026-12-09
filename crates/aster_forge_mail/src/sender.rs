//! Product-neutral mail sender implementations.
//!
//! This module owns the repeated mechanics for in-memory test delivery and SMTP delivery through
//! `lettre`. Product crates still decide how runtime settings are read, how delivery errors map to
//! their API error model, which test email copy they send, and how deliveries are audited.

use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use async_trait::async_trait;
use lettre::message::{Mailbox, MultiPart, SinglePart, header::ContentType};
use lettre::transport::smtp::AsyncSmtpTransportBuilder;
use lettre::transport::smtp::authentication::Credentials;
#[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
use lettre::transport::smtp::client::{Tls, TlsParameters, TlsParametersBuilder};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use tokio::time::timeout;

use crate::{MailMessage, MailRecipient, MailRuntimeSettings, RenderedMail};

mod error;

pub use error::{
    MailAddressParseError, MailAddressRole, MailDeliveryError, MailMessageBuildError,
    MailSettingsProblem, SmtpFailure, SmtpFailureKind,
};

/// The longest one delivery through a [`MailSender`] may run ([`MailSender::send_timeout`]).
///
/// Validated at construction: greater than zero and at most [`Self::MAX`]. Build it once at
/// startup, so a refused value stops the startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MailSendTimeout(Duration);

impl MailSendTimeout {
    /// The longest send timeout [`Self::new`] accepts: one hour.
    pub const MAX: Self = Self(Duration::from_hours(1));

    /// The default send timeout: 15 seconds.
    pub const DEFAULT: Self = Self(Duration::from_secs(15));

    /// Validates a send timeout.
    ///
    /// # Errors
    ///
    /// [`MailSendTimeoutError::Zero`] when `timeout` is zero, and
    /// [`MailSendTimeoutError::TooLong`] when it is longer than [`Self::MAX`].
    pub const fn new(timeout: Duration) -> Result<Self, MailSendTimeoutError> {
        if timeout.is_zero() {
            return Err(MailSendTimeoutError::Zero);
        }
        if timeout.as_nanos() > Self::MAX.0.as_nanos() {
            return Err(MailSendTimeoutError::TooLong {
                max_secs: Self::MAX.0.as_secs(),
            });
        }
        Ok(Self(timeout))
    }

    /// The timeout.
    #[must_use]
    pub const fn get(self) -> Duration {
        self.0
    }
}

/// Why [`MailSendTimeout::new`] refused a send timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MailSendTimeoutError {
    /// The send timeout is zero: every delivery would be abandoned.
    #[error("the mail send timeout must be greater than zero")]
    Zero,
    /// The send timeout is longer than [`MailSendTimeout::MAX`].
    #[error("the mail send timeout must be at most {max_secs} seconds")]
    TooLong {
        /// The maximum in seconds.
        max_secs: u64,
    },
}

/// Result type returned by shared mail senders.
pub type MailSendResult<T> = std::result::Result<T, MailDeliveryError>;

/// Product-neutral mail sender trait.
///
/// Forge's senders are [`SmtpMailSender`] and [`MemoryMailSender`]. Only Forge's SMTP sender
/// produces [`MailDeliveryError::Smtp`], [`MailDeliveryError::InvalidAddress`] and
/// [`MailDeliveryError::Message`] (their payloads have no public constructor). A test fake
/// standing in for a server returns
/// `Smtp(SmtpFailure::refused(code).expect("a 4yz or 5yz code"))` (feature `test-support`).
/// Another production sender can return
/// [`MailDeliveryError::NotConfigured`] and [`MailDeliveryError::TimedOut`], both retried by the
/// outbox; it has no way to report a permanent refusal yet, which needs a Forge variant once
/// such a sender exists.
#[async_trait]
pub trait MailSender: Send + Sync {
    /// Sends a fully rendered message.
    async fn send(&self, message: MailMessage) -> MailSendResult<()>;

    /// The longest one delivery through this sender may run; the outbox dispatcher abandons a
    /// delivery after it and derives its takeover window from it
    /// ([`crate::MailOutboxDispatchConfig::processing_stale`]).
    fn send_timeout(&self) -> MailSendTimeout;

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

/// Creates an SMTP sender backed by a runtime settings provider, whose sends are abandoned after
/// `timeout`.
pub fn smtp_sender<F>(settings_provider: F, timeout: MailSendTimeout) -> Arc<dyn MailSender>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    Arc::new(SmtpMailSender::new(settings_provider, timeout))
}

/// In-memory sender that stores sent messages. Its send timeout is [`MailSendTimeout::DEFAULT`].
#[derive(Default)]
pub struct MemoryMailSender {
    outbox: Mutex<Vec<MailMessage>>,
}

impl MemoryMailSender {
    /// Returns all messages captured by this sender.
    pub fn messages(&self) -> Vec<MailMessage> {
        let Ok(outbox) = self.outbox.lock() else {
            aster_forge_logging::error!("memory mail sender lock poisoned");
            return Vec::new();
        };
        outbox.clone()
    }

    /// Returns the last captured message.
    pub fn last_message(&self) -> Option<MailMessage> {
        let Ok(outbox) = self.outbox.lock() else {
            aster_forge_logging::error!("memory mail sender lock poisoned");
            return None;
        };
        outbox.last().cloned()
    }
}

#[async_trait]
impl MailSender for MemoryMailSender {
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        // Nothing panics while the lock is held, so a poisoned list is still consistent.
        self.outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message);
        Ok(())
    }

    fn send_timeout(&self) -> MailSendTimeout {
        MailSendTimeout::DEFAULT
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// SMTP sender that reads runtime settings immediately before each delivery.
pub struct SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    settings_provider: F,
    timeout: MailSendTimeout,
}

impl<F> SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    /// Creates an SMTP sender whose sends are abandoned after `timeout`
    /// ([`MailSendTimeout::DEFAULT`] unless the product configures one).
    pub const fn new(settings_provider: F, timeout: MailSendTimeout) -> Self {
        Self {
            settings_provider,
            timeout,
        }
    }
}

#[async_trait]
impl<F> MailSender for SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        let settings = (self.settings_provider)();
        validate_runtime_settings(&settings)?;

        let timeout_ms = duration_to_u64_millis_saturating(self.timeout.get());
        aster_forge_logging::trace!(
            endpoint_host = %settings.smtp_host,
            smtp_port = settings.smtp_port.get::<u16>(),
            encryption_enabled = settings.encryption_enabled,
            timeout_ms,
            "mail: preparing runtime SMTP delivery"
        );

        let email = build_lettre_message(message)?;
        let mailer = build_transport(&settings)?;
        match timeout(self.timeout.get(), mailer.send(email)).await {
            Ok(Ok(_)) => {
                aster_forge_logging::debug!(
                    endpoint_host = %settings.smtp_host,
                    smtp_port = settings.smtp_port.get::<u16>(),
                    "mail: SMTP delivery completed"
                );
                Ok(())
            }
            Ok(Err(error)) => {
                let failure = SmtpFailure::new(&error);
                aster_forge_logging::debug!(
                    endpoint_host = %settings.smtp_host,
                    smtp_port = settings.smtp_port.get::<u16>(),
                    error = &failure as &dyn std::error::Error,
                    "mail: SMTP delivery failed"
                );
                Err(MailDeliveryError::Smtp(failure))
            }
            Err(_) => {
                aster_forge_logging::debug!(
                    endpoint_host = %settings.smtp_host,
                    smtp_port = settings.smtp_port.get::<u16>(),
                    timeout_ms,
                    "mail: SMTP delivery timed out"
                );
                Err(MailDeliveryError::TimedOut {
                    timeout: self.timeout,
                })
            }
        }
    }

    fn send_timeout(&self) -> MailSendTimeout {
        self.timeout
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Sends a rendered message directly through a sender, using the provided runtime settings for
/// the sender envelope. The message carries no idempotency key and therefore no `Message-ID` of
/// its own; an outbox delivery sends through [`crate::MailOutboxDelivery::send`] instead.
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
    send_rendered(mail_sender, settings, to, rendered, None).await
}

/// Builds the message from `settings`' sender identity and `rendered`, and sends it: the one
/// place both a direct send (no key) and an outbox delivery (the row's key) assemble a message.
pub(crate) async fn send_rendered(
    mail_sender: &Arc<dyn MailSender>,
    settings: &MailRuntimeSettings,
    to: MailRecipient,
    rendered: RenderedMail,
    idempotency_key: Option<IdempotencyKey>,
) -> MailSendResult<()> {
    let from = MailRecipient {
        address: settings.from_address.clone(),
        display_name: (!settings.from_name.is_empty()).then_some(settings.from_name.clone()),
    };
    aster_forge_logging::trace!("mail: dispatching rendered message through configured sender");

    mail_sender
        .send(MailMessage {
            from,
            to,
            subject: rendered.subject,
            text_body: rendered.text_body,
            html_body: rendered.html_body,
            idempotency_key,
        })
        .await
}

fn validate_runtime_settings(settings: &MailRuntimeSettings) -> MailSendResult<()> {
    if !settings.is_configured() {
        return Err(MailDeliveryError::NotConfigured(
            MailSettingsProblem::Missing,
        ));
    }
    if !settings.is_ready_for_delivery() {
        return Err(MailDeliveryError::NotConfigured(
            MailSettingsProblem::PartialCredentials,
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

fn build_transport(
    settings: &MailRuntimeSettings,
) -> MailSendResult<AsyncSmtpTransport<Tokio1Executor>> {
    aster_forge_logging::trace!(
        endpoint_host = %settings.smtp_host,
        smtp_port = settings.smtp_port.get::<u16>(),
        encryption_enabled = settings.encryption_enabled,
        auth_enabled = smtp_auth_enabled(settings),
        "mail: building SMTP transport"
    );
    // Never lettre's `relay` / `starttls_relay`: they let lettre pick among the backends it was
    // built with. The crate's one backend builds the TLS parameters explicitly.
    let mut transport =
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.smtp_host)
            .port(settings.smtp_port.get());
    if settings.encryption_enabled {
        transport = with_tls(transport, settings)?;
    }

    if smtp_auth_enabled(settings) {
        transport = transport.credentials(Credentials::new(
            settings.smtp_username.clone(),
            settings.smtp_password.clone(),
        ));
    }

    Ok(transport.build())
}

/// Implicit TLS on port 465, STARTTLS (required, never optional) on any other port.
#[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
fn with_tls(
    transport: AsyncSmtpTransportBuilder,
    settings: &MailRuntimeSettings,
) -> MailSendResult<AsyncSmtpTransportBuilder> {
    let parameters = tls_parameters(&settings.smtp_host)
        .map_err(|error| MailDeliveryError::Smtp(SmtpFailure::new(&error)))?;
    Ok(transport.tls(if settings.smtp_port.get::<u16>() == 465 {
        Tls::Wrapper(parameters)
    } else {
        Tls::Required(parameters)
    }))
}

/// Settings that require TLS in a build without a backend fail before any connection.
#[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "native-tls")))]
fn with_tls(
    _transport: AsyncSmtpTransportBuilder,
    _settings: &MailRuntimeSettings,
) -> MailSendResult<AsyncSmtpTransportBuilder> {
    Err(MailDeliveryError::Tls(aster_forge_tls::TlsNotCompiled {
        krate: "aster_forge_mail",
        what: "SMTP encryption (`encryption_enabled`)",
    }))
}

/// The TLS parameters of every encrypted connection, before they are built: certificate and
/// hostname verification on, and under rustls the webpki root store by name, the store lettre's
/// `rustls-tls` used before (#166). Naming it needs lettre's `webpki-roots`, and another crate's
/// lettre root feature (`rustls-native-certs`) can't switch it.
#[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
fn tls_parameters_builder(host: &str) -> TlsParametersBuilder {
    let builder = TlsParameters::builder(host.to_owned());
    #[cfg(feature = "rustls-aws-lc-rs")]
    let builder =
        builder.certificate_store(lettre::transport::smtp::client::CertificateStore::WebpkiRoots);
    builder
}

/// The crate's one compiled backend, named explicitly. lettre's rustls uses the provider its
/// feature selected (`aws-lc-rs`), or an application-installed default; Forge installs none.
#[cfg(feature = "rustls-aws-lc-rs")]
fn tls_parameters(host: &str) -> Result<TlsParameters, lettre::transport::smtp::Error> {
    tls_parameters_builder(host).build_rustls()
}

#[cfg(feature = "native-tls")]
fn tls_parameters(host: &str) -> Result<TlsParameters, lettre::transport::smtp::Error> {
    tls_parameters_builder(host).build_native()
}

fn build_lettre_message(message: MailMessage) -> MailSendResult<Message> {
    let message_id = message.message_id();
    let from = mailbox(message.from, MailAddressRole::Sender)?;
    let to = mailbox(message.to, MailAddressRole::Recipient)?;

    let builder = Message::builder().from(from).to(to);
    // Without a key no `Message-ID` is set and the relay adds its own, as before.
    let builder = match message_id {
        Some(id) => builder.message_id(Some(id)),
        None => builder,
    };
    builder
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
        .map_err(|error| MailDeliveryError::Message(MailMessageBuildError::new(error)))
}

fn mailbox(recipient: MailRecipient, role: MailAddressRole) -> MailSendResult<Mailbox> {
    let address = recipient.address.parse::<Address>().map_err(|error| {
        MailDeliveryError::InvalidAddress {
            role,
            source: MailAddressParseError::new(error),
        }
    })?;
    Ok(Mailbox::new(recipient.display_name, address))
}

#[cfg(test)]
mod tests {
    mod message_id;
    mod security_regressions;
    mod send_timeout;
    mod smtp_failures;
    #[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
    mod starttls_injection;
    #[cfg(feature = "rustls-aws-lc-rs")]
    mod tls_handshake;
    use super::{
        MailDeliveryError, MailSendTimeout, MemoryMailSender, SmtpMailSender, send_rendered_with,
    };
    use crate::{
        DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailMessage, MailRecipient,
        MailRuntimeSettings, MailSender, RenderedMail,
    };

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
                idempotency_key: None,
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
        assert_eq!(
            message.idempotency_key, None,
            "a direct send carries no outbox key"
        );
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
        let sender = SmtpMailSender::new(
            || MailRuntimeSettings {
                smtp_host: String::new(),
                smtp_port: DEFAULT_MAIL_SMTP_PORT,
                smtp_username: String::new(),
                smtp_password: String::new(),
                from_address: "ops@example.com".to_string(),
                from_name: String::new(),
                encryption_enabled: DEFAULT_MAIL_SECURITY,
            },
            MailSendTimeout::DEFAULT,
        );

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
                idempotency_key: None,
            })
            .await
            .unwrap_err();

        assert!(
            matches!(
                err,
                MailDeliveryError::NotConfigured(super::MailSettingsProblem::Missing)
            ),
            "{err:?}"
        );
    }
    #[tokio::test]
    async fn rendered_dispatch_escapes_log_fields_without_changing_the_message() {
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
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
        // The sender, recipient and subject are personal data and are not logged at all (#295).
        for marker in ["FORGED_SENDER", "FORGED_RECIPIENT", "FORGED_SUBJECT"] {
            assert!(!text.contains(marker), "{text}");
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
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let sender = SmtpMailSender::new(settings, MailSendTimeout::DEFAULT);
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
                idempotency_key: None,
            }))
            .await;
        assert!(result.is_err());
        let text = logs.text();
        assert!(text.contains("mail: preparing"), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        // The recipient and subject are not logged at all (#295).
        assert!(!text.contains("FORGED_RECIPIENT"), "{text}");
        assert!(!text.contains("FORGED_SUBJECT"), "{text}");
    }
}
