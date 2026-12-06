//! Product-neutral mail outbox dispatch helpers.

use std::borrow::Cow;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aster_forge_utils::idempotency_key::IdempotencyKey;

#[cfg(feature = "store")]
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::{
    MailDeliveryError, MailRecipient, MailRuntimeSettings, MailSendTimeout, MailSender,
    RenderedMail,
};

/// Default maximum stored delivery error length.
pub const DEFAULT_ERROR_MAX_LEN: usize = 1024;

/// Default retry delays for persisting "sent" after successful delivery.
///
/// The first attempt is immediate. Later attempts provide a short best-effort
/// window for transient database failures after SMTP has already accepted the
/// message.
pub const DEFAULT_MARK_SENT_RETRY_DELAYS_MS: &[u64] = &[0, 100, 500, 2_000, 5_000];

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
        // A timestamp rule: `validate_template_code` never returns it.
        MailOutboxFieldProblem::Timestamp(_) => "a mail template code is invalid",
    }
}

/// Checks every template code rule, the length first so no work depends on an unbounded input.
const fn validate_template_code(bytes: &[u8]) -> Result<(), MailOutboxFieldProblem> {
    if bytes.is_empty() {
        return Err(MailOutboxFieldProblem::Empty);
    }
    if bytes.len() > MailTemplateCode::MAX_BYTES {
        return Err(MailOutboxFieldProblem::TooLong {
            max_bytes: MailTemplateCode::MAX_BYTES,
        });
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err(MailOutboxFieldProblem::InvalidStart);
    }
    let mut index = 1;
    while index < bytes.len() {
        if !matches!(bytes[index], b'a'..=b'z' | b'0'..=b'9' | b'_') {
            return Err(MailOutboxFieldProblem::InvalidCharacter);
        }
        index += 1;
    }
    Ok(())
}

/// Why a mail outbox value was refused: a [`MailTemplateCode`] that [`MailTemplateCode::parse`]
/// rejects, or a request field of `MailOutboxStore` (`MailOutboxStoreError::InvalidEntry`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MailOutboxFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than the column holds.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value does not start with a lowercase ASCII letter (template codes).
    InvalidStart,
    /// The value contains a byte other than a lowercase ASCII letter, a digit or `_` (template
    /// codes).
    InvalidCharacter,
    /// The timestamp is one no backend stores the same way, per the shared check
    /// ([`aster_forge_utils::time::storable`]): inside a leap second, or outside the years
    /// 1000 to 9999 (request timestamps).
    Timestamp(aster_forge_utils::time::TimestampProblem),
}

impl fmt::Display for MailOutboxFieldProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::InvalidStart => formatter.write_str("must start with a lowercase ASCII letter"),
            Self::InvalidCharacter => formatter.write_str("may contain only a-z, 0-9 and '_'"),
            Self::Timestamp(problem) => fmt::Display::fmt(problem, formatter),
        }
    }
}

impl std::error::Error for MailOutboxFieldProblem {}

/// Raw JSON payload stored in `mail_outbox.payload_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "store", derive(DeriveValueType))]
pub struct StoredMailPayload(pub String);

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
}

impl MailOutboxStatus {
    /// Returns whether the status is terminal.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Sent | Self::Failed)
    }
}

/// Aggregate counters returned by an outbox dispatch or drain pass.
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
    /// Rows whose sent, retry or failed mark returned [`MailOutboxMark::ClaimLost`]: usually
    /// another dispatcher took the row over, but a `mark_sent` retry after a commit whose result
    /// was lost counts here too. Not a count of takeovers or of failed deliveries.
    pub claims_lost: usize,
}

impl DispatchStats {
    /// Adds another counter set into this one.
    pub fn merge(&mut self, other: Self) {
        self.claimed += other.claimed;
        self.sent += other.sent;
        self.retried += other.retried;
        self.failed += other.failed;
        self.claims_lost += other.claims_lost;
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
/// The claim callback of [`dispatch_mail_outbox`] returns it. The delivery callback and the
/// [`MailOutboxDispatchContext`] are built from `row`, never from the listed snapshot, and every
/// sent, retry and failed mark of this claim (each `mark_sent` retry included) receives `fence`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxClaim<R, F> {
    /// The row as the claim left it.
    pub row: R,
    /// What identifies this claim: a mark applies only while the row still carries it.
    pub fence: F,
    /// How much of the claim's takeover window is left, read from the clock after the claim
    /// took effect: the claim's deadline minus that reading, zero once it passed. The dispatcher
    /// starts `deliver` only when this covers the whole send timeout; otherwise it releases the
    /// claim without sending (a retry mark due at once, with the attempt count unchanged), since
    /// another dispatcher could take the row over while this one still sends.
    pub window_left: Duration,
}

/// What a fenced sent, retry or failed mark did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum MailOutboxMark {
    /// The row still carried the claim's fence and now has the new state.
    Applied,
    /// The row no longer carries the claim's fence, so nothing was written: another dispatcher
    /// took the row over after this claim went stale, or an earlier attempt of the same mark
    /// committed although its result was lost. The row's current state stands.
    ClaimLost,
}

/// Lightweight row metadata captured before a dispatcher consumes the concrete row.
///
/// Dispatch callbacks often need stable audit/log fields after the delivery callback has consumed
/// the database row. Keeping those fields in this small context avoids cloning the full row, which
/// may contain a large template payload or delivery error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxDispatchContext {
    /// Stable row id.
    pub id: i64,
    /// Current delivery attempt count stored on the row before this dispatch attempt.
    pub attempt_count: i32,
    /// Stable product template code used for logs and audits.
    pub template_code: String,
    /// Recipient address used for logs and audits.
    pub to_address: String,
    /// Optional recipient display name used for audit records.
    pub to_name: Option<String>,
}

impl MailOutboxDispatchContext {
    /// Returns the attempt count after the current delivery attempt.
    #[must_use]
    pub const fn delivery_attempt_count(&self) -> i32 {
        self.attempt_count + 1
    }
}

/// Minimal row metadata needed by the shared outbox dispatcher.
///
/// Product crates keep their concrete database model and implement this trait on it so Forge can
/// log and apply retry policy without knowing `SeaORM` entities or product-specific columns.
pub trait MailOutboxDispatchRow {
    /// Stable row id.
    fn id(&self) -> i64;

    /// Current delivery attempt count stored on the row before this dispatch attempt.
    fn attempt_count(&self) -> i32;

    /// Stable product template code used for logs and audits.
    fn template_code(&self) -> &str;

    /// Recipient address used for logs and audits.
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
        }
    }
}

