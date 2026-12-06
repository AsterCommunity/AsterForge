//! Product-neutral mail outbox dispatch helpers.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_logging::{EscapedChain, Instrument as _};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;

#[cfg(feature = "store")]
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::{MailDeliveryError, MailSendTimeout, MailSender};

mod delivery;
mod retry;
mod template_code;

pub use delivery::MailOutboxDelivery;
use delivery::{ClaimEnd, ClaimSlot};
pub use retry::{
    DEFAULT_ERROR_MAX_LEN, MailOutboxDeliveryFailureDecision, MailOutboxRetryPolicy,
    retry_delay_secs, truncate_error,
};
use template_code::LoggedTemplateCode;
pub use template_code::MailTemplateCode;

/// Default retry delays for persisting "sent" after successful delivery.
///
/// The first attempt is immediate. Later attempts provide a short best-effort
/// window for transient database failures after SMTP has already accepted the
/// message.
pub const DEFAULT_MARK_SENT_RETRY_DELAYS_MS: &[u64] = &[0, 100, 500, 2_000, 5_000];

/// Why a mail outbox value was refused: a [`MailTemplateCode`] that [`MailTemplateCode::parse`]
/// rejects, or a request field of `MailOutboxStore` (`MailOutboxStoreError::InvalidEntry`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

