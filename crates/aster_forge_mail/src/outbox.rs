//! Product-neutral mail outbox dispatch helpers.
//!
//! The outbox table lives here too: its store (`store`, feature `store`) and its Forge migrations
//! (`migrations`, feature `migrations`).

use std::fmt;
#[cfg(feature = "runtime-component")]
use std::time::Duration;

#[cfg(feature = "runtime-component")]
use aster_forge_utils::idempotency_key::IdempotencyKey;

#[cfg(feature = "store")]
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

#[cfg(feature = "runtime-component")]
use crate::MailSendTimeout;

// The dispatcher exists with `runtime-component`: without its runner nothing could run it.
#[cfg(feature = "runtime-component")]
mod delivery;
#[cfg(feature = "runtime-component")]
mod dispatch;
#[cfg(feature = "migrations")]
pub(super) mod migrations;
#[cfg(feature = "runtime-component")]
mod retry;
#[cfg(feature = "store")]
pub(super) mod store;
mod template_code;

#[cfg(feature = "runtime-component")]
pub use delivery::MailOutboxDelivery;
#[cfg(feature = "runtime-component")]
pub(crate) use dispatch::{dispatch_mail_outbox, drain_mail_outbox, log_summary, process_claim};
#[cfg(feature = "runtime-component")]
pub(crate) use retry::MailOutboxDeliveryFailureDecision;
#[cfg(feature = "runtime-component")]
pub use retry::{
    DEFAULT_ERROR_MAX_LEN, MailOutboxRetryPolicy, MailOutboxRetryPolicyError, retry_delay_secs,
};
pub use template_code::MailTemplateCode;

/// Default retry delays for persisting "sent" after successful delivery.
///
/// The first attempt is immediate. Later attempts provide a short best-effort
/// window for transient database failures after SMTP has already accepted the
/// message.
#[cfg(feature = "runtime-component")]
pub const DEFAULT_MARK_SENT_RETRY_DELAYS_MS: &[u64] = &[0, 100, 500, 2_000, 5_000];

/// The longest total of a dispatch config's `mark_sent` retry delays, in milliseconds: five
/// minutes. The delays sum into the takeover window, so an unbounded total would stretch how
/// long a row stays claimed after a process crashes mid-send.
#[cfg(feature = "runtime-component")]
const MAX_MARK_SENT_RETRY_DELAY_TOTAL_MS: u64 = 300_000;

/// Why a mail outbox value was refused: a [`MailTemplateCode`] that [`MailTemplateCode::parse`]
/// rejects, or a request field of `MailOutboxStore` (`MailOutboxStoreError::InvalidEntry`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailOutboxFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than its limit: the column's for a template code (64 bytes), the
    /// store's own cap for the payload (`MAIL_OUTBOX_PAYLOAD_MAX_BYTES`, feature `store`; below
    /// what its large text column holds).
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value does not start with a lowercase ASCII letter (template codes).
    InvalidStart,
    /// The value contains a byte other than a lowercase ASCII letter, a digit or `_` (template
    /// codes).
    InvalidCharacter,
    /// The value is not an email address `aster_forge_validation::NormalizedEmail` accepts (the
    /// recipient of a mail that supersedes, whose key is the normalized address, #149).
    NotAnEmailAddress,
}

impl fmt::Display for MailOutboxFieldProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::InvalidStart => formatter.write_str("must start with a lowercase ASCII letter"),
            Self::InvalidCharacter => formatter.write_str("may contain only a-z, 0-9 and '_'"),
            Self::NotAnEmailAddress => formatter.write_str("must be an email address"),
        }
    }
}

impl std::error::Error for MailOutboxFieldProblem {}

/// Raw JSON payload stored in `mail_outbox.payload_json`.
///
/// `Debug` shows only its length: the payload holds the template variables, which can be
/// one-time codes and links.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "store", derive(DeriveValueType))]
pub struct StoredMailPayload(pub String);