/// One claimed row handed to the `deliver` callback of [`dispatch_mail_outbox`] (and
/// `MailOutboxStore::dispatch_due`): the row, and the only way to send it.
///
/// [`Self::send`] sends the rendered mail to the row's recipient through the dispatch's sender,
/// carrying the row's idempotency key, and records the send in this delivery's slot. The
/// dispatcher creates a fresh slot for every claim and keeps the only other handle to it, so the
/// slot is the claim's identity; nothing outside the crate can name, copy or fill it except this
/// delivery's `send`. That record is the only thing that makes the attempt a success: the
/// dispatcher reads its own slot after `deliver` ends, however `deliver` ends, and in the same
/// step closes it (a pass cancelled while `deliver` runs closes it too). Nothing a `deliver` returns or keeps can stand in for it. Once the slot is
/// closed, the delivery can no longer start a send: a delivery kept past its claim (stashed for
/// a later row, or moved into a spawned task that outlives the send timeout) is refused with
/// [`MailDeliveryError::ClaimEnded`] and sends nothing, so it can neither duplicate a row that
/// is already due again nor fill another claim's slot. A send that started before the claim
/// ended cannot be recalled: when it completes after the dispatcher gave up, its mail went out
/// although the attempt was counted as failed, and the retry sends it again (delivery stays at
/// least once). A `deliver` that returns `Ok(())` without sending this delivery is a
/// failed attempt, so no row is marked sent unless its own mail went out, and every message of an
/// outbox row has the row's `Message-ID` ([`crate::MailMessage::message_id`], stable while the
/// sender address is unchanged). Once the send succeeded, the attempt counts as sent even when
/// `deliver` then returns an error or runs past the send timeout: work after the send never makes
/// the dispatcher schedule a retry that sends the mail again.
///
/// Only the dispatcher creates a delivery:
///
/// ```compile_fail,E0624
/// fn forge<R: aster_forge_mail::MailOutboxDispatchRow>(
///     row: R,
///     sender: std::sync::Arc<dyn aster_forge_mail::MailSender>,
/// ) -> aster_forge_mail::MailOutboxDelivery<R> {
///     aster_forge_mail::MailOutboxDelivery::new(row, sender, Default::default())
/// }
/// ```
///
/// and a delivery cannot be copied, so it is sent at most once:
///
/// ```compile_fail,E0599
/// fn copy<R>(
///     delivery: aster_forge_mail::MailOutboxDelivery<R>,
/// ) -> [aster_forge_mail::MailOutboxDelivery<R>; 2] {
///     let copy = delivery.clone();
///     [delivery, copy]
/// }
/// ```
pub struct MailOutboxDelivery<R> {
    row: R,
    to: MailRecipient,
    idempotency_key: IdempotencyKey,
    sender: Arc<dyn MailSender>,
    /// This claim's slot, filled with the subject by a successful [`Self::send`]: the one record
    /// that this row's mail went out. The dispatcher holds the only other handle and closes it
    /// after `deliver` ends, however it ends (the future may be dropped at the timeout).
    slot: ClaimSlot,
}

/// One claim's record of its send, shared by the dispatcher and the claim's delivery.
#[derive(Clone, Debug, Default)]
struct ClaimSlot(Arc<Mutex<SlotState>>);

#[derive(Debug, Default)]
enum SlotState {
    /// The claim is in progress and its mail has not been sent.
    #[default]
    Open,
    /// The claim's mail went out with this subject.
    Sent(String),
    /// The dispatcher ended the claim: no send may start any more.
    Closed,
}

impl ClaimSlot {
    fn state(&self) -> std::sync::MutexGuard<'_, SlotState> {
        // Nothing panics while the lock is held, so a poisoned state is still consistent.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a send may start: only while the claim is open.
    fn ensure_open(&self) -> Result<(), MailDeliveryError> {
        match *self.state() {
            SlotState::Closed => Err(MailDeliveryError::ClaimEnded),
            SlotState::Open | SlotState::Sent(_) => Ok(()),
        }
    }

    /// Records a completed send. A send that completes after the claim was closed is no longer
    /// this claim's outcome: the dispatcher already decided it.
    fn record_sent(&self, subject: String) -> bool {
        let mut state = self.state();
        match *state {
            SlotState::Open => {
                *state = SlotState::Sent(subject);
                true
            }
            SlotState::Sent(_) | SlotState::Closed => false,
        }
    }

    /// Closes the slot and returns the subject of the claim's send, if it went out.
    fn close(&self) -> Option<String> {
        match std::mem::replace(&mut *self.state(), SlotState::Closed) {
            SlotState::Sent(subject) => Some(subject),
            SlotState::Open | SlotState::Closed => None,
        }
    }
}

/// The dispatcher's handle on a claim's slot. The claim ends when the dispatcher reads it
/// ([`Self::end`]), and also when the handle is dropped unread: a dispatch pass cancelled (or
/// unwinding) while `deliver` runs still closes the slot, so a delivery `deliver` moved elsewhere
/// cannot send after the pass is gone.
struct ClaimEnd(ClaimSlot);

impl ClaimEnd {
    /// Ends the claim: closes the slot and returns the subject of its send, if it went out.
    fn end(&self) -> Option<String> {
        self.0.close()
    }
}

impl Drop for ClaimEnd {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl<R: MailOutboxDispatchRow> MailOutboxDelivery<R> {
    /// The delivery of `row` through `sender`, reporting a successful send into `slot`, the
    /// claim's fresh slot.
    fn new(row: R, sender: Arc<dyn MailSender>, slot: ClaimSlot) -> Self {
        let to = MailRecipient {
            address: row.to_address().to_owned(),
            display_name: row.to_name().map(str::to_owned),
        };
        let idempotency_key = row.idempotency_key().clone();
        Self {
            row,
            to,
            idempotency_key,
            sender,
            slot,
        }
    }
}

impl<R> MailOutboxDelivery<R> {
    /// The claimed row, to render the mail from.
    #[must_use]
    pub const fn row(&self) -> &R {
        &self.row
    }

    /// The same delivery over another representation of the row (the store's model as the
    /// entry `dispatch_due` hands out).
    #[cfg(feature = "store")]
    pub(crate) fn map<S>(self, convert: impl FnOnce(R) -> S) -> MailOutboxDelivery<S> {
        MailOutboxDelivery {
            row: convert(self.row),
            to: self.to,
            idempotency_key: self.idempotency_key,
            sender: self.sender,
            slot: self.slot,
        }
    }

    /// Sends `rendered` to the row's recipient, from `settings`' sender address and name (as
    /// [`crate::send_rendered_with`] builds it), with the row's idempotency key, and records the
    /// send for the dispatcher, which then counts the attempt as sent and passes `rendered`'s
    /// subject to `on_sent`.
    ///
    /// # Errors
    ///
    /// [`MailDeliveryError::ClaimEnded`], without sending, when the dispatcher already ended
    /// this delivery's claim; otherwise the sender's [`MailDeliveryError`] when settings are
    /// incomplete, the message is invalid, or delivery fails.
    pub async fn send(
        self,
        settings: &MailRuntimeSettings,
        rendered: RenderedMail,
    ) -> Result<(), MailDeliveryError> {
        self.slot.ensure_open()?;
        let subject = rendered.subject.clone();
        crate::sender::send_rendered(
            &self.sender,
            settings,
            self.to,
            rendered,
            Some(self.idempotency_key),
        )
        .await?;
        if !self.slot.record_sent(subject) {
            tracing::warn!(
                "mail outbox send completed after its claim ended; the mail went out, and the \
                 attempt stays counted as failed, so a retry may send it again"
            );
        }
        Ok(())
    }
}

impl<R: fmt::Debug> fmt::Debug for MailOutboxDelivery<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MailOutboxDelivery")
            .field("row", &self.row)
            .field("to", &self.to)
            .field("idempotency_key", &self.idempotency_key)
            .finish_non_exhaustive()
    }
}