impl MailOutboxMark {
    /// The mark as a static `snake_case` string, for the `outcome` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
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
        }
    }
}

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
    E: std::error::Error + 'static,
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
    let dispatch_span = aster_forge_logging::span!(
        DEBUG,
        "mail_outbox_dispatch",
        batch_size = config.batch_size,
        due = _
    );
    async {
        let rows = list_claimable(config.batch_size).await?;
        let mut stats = DispatchStats::default();
        aster_forge_logging::record!(dispatch_span, due = rows.len());
        let processing_stale_ms = duration_to_u64_millis_saturating(processing_stale);
        if rows.is_empty() {
            // Every idle tick: TRACE only (P4, P6).
            aster_forge_logging::trace!(processing_stale_ms, "no mail outbox rows due");
            return Ok(stats);
        }
        aster_forge_logging::debug!(processing_stale_ms, "dispatching due mail outbox rows");

        for listed in rows {
            let listed_id = listed.id();
            let Some(claim) = try_claim(listed, processing_stale).await? else {
                aster_forge_logging::debug!(
                    mail_outbox_id = listed_id,
                    "mail outbox claim skipped because the row was claimed or changed since it was listed"
                );
                continue;
            };
            let context = claim.row.dispatch_context();
            let delivery_span = aster_forge_logging::span!(
                DEBUG,
                "mail_outbox_delivery",
                mail_outbox_id = context.id,
                template_code = %LoggedTemplateCode(&context.template_code),
                attempt = context.delivery_attempt_count()
            );
            async {
                let MailOutboxClaim {
                    row,
                    fence,
                    window_left,
                } = claim;
                stats.claimed += 1;
                aster_forge_logging::debug!("claimed mail outbox row");
                // WARN and ERROR events repeat the row id: the DEBUG span is off at the default
                // INFO level, and an operator must find the row.
                let mail_outbox_id = context.id;

                if window_left < send_timeout.get() {
                    // Another dispatcher may take the row over before a send started now could
                    // end.
                    let error_message = config.retry_policy.truncate_error(&format!(
                        "mail outbox claim released unsent: {} ms of its takeover window were left, \
                         less than the {} ms send timeout",
                        window_left.as_millis(),
                        send_timeout.get().as_millis()
                    ));
                    aster_forge_logging::warn!(
                        mail_outbox_id,
                        window_left_ms = duration_to_u64_millis_saturating(window_left),
                        send_timeout_ms = duration_to_u64_millis_saturating(send_timeout.get()),
                        "mail outbox claim released unsent: its takeover window cannot cover the send timeout"
                    );
                    match mark_retry(fence, context.attempt_count, 0, error_message).await? {
                        MailOutboxMark::Applied => stats.retried += 1,
                        MailOutboxMark::ClaimLost => stats.claims_lost += 1,
                    }
                    return Ok(());
                }

                // A fresh slot for this claim; the delivery holds the only other handle.
                let slot = ClaimSlot::default();
                let claim_end = ClaimEnd(slot.clone());
                let delivery = MailOutboxDelivery::new(row, Arc::clone(sender), slot);
                let outcome = tokio::time::timeout(send_timeout.get(), deliver(delivery)).await;
                // This claim's own send record decides, and closing it ends the claim for every
                // handle of the delivery: what `deliver` returned cannot make a row sent whose
                // mail did not go out, or a retry of one whose mail did, and a delivery kept past
                // this point sends nothing. A failed send is decided on its own typed error, never
                // on `deliver`'s.
                let delivery = match (claim_end.end(), outcome) {
                    (Some(Ok(subject)), Ok(Ok(()))) => Ok(subject),
                    (Some(Ok(subject)), failed) => {
                        aster_forge_logging::warn!(
                            mail_outbox_id,
                            timed_out = failed.is_err(),
                            "mail outbox delivery failed after its send succeeded; counting it as sent"
                        );
                        Ok(subject)
                    }
                    (Some(Err(error)), _) => Err(error),
                    (None, Ok(Ok(()))) => Err(MailDeliveryError::NotSent),
                    (None, Ok(Err(error))) => {
                        // The product's own error (rendering, its settings) may hold personal
                        // data: debug level only, its chain escaped, never stored. The failure
                        // is logged below.
                        aster_forge_logging::debug!(
                            error = ?EscapedChain::new(&error),
                            "mail outbox deliver failed before sending the mail"
                        );
                        Err(MailDeliveryError::NotSent)
                    }
                    (None, Err(_elapsed)) => Err(MailDeliveryError::TimedOut {
                        timeout: send_timeout,
                    }),
                };
                match delivery {
                    Ok(subject) => {
                        aster_forge_logging::debug!("mail outbox delivery succeeded");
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
                                aster_forge_logging::warn!(
                                    mail_outbox_id,
                                    "mail delivered, but the claim was lost before mark_sent; the row's current state stands"
                                );
                            }
                            Err(error) => {
                                // The product's error may quote the row: its text only at DEBUG.
                                aster_forge_logging::debug!(
                                    error = ?EscapedChain::new(&error),
                                    "mark_sent failed after all retries"
                                );
                                aster_forge_logging::error!(
                                    mail_outbox_id,
                                    processing_stale_ms,
                                    "mail delivery succeeded but mark_sent failed after all retries; \
                                     row remains Processing and may be re-claimed, causing duplicate delivery"
                                );
                            }
                        }
                    }
                    Err(error) => {
                        let permanent = error.is_permanent();
                        let decision = config
                            .retry_policy
                            .delivery_failure_decision(context.delivery_attempt_count(), &error);
                        retry::log_decision(&config.retry_policy, &decision, &error);
                        match decision {
                            MailOutboxDeliveryFailureDecision::PermanentFailure {
                                attempt_count,
                                error_message,
                            } => match mark_failed(fence, attempt_count, error_message.clone())
                                .await?
                            {
                                MailOutboxMark::Applied => {
                                    stats.failed += 1;
                                    on_failed(context, attempt_count, error_message).await;
                                    aster_forge_logging::warn!(
                                        mail_outbox_id,
                                        permanent,
                                        error = &error as &dyn std::error::Error,
                                        "mail outbox delivery permanently failed"
                                    );
                                }
                                MailOutboxMark::ClaimLost => {
                                    stats.claims_lost += 1;
                                    aster_forge_logging::warn!(
                                        mail_outbox_id,
                                        permanent,
                                        error = &error as &dyn std::error::Error,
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
                                error_message,
                            )
                            .await?
                            {
                                MailOutboxMark::Applied => {
                                    stats.retried += 1;
                                    // A background retry of the row (P3): its first failure
                                    // warns, its later ones are DEBUG, and the last one warns
                                    // as a permanent failure above.
                                    if attempt_count <= 1 {
                                        aster_forge_logging::warn!(
                                            mail_outbox_id,
                                            error = &error as &dyn std::error::Error,
                                            "mail outbox delivery failed; scheduled retry"
                                        );
                                    } else {
                                        aster_forge_logging::debug!(
                                            error = &error as &dyn std::error::Error,
                                            "mail outbox delivery failed; scheduled retry"
                                        );
                                    }
                                }
                                MailOutboxMark::ClaimLost => {
                                    stats.claims_lost += 1;
                                    aster_forge_logging::warn!(
                                        mail_outbox_id,
                                        permanent,
                                        error = &error as &dyn std::error::Error,
                                        "mail outbox delivery failed, but the claim was lost before mark_retry; the row's current state stands"
                                    );
                                }
                            },
                        }
                    }
                }
                Ok(())
            }
            .instrument(delivery_span)
            .await?;
        }

        aster_forge_logging::debug!(
            claimed = stats.claimed,
            sent = stats.sent,
            retried = stats.retried,
            failed = stats.failed,
            claims_lost = stats.claims_lost,
            "finished dispatching due mail outbox rows"
        );
        Ok(stats)
    }
    .instrument(dispatch_span.clone())
    .await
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
    aster_forge_logging::trace!("draining mail outbox");

    for _ in 0..config.drain_max_rounds {
        let stats = dispatch().await?;
        let claimed = stats.claimed;
        total.merge(stats);
        if claimed == 0 {
            aster_forge_logging::trace!("mail outbox drain finished because no rows were claimed");
            break;
        }
    }

    aster_forge_logging::debug!(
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
/// This helper exists to narrow the duplicate-delivery window where SMTP has accepted a message
/// but the database row still says `Processing`. The caller provides the persistence function, so
/// repositories, transactions, timestamps and product errors stay in the product crate. Each
/// retry is fenced on the same claim as the first attempt ([`dispatch_mail_outbox`] passes the
/// claim's fence to every call); a mark that finds the claim lost returns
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
    E: std::error::Error + 'static,
{
    let mut last_err = None;
    for (index, delay_ms) in retry_delays_ms.iter().enumerate() {
        if *delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }

        let attempt = index + 1;
        match mark_sent(id, attempt).await {
            Ok(mark) => {
                aster_forge_logging::debug!(
                    mark_attempt = attempt,
                    outcome = mark.as_str(),
                    "marked mail outbox row as sent"
                );
                return Ok(mark);
            }
            Err(error) => {
                // The last failure is returned, and the dispatcher reports it at ERROR (P1).
                let attempts_left = retry_delays_ms.len() - attempt;
                if attempts_left > 0 {
                    aster_forge_logging::debug!(
                        mark_attempt = attempt,
                        attempts_left,
                        error = ?EscapedChain::new(&error),
                        "mark_sent failed, will retry"
                    );
                }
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
mod tests;
