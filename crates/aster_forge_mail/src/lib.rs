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
//!   `MailOutboxStore`, a `ForgeStore` built from a `ForgeReady`. Runtime-only
//!   consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set
//!   `migrations()` and the legacy-table import (`legacy`), for the component
//!   that runs the migrations.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): reads of the outbox for
//!   product tests (`MailOutboxStore::find`, `find_latest`) and `SmtpFailure::refused`, the
//!   refusal a test sender returns.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
//!
//! The SMTP TLS backend is chosen at compile time (RFC 0003, #166): one of
//! `rustls-aws-lc-rs` (the default) or `native-tls`, or none, in which case
//! settings that require TLS fail with [`sender::MailDeliveryError::Tls`] before connecting.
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
pub mod config;
pub mod message;
#[cfg(feature = "migrations")]
mod migrations;
pub mod outbox;
mod redacted;
pub mod sender;
#[cfg(feature = "store")]
mod store;
pub mod template;
#[cfg(test)]
mod test_smtp;

/// Stable component name used for mail outbox lifecycle handling.
pub const MAIL_OUTBOX_COMPONENT: &str = "mail_outbox";

#[cfg(feature = "runtime-component")]
pub use component::{MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE, mail_outbox_component};
pub use config::{
    DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MAIL_FROM_NAME_MAX_LEN,
    MAIL_TEMPLATE_MAX_BODY_LEN, MAIL_TEMPLATE_MAX_SUBJECT_LEN, MailConfigError, MailConfigField,
    MailConfigProblem, MailConfigResult, MailRuntimeSettings, normalize_mail_address_config_value,
    normalize_mail_name_config_value, normalize_mail_security_config_value,
    normalize_mail_template_body_config_value, normalize_mail_template_subject_config_value,
    normalize_smtp_host_config_value, normalize_smtp_port_config_value, parse_smtp_port,
};
pub use message::{MailMessage, MailRecipient};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
pub use outbox::{
    DEFAULT_ERROR_MAX_LEN, DEFAULT_MARK_SENT_RETRY_DELAYS_MS, DispatchStats,
    MAIL_OUTBOX_TAKEOVER_MARGIN, MailOutboxClaim, MailOutboxDelivery,
    MailOutboxDeliveryFailureDecision, MailOutboxDispatchConfig, MailOutboxDispatchContext,
    MailOutboxDispatchRow, MailOutboxFieldProblem, MailOutboxMark, MailOutboxRetryPolicy,
    MailOutboxStatus, MailTemplateCode, StoredMailPayload, dispatch_mail_outbox, drain_mail_outbox,
    retry_mark_sent, truncate_error,
};
pub use sender::{
    MailAddressParseError, MailAddressRole, MailDeliveryError, MailMessageBuildError,
    MailSendResult, MailSendTimeout, MailSendTimeoutError, MailSender, MailSettingsProblem,
    MemoryMailSender, SmtpFailure, SmtpFailureKind, SmtpMailSender, memory_sender,
    memory_sender_ref, send_rendered_with, smtp_sender,
};
#[cfg(feature = "store")]
pub use store::{
    DOMAIN, MailOutboxCreate, MailOutboxCreateOutcome, MailOutboxEntry, MailOutboxField,
    MailOutboxStore, MailOutboxStoreError,
};
pub use template::{
    MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateDefinition, MailTemplateRegistrar,
    MailTemplateRegistry, MailTemplateRegistryError, RenderedMail, TemplatePlaceholderSet,
    TemplateVariableGroup, TemplateVariableItem, TemplateVariableSpec, html_to_text,
    render_placeholders, render_template,
};