impl fmt::Debug for StoredMailPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "StoredMailPayload(<redacted, {} bytes>)",
            self.0.len()
        )
    }
}

impl StoredMailPayload {
    /// Payload value persisted after terminal delivery, so sensitive template
    /// variables do not remain in the outbox row.
    pub const CLEARED_JSON: &str = "{}";

    /// Creates the cleared payload marker.
    #[must_use]
    pub fn cleared() -> Self {
        Self(Self::CLEARED_JSON.to_string())
    }
}

impl AsRef<str> for StoredMailPayload {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for StoredMailPayload {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<StoredMailPayload> for String {
    fn from(value: StoredMailPayload) -> Self {
        value.0
    }
}

/// Persistent mail outbox row status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "store", derive(EnumIter, DeriveActiveEnum))]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[cfg_attr(
    feature = "store",
    sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")
)]
#[serde(rename_all = "snake_case")]
pub enum MailOutboxStatus {
    /// Row is waiting for first delivery attempt.
    #[cfg_attr(feature = "store", sea_orm(string_value = "pending"))]
    Pending,
    /// Row is claimed by a dispatcher.
    #[cfg_attr(feature = "store", sea_orm(string_value = "processing"))]
    Processing,
    /// Row is waiting for another delivery attempt.
    #[cfg_attr(feature = "store", sea_orm(string_value = "retry"))]
    Retry,
    /// Row was delivered and marked sent.
    #[cfg_attr(feature = "store", sea_orm(string_value = "sent"))]
    Sent,
    /// Row exhausted retry policy.
    #[cfg_attr(feature = "store", sea_orm(string_value = "failed"))]
    Failed,
    /// A later mail of the same purpose to the same recipient replaced the row before it was
    /// sent (#149): never claimed, its payload cleared.
    #[cfg_attr(feature = "store", sea_orm(string_value = "superseded"))]
    Superseded,
}

impl MailOutboxStatus {
    /// Returns whether the status is terminal.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Sent | Self::Failed | Self::Superseded)
    }
}

/// Aggregate counters returned by an outbox dispatch or drain pass.
#[cfg(feature = "runtime-component")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStats {
    /// Rows claimed for processing.
    pub claimed: usize,
    /// Rows delivered and marked sent.
    pub sent: usize,
    /// Rows scheduled for retry.
    pub retried: usize,
    /// Rows permanently failed.
    pub failed: usize,
    /// Rows whose sent, retry or failed mark wrote nothing (the row no longer carried the claim's
    /// fence): usually
    /// another dispatcher took the row over, but a `mark_sent` retry after a commit whose result
    /// was lost counts here too. Not a count of takeovers or of failed deliveries.
    pub claims_lost: usize,
}

#[cfg(feature = "runtime-component")]
impl DispatchStats {
    /// Adds another counter set into this one.
    pub fn merge(&mut self, other: Self) {
        self.claimed = self.claimed.saturating_add(other.claimed);
        self.sent = self.sent.saturating_add(other.sent);
        self.retried = self.retried.saturating_add(other.retried);
        self.failed = self.failed.saturating_add(other.failed);
        self.claims_lost = self.claims_lost.saturating_add(other.claims_lost);
    }

    /// Returns whether the dispatch pass did any visible work.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.claimed == 0
            && self.sent == 0
            && self.retried == 0
            && self.failed == 0
            && self.claims_lost == 0
    }
}

/// A row a dispatcher claimed, and the fence its outcome must match.
///
/// The claim step returns it. The delivery and the [`MailOutboxDispatchContext`] are built from
/// `row`, never from the listed snapshot, and every sent, retry and failed mark of this claim
/// (each `mark_sent` retry included) receives `fence`.
#[cfg(feature = "runtime-component")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MailOutboxClaim<R, F> {
    /// The row as the claim left it.
    pub(crate) row: R,
    /// What identifies this claim: a mark applies only while the row still carries it.
    pub(crate) fence: F,
    /// The claim's deadline (`claim_stale_at`): another dispatcher may take the row over from
    /// then on. The dispatcher recomputes the window left from it right before the send and
    /// releases the claim unsent when the rest cannot cover a send and its marks
    /// ([`MailOutboxDispatchConfig::send_budget`]).
    pub(crate) deadline: chrono::DateTime<chrono::Utc>,
}