/// The error of an attempt whose `deliver` returned `Ok(())` without sending its delivery.
const UNSENT_DELIVERY_ERROR: &str = "mail outbox delivery returned without sending the mail";

/// What the takeover window adds to a claim's own time budget (the send timeout and the
/// `mark_sent` retry delays): the duration of the claim, mark and listing statements themselves,
/// and clock skew between dispatcher nodes, whose clocks write and compare
/// `processing_started_at`.
pub const MAIL_OUTBOX_TAKEOVER_MARGIN: Duration = Duration::from_mins(1);

/// Configuration for the shared mail outbox dispatcher.
///
/// It configures no time value of its own. The sender's send timeout
/// ([`MailSender::send_timeout`]) bounds each delivery, and the window after which another
/// dispatcher may take over a processing row ([`Self::processing_stale`]) is derived from it, so
/// a takeover only ever happens after the first dispatcher has given up on the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxDispatchConfig {
    /// Maximum rows loaded in one dispatch pass.
    pub batch_size: u64,
    /// Maximum dispatch rounds during a drain pass.
    pub drain_max_rounds: usize,
    /// Delivery retry policy.
    pub retry_policy: MailOutboxRetryPolicy,
    /// Retry delays for marking a row as sent after delivery success. Their sum is part of
    /// [`Self::processing_stale`].
    pub mark_sent_retry_delays_ms: &'static [u64],
}

impl MailOutboxDispatchConfig {
    /// Creates a dispatch config with the default `mark_sent` retry delays
    /// ([`DEFAULT_MARK_SENT_RETRY_DELAYS_MS`]).
    #[must_use]
    pub const fn new(
        batch_size: u64,
        drain_max_rounds: usize,
        retry_policy: MailOutboxRetryPolicy,
    ) -> Self {
        Self {
            batch_size,
            drain_max_rounds,
            retry_policy,
            mark_sent_retry_delays_ms: DEFAULT_MARK_SENT_RETRY_DELAYS_MS,
        }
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
        let mark_sent: u64 = self
            .mark_sent_retry_delays_ms
            .iter()
            .fold(0, |sum, delay| sum.saturating_add(*delay));
        send_timeout
            .get()
            .saturating_add(Duration::from_millis(mark_sent))
            .saturating_add(MAIL_OUTBOX_TAKEOVER_MARGIN)
    }
}

/// Retry and truncation policy for an outbox dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxRetryPolicy {
    /// Maximum number of delivery attempts before permanent failure.
    pub max_attempts: i32,
    /// Maximum stored error string length, counted in Unicode scalar values.
    pub max_error_len: usize,
}

/// Decision returned after a mail delivery attempt fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailOutboxDeliveryFailureDecision {
    /// The row exhausted delivery attempts and should be moved to a terminal failure state.
    PermanentFailure {
        /// Attempt count that should be persisted on the outbox row.
        attempt_count: i32,
        /// Truncated delivery error safe for storage.
        error_message: String,
    },
    /// The row should be scheduled for another delivery attempt.
    Retry {
        /// Attempt count that should be persisted on the outbox row.
        attempt_count: i32,
        /// Delay before the next delivery attempt, in seconds.
        retry_delay_secs: i64,
        /// Truncated delivery error safe for storage.
        error_message: String,
    },
}

impl MailOutboxRetryPolicy {
    /// Creates a retry policy.
    #[must_use]
    pub const fn new(max_attempts: i32, max_error_len: usize) -> Self {
        Self {
            max_attempts,
            max_error_len,
        }
    }

    /// Returns whether `attempt_count` should permanently fail.
    #[must_use]
    pub const fn should_permanently_fail(&self, attempt_count: i32) -> bool {
        attempt_count >= self.max_attempts
    }

    /// Returns the delay before the next delivery retry.
    #[must_use]
    pub const fn retry_delay_secs(&self, attempt_count: i32) -> i64 {
        retry_delay_secs(attempt_count)
    }

    /// Truncates a delivery error according to this policy.
    #[must_use]
    pub fn truncate_error(&self, error: &str) -> String {
        truncate_error(error, self.max_error_len)
    }

    /// Classifies a failed delivery attempt.
    ///
    /// `attempt_count` should be the post-delivery attempt count that the
    /// product crate will persist on the outbox row.
    pub fn delivery_failure_decision(
        &self,
        attempt_count: i32,
        error: impl AsRef<str>,
    ) -> MailOutboxDeliveryFailureDecision {
        let error_message = self.truncate_error(error.as_ref());
        if self.should_permanently_fail(attempt_count) {
            MailOutboxDeliveryFailureDecision::PermanentFailure {
                attempt_count,
                error_message,
            }
        } else {
            MailOutboxDeliveryFailureDecision::Retry {
                attempt_count,
                retry_delay_secs: self.retry_delay_secs(attempt_count),
                error_message,
            }
        }
    }
}

/// Returns the default mail delivery retry delay for an attempt count.
#[must_use]
pub const fn retry_delay_secs(attempt_count: i32) -> i64 {
    match attempt_count {
        1 => 5,
        2 => 15,
        3 => 60,
        4 => 300,
        5 => 900,
        _ => 1800,
    }
}

/// Truncates an error string without splitting UTF-8 code points.
#[must_use]
pub fn truncate_error(error: &str, max_len: usize) -> String {
    error.chars().take(max_len).collect()
}

