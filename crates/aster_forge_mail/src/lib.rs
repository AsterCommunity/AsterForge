//! Shared mail infrastructure helpers for Aster services.
//!
//! This crate intentionally does not own product templates, recipients, audit
//! records, user context, or SMTP configuration keys. It provides the mechanics
//! that recur around mail outbox dispatch: dispatch counters, retry delay
//! selection, error truncation, and best-effort retry when persisting a
//! successful SMTP delivery. It also provides a product-neutral template registry
//! and placeholder rendering helpers for services that own their own template
//! codes and payloads.
//!
//! Features:
//!
//! - `store`: the `aster_forge_mail_outbox` table, owned by this crate (RFC 0001):
//!   `MailOutboxStore`, a `ForgeStore` built from a `ForgeReady`, and `MailOutboxWake`, the
//!   transaction effect that wakes the dispatcher when an enqueue commits. Runtime-only
//!   consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set
//!   `migrations()` and the legacy-table import (`legacy`), for the component
//!   that runs the migrations.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): reads of the outbox for
//!   product tests (`MailOutboxStore::find`, `find_latest`), `SmtpFailure::refused`, the
//!   refusal a test sender returns, and `testing::MemoryMailSender`, an in-memory sender.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
//!
//! The SMTP TLS backend is chosen at compile time (RFC 0003, #166): one of
//! `rustls-aws-lc-rs` (the default) or `native-tls`, or none, in which case
//! settings that require TLS fail with [`MailDeliveryError::Tls`] before connecting.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

// One SMTP TLS backend per crate (#166): lettre would otherwise pick between them silently.
#[cfg(all(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
compile_error!(
    "aster_forge_mail: features `rustls-aws-lc-rs` and `native-tls` choose this crate's SMTP TLS \
     backend and are mutually exclusive; enable exactly one (or none), and find the edge that \
     enabled the other with `cargo tree -e features -i aster_forge_mail`"
);

#[cfg(feature = "runtime-component")]
mod component;
mod config;
mod message;
mod outbox;
mod redacted;
mod sender;
mod template;
#[cfg(test)]
mod test_smtp;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;

/// Stable component name used for mail outbox lifecycle handling.
pub const MAIL_OUTBOX_COMPONENT: &str = "mail_outbox";

#[cfg(feature = "runtime-component")]
pub use component::{MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE, MailOutboxComponent};
pub use config::{
    DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MAIL_FROM_NAME_MAX_LEN,
    MAIL_TEMPLATE_MAX_BODY_LEN, MAIL_TEMPLATE_MAX_SUBJECT_LEN, MailConfigError, MailConfigField,
    MailConfigProblem, MailFromAddress, MailFromName, MailRuntimeSettings, MailSecurity,
    MailTemplateBody, MailTemplateSubject, SmtpHost, SmtpPort, SmtpPortBounds,
};
pub use message::{MailMessage, MailRecipient};
#[cfg(feature = "runtime-component")]
pub use outbox::MailOutboxDelivery;
#[cfg(feature = "migrations")]
pub use outbox::migrations::{legacy, migrations};
#[cfg(feature = "store")]
pub use outbox::store::{
    DOMAIN, MAIL_OUTBOX_PAYLOAD_MAX_BYTES, MailOutboxCreate, MailOutboxCreateOutcome,
    MailOutboxDraft, MailOutboxEntry, MailOutboxField, MailOutboxStore, MailOutboxStoreError,
    MailOutboxWake, MailSupersede, mail_idempotency_key,
};
// The retention cleanup the upkeep runs; tests pass their own budget.
#[cfg(feature = "test-support")]
pub use outbox::store::retention::MailOutboxRetention;
// The dispatcher: it runs only as its component, so it exists with `runtime-component` (#605).
#[cfg(feature = "runtime-component")]
pub use outbox::store::{
    DEFAULT_MAIL_OUTBOX_CONCURRENCY, DEFAULT_MAIL_OUTBOX_IDLE_MAX_INTERVAL,
    DEFAULT_MAIL_OUTBOX_POLL_INTERVAL, MailOutboxClaimed, MailOutboxConsumer, MailOutboxHandler,
};
pub use outbox::{MailOutboxFieldProblem, MailOutboxStatus, MailTemplateCode, StoredMailPayload};
// The dispatcher's configuration, context and outcomes: with the dispatcher (#605 review).
#[cfg(feature = "runtime-component")]
pub use outbox::{
    DEFAULT_ERROR_MAX_LEN, DEFAULT_MARK_SENT_RETRY_DELAYS_MS, DispatchStats,
    MAIL_OUTBOX_TAKEOVER_MARGIN, MailOutboxDispatchConfig, MailOutboxDispatchConfigError,
    MailOutboxDispatchContext, MailOutboxDispatchRow, MailOutboxRetryPolicy,
    MailOutboxRetryPolicyError, retry_delay_secs,
};
pub use sender::{
    MailAddressParseError, MailAddressRole, MailDeliveryError, MailMessageBuildError,
    MailSendResult, MailSendTimeout, MailSendTimeoutError, MailSender, MailSettingsProblem,
    SmtpFailure, SmtpFailureKind, SmtpMailSender, send_rendered_with, smtp_sender,
};
pub use template::{
    MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateCatalogError,
    MailTemplateDefinition, MailTemplateRegistrar, RenderedMail, TemplatePlaceholderSet,
    TemplateVariableGroup, TemplateVariableItem, TemplateVariableSpec, html_to_text,
    render_placeholders, render_template,
};