/// What a fenced sent, retry or failed mark did.
#[cfg(feature = "runtime-component")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum MailOutboxMark {
    /// The row still carried the claim's fence and now has the new state.
    Applied,
    /// The row no longer carries the claim's fence, so nothing was written: another dispatcher
    /// took the row over after this claim went stale, or an earlier attempt of the same mark
    /// committed although its result was lost. The row's current state stands.
    ClaimLost,
}

#[cfg(feature = "runtime-component")]
impl MailOutboxMark {
    /// The mark as a static `snake_case` string, for the `outcome` log field.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::ClaimLost => "claim_lost",
        }
    }
}

/// Lightweight row metadata captured before a dispatcher consumes the concrete row.
///
/// Dispatch callbacks often need stable audit/log fields after the delivery callback has consumed
/// the database row. Keeping those fields in this small context avoids cloning the full row, which
/// may contain a large template payload or delivery error.
#[cfg(feature = "runtime-component")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxDispatchContext {
    /// Stable row id.
    pub id: i64,
    /// Current delivery attempt count stored on the row before this dispatch attempt.
    pub attempt_count: i32,
    /// Stable product template code used for logs and audits.
    pub template_code: String,
    /// Recipient address, for audits. The dispatcher never logs it: an address is personal
    /// data.
    pub to_address: String,
    /// Optional recipient display name used for audit records.
    pub to_name: Option<String>,
    /// The idempotency key the row was created with: the correlation between the request that
    /// enqueued the mail and the mail's own audit entries (#158). A product derives the key from
    /// its request-side audit entry (for example `password-reset:<audit entry id>`), so recording
    /// it on the "mail sent" and "delivery failed" entries links them back; the outbox stores no
    /// IP, user agent or actor. Every attempt of the row carries the same key, and a mail that
    /// supersedes another (#149) has its own.
    pub idempotency_key: IdempotencyKey,
}

#[cfg(feature = "runtime-component")]
impl MailOutboxDispatchContext {
    /// Returns the attempt count after the current delivery attempt.
    #[must_use]
    pub const fn delivery_attempt_count(&self) -> i32 {
        self.attempt_count.saturating_add(1)
    }
}

/// Minimal row metadata needed by the shared outbox dispatcher.
///
/// Product crates keep their concrete database model and implement this trait on it so Forge can
/// log and apply retry policy without knowing `SeaORM` entities or product-specific columns.
#[cfg(feature = "runtime-component")]
pub trait MailOutboxDispatchRow {
    /// Stable row id.
    fn id(&self) -> i64;

    /// Current delivery attempt count stored on the row before this dispatch attempt.
    fn attempt_count(&self) -> i32;

    /// Stable product template code used for logs and audits.
    fn template_code(&self) -> &str;

    /// Recipient address, for the delivery and audits. The dispatcher never logs it.
    fn to_address(&self) -> &str;

    /// Optional recipient display name used for audit records.
    fn to_name(&self) -> Option<&str> {
        None
    }

    /// The idempotency key the row was created with. Every delivery of the row carries it, so
    /// every delivery has the same `Message-ID` ([`crate::MailMessage::message_id`]).
    fn idempotency_key(&self) -> &IdempotencyKey;