/// Runs one mail outbox dispatch pass using product-provided persistence callbacks.
///
/// Forge owns the control flow and retry classification. Product crates own time calculation,
/// repository calls, template rendering, mail auditing, and error types.
///
/// `sender` is the sender every delivery of the pass sends through, and the owner of its time
/// budget. `list_claimable` receives the batch size and returns the rows that are due, and the
/// processing rows whose claim deadline has passed. Each `deliver` runs under `sender`'s send
/// timeout ([`MailSender::send_timeout`]): a delivery that runs longer is abandoned (its future
/// dropped) and handled as a failed attempt with the error
/// `mail delivery timed out after <n> ms`, so a dispatcher is done with a row before its own claim
/// deadline.
///
/// `deliver` receives the claimed row as a [`MailOutboxDelivery`], renders the mail and sends it
/// with [`MailOutboxDelivery::send`]. Whether that delivery's `send` succeeded is the only basis
/// of success: every message of the row carries the row's idempotency key and stable
/// `Message-ID`. Once `send` succeeded the attempt counts as sent, even if `deliver` then fails
/// or times out; a `deliver` that returns `Ok(())` without sending is a failed attempt with the
/// error `mail outbox delivery returned without sending the mail`.
///
/// The persistence callbacks form a fenced state machine:
///
/// - `try_claim` receives a listed row and this dispatcher's takeover window,
///   [`MailOutboxDispatchConfig::processing_stale`] for `sender`'s send timeout. It claims the row
///   only if the row is still claimable and unchanged since it was listed, and records the claim's
///   deadline: the claim time plus the window. Another dispatcher may take the row over only once
///   that deadline has passed, so the claimant's own window decides, never the taker's. It returns
///   the claimed row and the claim's fence ([`MailOutboxClaim`]), or `None` when another
///   dispatcher got there first. Delivery and the [`MailOutboxDispatchContext`] use the claimed
///   row.
/// - `mark_sent` (through [`retry_mark_sent`], every retry with the same fence), `mark_retry` and
///   `mark_failed` receive the fence and write only while the row still carries it. A row taken
///   over by another dispatcher returns [`MailOutboxMark::ClaimLost`]: this pass counts it in
///   [`DispatchStats::claims_lost`] and calls no outcome hook.
///
/// # Errors
///
/// Returns the product callback error when listing, claiming, delivery, or outcome persistence fails.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "The dispatcher keeps claim, delivery, outcome persistence, retry, and audit callbacks in one fenced dispatch transaction."
)]
pub async fn dispatch_mail_outbox<
    R,
    F,
    E,
    List,
    ListFut,
    Claim,
    ClaimFut,
    Deliver,
    DeliverFut,
    MarkSent,
    MarkSentFut,
    MarkRetry,
    MarkRetryFut,
    MarkFailed,
    MarkFailedFut,
    OnSent,
    OnSentFut,
    OnFailed,
    OnFailedFut,
>(
    config: &MailOutboxDispatchConfig,
    sender: &Arc<dyn MailSender>,
    mut list_claimable: List,
    mut try_claim: Claim,
    mut deliver: Deliver,
    mut mark_sent: MarkSent,
    mut mark_retry: MarkRetry,
    mut mark_failed: MarkFailed,
    mut on_sent: OnSent,
    mut on_failed: OnFailed,
) -> Result<DispatchStats, E>
where
    R: MailOutboxDispatchRow,
    F: Clone,
    E: std::fmt::Display,
    List: FnMut(u64) -> ListFut,
    ListFut: Future<Output = Result<Vec<R>, E>>,
    Claim: FnMut(R, Duration) -> ClaimFut,
    ClaimFut: Future<Output = Result<Option<MailOutboxClaim<R, F>>, E>>,
    Deliver: FnMut(MailOutboxDelivery<R>) -> DeliverFut,
    DeliverFut: Future<Output = Result<(), E>>,
    MarkSent: FnMut(F, usize) -> MarkSentFut,
    MarkSentFut: Future<Output = Result<MailOutboxMark, E>>,
    MarkRetry: FnMut(F, i32, i64, String) -> MarkRetryFut,
    MarkRetryFut: Future<Output = Result<MailOutboxMark, E>>,
    MarkFailed: FnMut(F, i32, String) -> MarkFailedFut,
    MarkFailedFut: Future<Output = Result<MailOutboxMark, E>>,
    OnSent: FnMut(MailOutboxDispatchContext, i32, String) -> OnSentFut,
    OnSentFut: Future<Output = ()>,
    OnFailed: FnMut(MailOutboxDispatchContext, i32, String) -> OnFailedFut,
    OnFailedFut: Future<Output = ()>,
{
    let send_timeout = sender.send_timeout();
    let processing_stale = config.processing_stale(send_timeout);
    let rows = list_claimable(config.batch_size).await?;
    let mut stats = DispatchStats::default();
    tracing::debug!(
        batch_size = config.batch_size,
        due_count = rows.len(),
        stale_secs = processing_stale.as_secs(),
        "dispatching due mail outbox rows"
    );

    for listed in rows {
        let listed_id = listed.id();
        let Some(MailOutboxClaim {
            row,
            fence,
            window_left,
        }) = try_claim(listed, processing_stale).await?
        else {
            tracing::debug!(
                mail_outbox_id = listed_id,
                "mail outbox claim skipped because the row was claimed or changed since it was listed"
            );
            continue;
        };
        let context = row.dispatch_context();

        stats.claimed += 1;
        tracing::debug!(
            mail_outbox_id = context.id,
            template_code = ?context.template_code,
            attempt_count = context.attempt_count,
            "claimed mail outbox row"
        );

        if window_left < send_timeout.get() {
            // Another dispatcher may take the row over before a send started now could end.
            let attempt_count = context.attempt_count;
            let error_message = config.retry_policy.truncate_error(&format!(
                "mail outbox claim released unsent: {} ms of its takeover window were left, \
                 less than the {} ms send timeout",
                window_left.as_millis(),
                send_timeout.get().as_millis()
            ));
            tracing::warn!(
                mail_outbox_id = context.id,
                template_code = ?context.template_code,
                window_left_ms = window_left.as_millis(),
                send_timeout_ms = send_timeout.get().as_millis(),
                "mail outbox claim released unsent: its takeover window cannot cover the send timeout"
            );
            match mark_retry(fence, attempt_count, 0, error_message).await? {
                MailOutboxMark::Applied => stats.retried += 1,
                MailOutboxMark::ClaimLost => stats.claims_lost += 1,
            }
            continue;
        }

        // A fresh slot for this claim; the delivery holds the only other handle.
        let slot = ClaimSlot::default();
        let claim_end = ClaimEnd(slot.clone());
        let delivery = MailOutboxDelivery::new(row, Arc::clone(sender), slot);
        let outcome = tokio::time::timeout(send_timeout.get(), deliver(delivery)).await;
        // This claim's own send record decides, and closing it ends the claim for every handle
        // of the delivery: what `deliver` returned cannot make a row sent whose mail did not go
        // out, or a retry of one whose mail did, and a delivery kept past this point sends
        // nothing.
        let delivery = match (claim_end.end(), outcome) {
            (Some(subject), Ok(Ok(()))) => Ok(subject),
            (Some(subject), failed) => {
                tracing::warn!(
                    mail_outbox_id = context.id,
                    template_code = ?context.template_code,
                    timed_out = failed.is_err(),
                    "mail outbox delivery failed after its send succeeded; counting it as sent"
                );
                Ok(subject)
            }
            (None, Ok(Ok(()))) => Err(UNSENT_DELIVERY_ERROR.to_owned()),
            (None, Ok(Err(error))) => Err(error.to_string()),
            (None, Err(_elapsed)) => Err(format!(
                "mail delivery timed out after {} ms",
                send_timeout.get().as_millis()
            )),
        };
        match delivery {
            Ok(subject) => {
                tracing::debug!(
                    mail_outbox_id = context.id,
                    template_code = ?context.template_code,
                    "mail outbox delivery succeeded"
                );
                match retry_mark_sent(
                    context.id,
                    config.mark_sent_retry_delays_ms,
                    |_id, attempt| mark_sent(fence.clone(), attempt),
                )
                .await
                {
                    Ok(MailOutboxMark::Applied) => {
                        stats.sent += 1;
                        let attempt_count = context.delivery_attempt_count();
                        on_sent(context, attempt_count, subject).await;
                    }
                    Ok(MailOutboxMark::ClaimLost) => {
                        stats.claims_lost += 1;
                        tracing::warn!(
                            mail_outbox_id = context.id,
                            template_code = ?context.template_code,
                            to = ?context.to_address,
                            "mail delivered, but the claim was lost before mark_sent; the row's current state stands"
                        );
                    }
                    Err(error) => {
                        tracing::error!(
                            mail_outbox_id = context.id,
                            template_code = ?context.template_code,
                            to = ?context.to_address,
                            stale_secs = processing_stale.as_secs(),
                            error = ?error.to_string(),
                            "CRITICAL: mail delivery succeeded but mark_sent failed after all retries; \
                             row remains Processing and may be re-claimed, causing duplicate delivery"
                        );
                    }
                }
            }
            Err(error) => {
                let attempt_count = context.delivery_attempt_count();
                match config
                    .retry_policy
                    .delivery_failure_decision(attempt_count, error)
                {
                    MailOutboxDeliveryFailureDecision::PermanentFailure {
                        attempt_count,
                        error_message,
                    } => match mark_failed(fence, attempt_count, error_message.clone()).await? {
                        MailOutboxMark::Applied => {
                            stats.failed += 1;
                            on_failed(context.clone(), attempt_count, error_message.clone()).await;
                            tracing::warn!(
                                mail_outbox_id = context.id,
                                template_code = ?context.template_code,
                                to = ?context.to_address,
                                attempt_count,
                                error = ?error_message,
                                "mail outbox delivery permanently failed"
                            );
                        }
                        MailOutboxMark::ClaimLost => {
                            stats.claims_lost += 1;
                            tracing::warn!(
                                mail_outbox_id = context.id,
                                template_code = ?context.template_code,
                                to = ?context.to_address,
                                attempt_count,
                                error = ?error_message,
                                "mail outbox delivery failed, but the claim was lost before mark_failed; the row's current state stands"
                            );
                        }
                    },
                    MailOutboxDeliveryFailureDecision::Retry {
                        attempt_count,
                        retry_delay_secs,
                        error_message,
                    } => match mark_retry(
                        fence,
                        attempt_count,
                        retry_delay_secs,
                        error_message.clone(),
                    )
                    .await?
                    {
                        MailOutboxMark::Applied => {
                            stats.retried += 1;
                            tracing::warn!(
                                mail_outbox_id = context.id,
                                template_code = ?context.template_code,
                                to = ?context.to_address,
                                attempt_count,
                                retry_delay_secs,
                                error = ?error_message,
                                "mail outbox delivery failed; scheduled retry"
                            );
                        }
                        MailOutboxMark::ClaimLost => {
                            stats.claims_lost += 1;
                            tracing::warn!(
                                mail_outbox_id = context.id,
                                template_code = ?context.template_code,
                                to = ?context.to_address,
                                attempt_count,
                                error = ?error_message,
                                "mail outbox delivery failed, but the claim was lost before mark_retry; the row's current state stands"
                            );
                        }
                    },
                }
            }
        }
    }

    tracing::debug!(
        claimed = stats.claimed,
        sent = stats.sent,
        retried = stats.retried,
        failed = stats.failed,
        claims_lost = stats.claims_lost,
        "finished dispatching due mail outbox rows"
    );
    Ok(stats)
}

/// Runs mail outbox dispatch passes until no rows are claimed or the configured drain limit is hit.
///
/// # Errors
///
/// Returns the dispatcher error from a drain round that does not complete successfully.
pub async fn drain_mail_outbox<E, Dispatch, DispatchFut>(
    config: &MailOutboxDispatchConfig,
    mut dispatch: Dispatch,
) -> Result<DispatchStats, E>
where
    E: std::fmt::Display,
    Dispatch: FnMut() -> DispatchFut,
    DispatchFut: Future<Output = Result<DispatchStats, E>>,
{
    let mut total = DispatchStats::default();
    tracing::debug!("draining mail outbox");

    for _ in 0..config.drain_max_rounds {
        let stats = dispatch().await?;
        let claimed = stats.claimed;
        total.merge(stats);
        if claimed == 0 {
            tracing::debug!("mail outbox drain finished because no rows were claimed");
            break;
        }
    }

    tracing::debug!(
        claimed = total.claimed,
        sent = total.sent,
        retried = total.retried,
        failed = total.failed,
        "mail outbox drain completed"
    );
    Ok(total)
}

/// Retries a product-provided `mark_sent` operation after SMTP success.
///
/// This helper exists to narrow the duplicate-delivery window where SMTP has
/// accepted a message but the database row still says `Processing`. The caller
/// provides the actual persistence function so repositories, transactions,
/// timestamps, and product errors stay in the product crate. Each retry must be
/// fenced on the same claim as the first attempt ([`dispatch_mail_outbox`] passes
/// the claim's fence to every call); a mark that finds the claim lost returns
/// [`MailOutboxMark::ClaimLost`], which ends the retries.
///
/// # Errors
///
/// Returns the final persistence error after every configured mark-sent retry fails.
pub async fn retry_mark_sent<F, Fut, E>(
    id: i64,
    retry_delays_ms: &[u64],
    mut mark_sent: F,
) -> Result<MailOutboxMark, E>
where
    F: FnMut(i64, usize) -> Fut,
    Fut: Future<Output = Result<MailOutboxMark, E>>,
    E: std::fmt::Display,
{
    let mut last_err = None;
    for (index, delay_ms) in retry_delays_ms.iter().enumerate() {
        if *delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }

        let attempt = index + 1;
        match mark_sent(id, attempt).await {
            Ok(mark) => {
                tracing::debug!(
                    mail_outbox_id = id,
                    attempt,
                    ?mark,
                    "marked mail outbox row as sent"
                );
                return Ok(mark);
            }
            Err(error) => {
                tracing::warn!(
                    mail_outbox_id = id,
                    attempt,
                    "mark_sent failed, will retry: {error}"
                );
                last_err = Some(error);
            }
        }
    }

    match last_err {
        Some(error) => Err(error),
        None => mark_sent(id, retry_delays_ms.len() + 1).await,
    }
}

#[cfg(test)]
mod tests {
    mod send_timeout;
    mod unsent_delivery;