    /// Captures the small metadata set that remains useful after the concrete row is consumed.
    fn dispatch_context(&self) -> MailOutboxDispatchContext {
        MailOutboxDispatchContext {
            id: self.id(),
            attempt_count: self.attempt_count(),
            template_code: self.template_code().to_string(),
            to_address: self.to_address().to_string(),
            to_name: self.to_name().map(str::to_string),
            idempotency_key: self.idempotency_key().clone(),
        }
    }
}

/// What the takeover window adds to a claim's own time budget (the send timeout and the
/// `mark_sent` retry delays): the duration of the claim, mark and listing statements themselves,
/// and clock skew between dispatcher nodes, whose clocks write and compare
/// `processing_started_at`.
#[cfg(feature = "runtime-component")]
pub const MAIL_OUTBOX_TAKEOVER_MARGIN: Duration = Duration::from_mins(1);

/// Half of [`MAIL_OUTBOX_TAKEOVER_MARGIN`], a whole number of seconds.
#[cfg(feature = "runtime-component")]
const HALF_TAKEOVER_MARGIN: Duration =
    Duration::from_secs(MAIL_OUTBOX_TAKEOVER_MARGIN.as_secs() / 2);

/// Why [`MailOutboxDispatchConfig::new`] or
/// [`MailOutboxDispatchConfig::mark_sent_retry_delays_ms`] refused a dispatch config.
#[cfg(feature = "runtime-component")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MailOutboxDispatchConfigError {
    /// The batch size is zero: every pass would list no rows, so no mail is ever delivered or
    /// drained.
    #[error("the mail outbox dispatch batch size must be at least one row")]
    ZeroBatchSize,
    /// The drain round cap is zero: a shutdown drain would send nothing.
    #[error("the mail outbox drain must run at least one round")]
    ZeroDrainRounds,
    /// The `mark_sent` retry delays sum past the cap: the takeover window (which includes their
    /// sum) would grow past five minutes, delaying recovery of a row whose dispatcher crashed
    /// after claiming it.
    #[error("the mail outbox mark_sent retry delays may total at most {max_ms} ms")]
    MarkSentRetriesTooLong {
        /// The longest accepted total, in milliseconds.
        max_ms: u64,
    },
}

/// Configuration for the shared mail outbox dispatcher.
///
/// It configures no time value of its own. The sender's send timeout
/// ([`MailSender::send_timeout`](crate::MailSender::send_timeout)) bounds each delivery, and the window after which another
/// dispatcher may take over a processing row ([`Self::processing_stale`]) is derived from it, so
/// a takeover only ever happens after the first dispatcher has given up on the row.
///
/// Its bounds are validated at construction: a zero batch size or drain round cap would silently
/// starve every delivery or drain, and an unbounded `mark_sent` retry total would stretch the
/// takeover window. Those fields are private so an invalid value cannot be written afterwards;
/// build the config once at startup so a refused value stops startup.
#[cfg(feature = "runtime-component")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxDispatchConfig {
    /// Maximum rows loaded in one dispatch pass.
    batch_size: u64,
    /// Maximum dispatch rounds during a drain pass.
    drain_max_rounds: usize,
    /// Delivery retry policy. Public because its own constructor validates it; the other fields
    /// are private so an invalid value cannot be written after construction.
    pub retry_policy: MailOutboxRetryPolicy,
    /// Retry delays for marking a row as sent after delivery success. Their sum is part of
    /// [`Self::processing_stale`] and is capped by
    /// [`Self::mark_sent_retry_delays_ms`].
    mark_sent_retry_delays_ms: &'static [u64],
}