    use super::{
        DEFAULT_ERROR_MAX_LEN, DispatchStats, MailOutboxClaim, MailOutboxDelivery,
        MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxDispatchRow,
        MailOutboxFieldProblem, MailOutboxMark, MailOutboxRetryPolicy, MailOutboxStatus,
        MailTemplateCode, StoredMailPayload, dispatch_mail_outbox, retry_delay_secs,
        retry_mark_sent, truncate_error,
    };
    use crate::{DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailRuntimeSettings, RenderedMail};
    use aster_forge_utils::idempotency_key::IdempotencyKey;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    fn settings() -> MailRuntimeSettings {
        MailRuntimeSettings {
            smtp_host: "smtp.example.com".to_owned(),
            smtp_port: DEFAULT_MAIL_SMTP_PORT,
            smtp_username: String::new(),
            smtp_password: String::new(),
            from_address: "ops@example.com".to_owned(),
            from_name: String::new(),
            encryption_enabled: DEFAULT_MAIL_SECURITY,
        }
    }

    /// Sends `delivery` with a fixed rendering through the dispatch's sender.
    async fn send<R>(delivery: MailOutboxDelivery<R>) -> Result<(), String> {
        delivery
            .send(
                &settings(),
                RenderedMail {
                    subject: "Subject".to_owned(),
                    text_body: "Text".to_owned(),
                    html_body: "<p>Text</p>".to_owned(),
                },
            )
            .await
            .map_err(|error| error.to_string())
    }