#[cfg(feature = "runtime-component")]
impl MailOutboxDispatchConfig {
    /// Creates a dispatch config with the default `mark_sent` retry delays
    /// ([`DEFAULT_MARK_SENT_RETRY_DELAYS_MS`]).
    ///
    /// # Errors
    ///
    /// [`MailOutboxDispatchConfigError::ZeroBatchSize`] for `batch_size == 0` and
    /// [`MailOutboxDispatchConfigError::ZeroDrainRounds`] for `drain_max_rounds == 0`.
    pub const fn new(
        batch_size: u64,
        drain_max_rounds: usize,
        retry_policy: MailOutboxRetryPolicy,
    ) -> Result<Self, MailOutboxDispatchConfigError> {
        if batch_size == 0 {
            return Err(MailOutboxDispatchConfigError::ZeroBatchSize);
        }
        if drain_max_rounds == 0 {
            return Err(MailOutboxDispatchConfigError::ZeroDrainRounds);
        }
        Ok(Self {
            batch_size,
            drain_max_rounds,
            retry_policy,
            mark_sent_retry_delays_ms: DEFAULT_MARK_SENT_RETRY_DELAYS_MS,
        })
    }

    /// Replaces the default `mark_sent` retry delays with `delays_ms`; their total may be at
    /// most five minutes. An empty slice still makes one immediate `mark_sent` attempt.
    ///
    /// # Errors
    ///
    /// [`MailOutboxDispatchConfigError::MarkSentRetriesTooLong`] when the delays total more than
    /// `max_ms` (saturating, so values that would overflow are refused too).
    pub fn mark_sent_retry_delays_ms(
        mut self,
        delays_ms: &'static [u64],
    ) -> Result<Self, MailOutboxDispatchConfigError> {
        let total = delays_ms
            .iter()
            .fold(0_u64, |sum, delay| sum.saturating_add(*delay));
        if total > MAX_MARK_SENT_RETRY_DELAY_TOTAL_MS {
            return Err(MailOutboxDispatchConfigError::MarkSentRetriesTooLong {
                max_ms: MAX_MARK_SENT_RETRY_DELAY_TOTAL_MS,
            });
        }
        self.mark_sent_retry_delays_ms = delays_ms;
        Ok(self)
    }

    /// How long a row stays claimed before another dispatcher may take it over, for a dispatch
    /// through a sender with `send_timeout`: the send timeout, plus the `mark_sent` retry delays,
    /// plus [`MAIL_OUTBOX_TAKEOVER_MARGIN`].
    ///
    /// Each claim records its deadline from its own dispatcher's window, so by then that
    /// dispatcher has either finished with the row (marked it, or given up after the last
    /// `mark_sent` retry) or abandoned the delivery, and a takeover never races a delivery still
    /// in progress. Delivery stays at least once all the same: the SMTP server may accept a
    /// message whose local send then fails or times out (RFC 5321 §4.5.3.2.6), and a dispatcher
    /// may crash or lose its `mark_sent` after the acceptance; the retry or takeover sends the
    /// mail again. The stable `Message-ID` lets clients that collapse duplicates by it show one
    /// message, which does not make every duplicate harmless.
    #[must_use]
    pub fn processing_stale(&self, send_timeout: MailSendTimeout) -> Duration {
        self.send_budget(send_timeout)
            .saturating_add(HALF_TAKEOVER_MARGIN)
    }

    /// What a claim must have left of its window for its delivery to start: the send timeout,
    /// the `mark_sent` retry delays and half of [`MAIL_OUTBOX_TAKEOVER_MARGIN`] for clock skew
    /// between dispatcher nodes. The other half covers the claim's own statements: a claim
    /// delayed past it (a batch claimed ahead of its send, a pooled connection, a lock wait) is
    /// released unsent rather than raced by a takeover.
    #[must_use]
    pub(crate) fn send_budget(&self, send_timeout: MailSendTimeout) -> Duration {
        let mark_sent: u64 = self
            .mark_sent_retry_delays_ms
            .iter()
            .fold(0, |sum, delay| sum.saturating_add(*delay));
        send_timeout
            .get()
            .saturating_add(Duration::from_millis(mark_sent))
            .saturating_add(HALF_TAKEOVER_MARGIN)
    }
}

// The dispatcher's tests drive the engine, which exists with `runtime-component`.
#[cfg(all(test, feature = "runtime-component"))]
mod tests;