    fn config() -> MailOutboxDispatchConfig {
        MailOutboxDispatchConfig::new(20, 1, MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN))
    }

    #[test]
    fn dispatch_stats_merge_adds_all_counters() {
        let mut stats = DispatchStats {
            claimed: 1,
            sent: 2,
            retried: 3,
            failed: 4,
            claims_lost: 5,
        };
        stats.merge(DispatchStats {
            claimed: 10,
            sent: 20,
            retried: 30,
            failed: 40,
            claims_lost: 50,
        });

        assert_eq!(
            stats,
            DispatchStats {
                claimed: 11,
                sent: 22,
                retried: 33,
                failed: 44,
                claims_lost: 55,
            }
        );
        assert!(!stats.is_empty());
        assert!(DispatchStats::default().is_empty());
        assert!(
            !DispatchStats {
                claims_lost: 1,
                ..DispatchStats::default()
            }
            .is_empty(),
            "a lost claim is visible work"
        );
    }

    #[test]
    fn retry_policy_matches_default_mail_backoff() {
        let policy = MailOutboxRetryPolicy::new(6, DEFAULT_ERROR_MAX_LEN);

        assert!(!policy.should_permanently_fail(5));
        assert!(policy.should_permanently_fail(6));
        assert_eq!(policy.retry_delay_secs(1), 5);
        assert_eq!(policy.retry_delay_secs(2), 15);
        assert_eq!(policy.retry_delay_secs(3), 60);
        assert_eq!(policy.retry_delay_secs(4), 300);
        assert_eq!(policy.retry_delay_secs(5), 900);
        assert_eq!(retry_delay_secs(99), 1800);
    }

    #[test]
    fn retry_policy_classifies_delivery_failures() {
        let policy = MailOutboxRetryPolicy::new(2, 3);

        assert_eq!(
            policy.delivery_failure_decision(1, "abcdef"),
            super::MailOutboxDeliveryFailureDecision::Retry {
                attempt_count: 1,
                retry_delay_secs: 5,
                error_message: "abc".to_string(),
            }
        );
        assert_eq!(
            policy.delivery_failure_decision(2, "abcdef"),
            super::MailOutboxDeliveryFailureDecision::PermanentFailure {
                attempt_count: 2,
                error_message: "abc".to_string(),
            }
        );
    }

    #[test]
    fn truncate_error_preserves_utf8_boundaries() {
        let value = "界".repeat(4);
        assert_eq!(truncate_error(&value, 3), "界界界");
    }

    /// The codes Aster products store today, read back exactly as stored.
    const PRODUCT_CODES: [&str; 8] = [
        "register_activation",
        "contact_change_confirmation",
        "password_reset",
        "password_reset_notice",
        "contact_change_notice",
        "external_auth_email_verification",
        "login_email_code",
        "user_invitation",
    ];

    #[test]
    fn mail_template_code_keeps_stored_strings() {
        const PASSWORD_RESET: MailTemplateCode = MailTemplateCode::new("password_reset");
        assert_eq!(PASSWORD_RESET.as_str(), "password_reset");
        assert_eq!(PASSWORD_RESET.to_string(), "password_reset");
        for code in PRODUCT_CODES {
            let parsed = MailTemplateCode::parse(code).expect("a stored code");
            assert_eq!(parsed.as_str(), code);
        }
        let product_only = MailTemplateCode::parse("quota_warning_2").expect("a product code");
        assert_eq!(product_only.as_str(), "quota_warning_2");
        assert_eq!(
            MailTemplateCode::parse("a").expect("one letter").as_str(),
            "a"
        );
    }

    #[test]
    fn mail_template_code_length_boundaries() {
        let at_limit = format!("a{}", "_".repeat(MailTemplateCode::MAX_BYTES - 1));
        assert_eq!(at_limit.len(), 64);
        assert_eq!(
            MailTemplateCode::parse(&at_limit)
                .expect("64 bytes")
                .as_str(),
            at_limit
        );
        let over = format!("{at_limit}a");
        assert_eq!(
            MailTemplateCode::parse(&over),
            Err(MailOutboxFieldProblem::TooLong { max_bytes: 64 })
        );
        assert_eq!(
            MailTemplateCode::parse(""),
            Err(MailOutboxFieldProblem::Empty)
        );
        // The length is checked before the characters.
        assert_eq!(
            MailTemplateCode::parse(&"-".repeat(65)),
            Err(MailOutboxFieldProblem::TooLong { max_bytes: 64 })
        );
    }

    #[test]
    fn mail_template_code_charset() {
        for start in ["1st_notice", "_notice", "Notice", " notice", "é_notice"] {
            assert_eq!(
                MailTemplateCode::parse(start),
                Err(MailOutboxFieldProblem::InvalidStart),
                "{start:?}"
            );
        }
        for invalid in [
            "password-reset",
            "password.reset",
            "password reset",
            "passwordReset",
            "password_reset\n",
            "password_reset\0",
            "password_résumé",
            "com/password",
        ] {
            assert_eq!(
                MailTemplateCode::parse(invalid),
                Err(MailOutboxFieldProblem::InvalidCharacter),
                "{invalid:?}"
            );
        }
        assert_eq!(
            MailOutboxFieldProblem::InvalidStart.to_string(),
            "must start with a lowercase ASCII letter"
        );
        assert_eq!(
            MailOutboxFieldProblem::InvalidCharacter.to_string(),
            "may contain only a-z, 0-9 and '_'"
        );
        assert_eq!(
            MailOutboxFieldProblem::TooLong { max_bytes: 64 }.to_string(),
            "must be at most 64 bytes"
        );
    }

    #[test]
    fn mail_template_code_serializes_as_its_string_and_validates_input() {
        let code = MailTemplateCode::new("user_invitation");
        assert_eq!(
            serde_json::to_string(&code).expect("serialize"),
            r#""user_invitation""#
        );
        assert_eq!(
            serde_json::from_str::<MailTemplateCode>(r#""user_invitation""#).expect("deserialize"),
            code
        );
        let error = serde_json::from_str::<MailTemplateCode>(r#""User-Invitation""#)
            .expect_err("invalid code");
        assert!(
            error
                .to_string()
                .starts_with("mail template code must start with a lowercase ASCII letter"),
            "{error}"
        );
    }

    #[test]
    fn stored_mail_payload_helpers_preserve_raw_json() {
        let payload = StoredMailPayload::from("{\"token\":\"abc\"}".to_string());
        assert_eq!(payload.as_ref(), "{\"token\":\"abc\"}");

        let raw: String = payload.into();
        assert_eq!(raw, "{\"token\":\"abc\"}");
        assert_eq!(StoredMailPayload::cleared().as_ref(), "{}");
    }

    #[test]
    fn mail_outbox_status_terminal_states_are_explicit() {
        assert!(!MailOutboxStatus::Pending.is_terminal());
        assert!(!MailOutboxStatus::Processing.is_terminal());
        assert!(!MailOutboxStatus::Retry.is_terminal());
        assert!(MailOutboxStatus::Sent.is_terminal());
        assert!(MailOutboxStatus::Failed.is_terminal());
    }

    #[derive(Debug)]
    struct NonCloneDispatchRow {
        id: i64,
        idempotency_key: IdempotencyKey,
        attempt_count: i32,
        template_code: String,
        to_address: String,
        to_name: Option<String>,
        payload_json: String,
    }

    impl MailOutboxDispatchRow for NonCloneDispatchRow {
        fn id(&self) -> i64 {
            self.id
        }

        fn attempt_count(&self) -> i32 {
            self.attempt_count
        }

        fn template_code(&self) -> &str {
            &self.template_code
        }

        fn to_address(&self) -> &str {
            &self.to_address
        }

        fn to_name(&self) -> Option<&str> {
            self.to_name.as_deref()
        }

        fn idempotency_key(&self) -> &IdempotencyKey {
            &self.idempotency_key
        }
    }

    #[tokio::test]
    async fn dispatch_mail_outbox_does_not_require_cloning_rows() {
        let delivered_payload_len = Arc::new(AtomicUsize::new(0));
        let delivered_payload_len_for_deliver = delivered_payload_len.clone();
        let sent_context = Arc::new(std::sync::Mutex::new(None::<MailOutboxDispatchContext>));
        let sent_context_for_hook = sent_context.clone();

        let stats = dispatch_mail_outbox(
            &config(),
            &crate::memory_sender(),
            |_batch_size| async {
                Ok::<_, String>(vec![NonCloneDispatchRow {
                    id: 7,
                    idempotency_key: IdempotencyKey::parse("login:7").expect("a key"),
                    attempt_count: 0,
                    template_code: "login_email_code".to_string(),
                    to_address: "operator@example.com".to_string(),
                    to_name: Some("Operator".to_string()),
                    payload_json: "x".repeat(4096),
                }])
            },
            |row: NonCloneDispatchRow, window| async move {
                Ok::<_, String>((row.id == 7).then_some(MailOutboxClaim {
                    row,
                    fence: (),
                    window_left: window,
                }))
            },
            move |delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
                let delivered_payload_len = delivered_payload_len_for_deliver.clone();
                async move {
                    delivered_payload_len
                        .store(delivery.row().payload_json.len(), Ordering::SeqCst);
                    send(delivery).await
                }
            },
            |(), _attempt| async { Ok::<_, String>(MailOutboxMark::Applied) },
            |(), _attempt_count, _retry_delay_secs, _error_message| async {
                Ok::<_, String>(MailOutboxMark::Applied)
            },
            |(), _attempt_count, _error_message| async { Ok::<_, String>(MailOutboxMark::Applied) },
            move |context, _attempt_count, _subject| {
                let sent_context = sent_context_for_hook.clone();
                async move {
                    *sent_context
                        .lock()
                        .expect("sent context mutex should not be poisoned") = Some(context);
                }
            },
            |_context, _attempt_count, _error_message| async {},
        )
        .await
        .expect("dispatch should succeed");

        assert_eq!(
            stats,
            DispatchStats {
                claimed: 1,
                sent: 1,
                ..DispatchStats::default()
            }
        );
        assert_eq!(delivered_payload_len.load(Ordering::SeqCst), 4096);
        let context = sent_context
            .lock()
            .expect("sent context mutex should not be poisoned")
            .clone()
            .expect("sent hook should receive context");
        assert_eq!(context.id, 7);
        assert_eq!(context.template_code, "login_email_code");
        assert_eq!(context.to_address, "operator@example.com");
        assert_eq!(context.to_name.as_deref(), Some("Operator"));
    }

    fn row(attempt_count: i32) -> NonCloneDispatchRow {
        NonCloneDispatchRow {
            id: 7,
            idempotency_key: IdempotencyKey::parse("login:7").expect("a key"),
            attempt_count,
            template_code: "login_email_code".to_string(),
            to_address: "operator@example.com".to_string(),
            to_name: None,
            payload_json: "{}".to_string(),
        }
    }

    /// What the callbacks of one fenced dispatch saw.
    #[derive(Debug, Default)]
    struct Seen {
        delivered_attempts: Vec<i32>,
        /// `(fence, attempt_count)` of every mark: sent marks carry the `mark_sent` attempt.
        sent: Vec<(u32, usize)>,
        retried: Vec<(u32, i32)>,
        failed: Vec<(u32, i32)>,
        hooks: Vec<(i64, i32, i32)>,
    }

    /// One pass over a row listed with attempt count 0 and claimed (fence 70) with
    /// `claimed_attempts`: the delivery outcome is `delivery`, `mark_sent` answers `sent_marks` in
    /// turn, and retry and failed marks answer `mark`.
    async fn fenced_pass(
        claimed_attempts: i32,
        delivery: Result<(), ()>,
        sent_marks: Vec<Result<MailOutboxMark, String>>,
        mark: MailOutboxMark,
    ) -> (DispatchStats, Seen) {
        let seen = Mutex::new(Seen::default());
        let sent_marks = Mutex::new(sent_marks.into_iter());
        let mut config = config();
        config.mark_sent_retry_delays_ms = &[0, 0, 0];
        let (seen_ref, sent_marks) = (&seen, &sent_marks);
        let stats = dispatch_mail_outbox(
            &config,
            &crate::memory_sender(),
            |_batch_size| async { Ok::<_, String>(vec![row(0)]) },
            |listed: NonCloneDispatchRow, window| async move {
                assert_eq!(listed.attempt_count, 0, "the claim receives the listed row");
                Ok::<_, String>(Some(MailOutboxClaim {
                    row: row(claimed_attempts),
                    fence: 70_u32,
                    window_left: window,
                }))
            },
            |claimed: MailOutboxDelivery<NonCloneDispatchRow>| async move {
                seen_ref
                    .lock()
                    .expect("seen")
                    .delivered_attempts
                    .push(claimed.row().attempt_count);
                match delivery {
                    Ok(()) => send(claimed).await,
                    Err(()) => Err("smtp down".to_owned()),
                }
            },
            |fence, attempt| async move {
                seen_ref.lock().expect("seen").sent.push((fence, attempt));
                sent_marks.lock().expect("marks").next().expect("a mark")
            },
            |fence, attempt_count, _delay, _error| async move {
                seen_ref
                    .lock()
                    .expect("seen")
                    .retried
                    .push((fence, attempt_count));
                Ok::<_, String>(mark)
            },
            |fence, attempt_count, _error| async move {
                seen_ref
                    .lock()
                    .expect("seen")
                    .failed
                    .push((fence, attempt_count));
                Ok::<_, String>(mark)
            },
            |context, attempt_count, _subject| async move {
                seen_ref.lock().expect("seen").hooks.push((
                    context.id,
                    context.attempt_count,
                    attempt_count,
                ));
            },
            |context, attempt_count, _error| async move {
                seen_ref.lock().expect("seen").hooks.push((
                    context.id,
                    context.attempt_count,
                    attempt_count,
                ));
            },
        )
        .await
        .expect("dispatch should succeed");
        (stats, seen.into_inner().expect("seen"))
    }

    /// Delivery, the context and the retry decision use the row as claimed (attempt count 1),
    /// not as listed (0), and the marks carry the claim's fence.
    #[tokio::test]
    async fn dispatch_works_with_the_claimed_row() {
        let (stats, seen) = fenced_pass(1, Ok(()), vec![Ok(MailOutboxMark::Applied)], {
            MailOutboxMark::Applied
        })
        .await;
        assert_eq!(
            stats,
            DispatchStats {
                claimed: 1,
                sent: 1,
                ..DispatchStats::default()
            }
        );
        assert_eq!(seen.delivered_attempts, [1]);
        assert_eq!(seen.sent, [(70, 1)]);
        assert_eq!(seen.hooks, [(7, 1, 2)], "the context is the claimed row's");

        let (stats, seen) = fenced_pass(1, Err(()), Vec::new(), MailOutboxMark::Applied).await;
        assert_eq!((stats.claimed, stats.retried), (1, 1));
        assert_eq!(
            seen.retried,
            [(70, 2)],
            "the claimed attempt count plus one"
        );

        let (stats, seen) = fenced_pass(2, Err(()), Vec::new(), MailOutboxMark::Applied).await;
        assert_eq!((stats.claimed, stats.failed), (1, 1));
        assert_eq!(seen.failed, [(70, 3)], "the third attempt is the last one");
        assert_eq!(seen.hooks, [(7, 2, 3)]);
    }

    /// Every `mark_sent` retry carries the same claim fence.
    #[tokio::test]
    async fn every_mark_sent_retry_carries_the_claim_fence() {
        let (stats, seen) = fenced_pass(
            0,
            Ok(()),
            vec![
                Err("database down".to_string()),
                Err("database down".to_string()),
                Ok(MailOutboxMark::Applied),
            ],
            MailOutboxMark::Applied,
        )
        .await;
        assert_eq!(stats.sent, 1);
        assert_eq!(seen.sent, [(70, 1), (70, 2), (70, 3)]);
    }

    /// A lost claim at the sent, retry or failed mark is counted in `claims_lost`, no outcome is
    /// counted and no hook runs.
    #[tokio::test]
    async fn a_lost_claim_is_counted_and_calls_no_hook() {
        let lost = DispatchStats {
            claimed: 1,
            claims_lost: 1,
            ..DispatchStats::default()
        };
        for (claimed_attempts, delivery, sent_marks, mark) in [
            (
                0,
                Ok(()),
                vec![Ok(MailOutboxMark::ClaimLost)],
                MailOutboxMark::Applied,
            ),
            (0, Err(()), Vec::new(), MailOutboxMark::ClaimLost),
            (2, Err(()), Vec::new(), MailOutboxMark::ClaimLost),
        ] {
            let (stats, seen) = fenced_pass(claimed_attempts, delivery, sent_marks, mark).await;
            assert_eq!(stats, lost, "{seen:?}");
            assert!(seen.hooks.is_empty(), "{seen:?}");
            assert_eq!(
                seen.sent.len() + seen.retried.len() + seen.failed.len(),
                1,
                "one mark, no retry after a lost claim: {seen:?}"
            );
        }
    }

    /// A claim that returns `None` skips the row without delivering it.
    #[tokio::test]
    async fn a_row_that_is_not_claimed_is_skipped() {
        let delivered = AtomicUsize::new(0);
        let delivered_ref = &delivered;
        let stats = dispatch_mail_outbox(
            &config(),
            &crate::memory_sender(),
            |_batch_size| async { Ok::<_, String>(vec![row(0), row(0)]) },
            |_listed: NonCloneDispatchRow, _window| async {
                Ok::<Option<MailOutboxClaim<NonCloneDispatchRow, ()>>, String>(None)
            },
            |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
                delivered_ref.fetch_add(1, Ordering::SeqCst);
                send(delivery).await
            },
            |(), _attempt| async { Ok::<_, String>(MailOutboxMark::Applied) },
            |(), _attempt_count, _delay, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
            |(), _attempt_count, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
            |_context, _attempt_count, _subject| async {},
            |_context, _attempt_count, _error| async {},
        )
        .await
        .expect("dispatch should succeed");
        assert!(stats.is_empty(), "{stats:?}");
        assert_eq!(delivered.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retry_mark_sent_stops_at_a_lost_claim() {
        let attempts = AtomicUsize::new(0);
        let attempts_ref = &attempts;
        let mark = retry_mark_sent(42, &[0, 0, 0], |_id, _attempt| async move {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            Ok::<_, &str>(MailOutboxMark::ClaimLost)
        })
        .await
        .expect("mark_sent should answer");
        assert_eq!(mark, MailOutboxMark::ClaimLost);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_mark_sent_retries_until_success() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();

        let updated = retry_mark_sent(42, &[0, 0, 0], move |_id, _attempt| {
            let attempts = attempts_for_closure.clone();
            async move {
                let current = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if current < 3 {
                    Err("temporary db error")
                } else {
                    Ok(MailOutboxMark::Applied)
                }
            }
        })
        .await
        .expect("mark_sent should eventually succeed");

        assert_eq!(updated, MailOutboxMark::Applied);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_mark_sent_without_delays_runs_one_attempt() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();

        let error = retry_mark_sent(42, &[], move |_id, _attempt| {
            let attempts = attempts_for_closure.clone();
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err::<MailOutboxMark, _>("db down")
            }
        })
        .await
        .expect_err("mark_sent should fail");

        assert_eq!(error, "db down");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
