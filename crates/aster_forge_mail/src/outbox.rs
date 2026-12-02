//! Product-neutral mail outbox dispatch helpers.

use std::future::Future;
use std::time::Duration;

use aster_forge_utils::correlation::CorrelationId;

#[cfg(feature = "persistence")]
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Default maximum stored delivery error length.
pub const DEFAULT_ERROR_MAX_LEN: usize = 1024;

/// Default retry delays for persisting "sent" after successful delivery.
///
/// The first attempt is immediate. Later attempts provide a short best-effort
/// window for transient database failures after SMTP has already accepted the
/// message.
pub const DEFAULT_MARK_SENT_RETRY_DELAYS_MS: &[u64] = &[0, 100, 500, 2_000, 5_000];

/// Built-in Aster mail template code.
///
/// These are the shared account/auth mail templates used by current Aster
/// services. Products may still maintain their own template payload enum and
/// renderer; this type only standardizes the persisted template code for the
/// common catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "persistence", derive(EnumIter, DeriveActiveEnum))]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[cfg_attr(
    feature = "persistence",
    sea_orm(rs_type = "String", db_type = "String(StringLen::N(64))")
)]
#[serde(rename_all = "snake_case")]
pub enum MailTemplateCode {
    /// Account registration activation message.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "register_activation"))]
    RegisterActivation,
    /// Confirmation message for changing a contact address.
    #[cfg_attr(
        feature = "persistence",
        sea_orm(string_value = "contact_change_confirmation")
    )]
    ContactChangeConfirmation,
    /// Password reset message.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "password_reset"))]
    PasswordReset,
    /// Password reset notice message.
    #[cfg_attr(
        feature = "persistence",
        sea_orm(string_value = "password_reset_notice")
    )]
    PasswordResetNotice,
    /// Contact change notice message.
    #[cfg_attr(
        feature = "persistence",
        sea_orm(string_value = "contact_change_notice")
    )]
    ContactChangeNotice,
    /// External auth email verification message.
    #[cfg_attr(
        feature = "persistence",
        sea_orm(string_value = "external_auth_email_verification")
    )]
    ExternalAuthEmailVerification,
    /// Login email code message.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "login_email_code"))]
    LoginEmailCode,
    /// User invitation message.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "user_invitation"))]
    UserInvitation,
}

impl MailTemplateCode {
    /// Returns the stable persisted template code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RegisterActivation => "register_activation",
            Self::ContactChangeConfirmation => "contact_change_confirmation",
            Self::PasswordReset => "password_reset",
            Self::PasswordResetNotice => "password_reset_notice",
            Self::ContactChangeNotice => "contact_change_notice",
            Self::ExternalAuthEmailVerification => "external_auth_email_verification",
            Self::LoginEmailCode => "login_email_code",
            Self::UserInvitation => "user_invitation",
        }
    }
}

/// Raw JSON payload stored in `mail_outbox.payload_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "persistence", derive(DeriveValueType))]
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
#[cfg_attr(feature = "persistence", derive(EnumIter, DeriveActiveEnum))]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[cfg_attr(
    feature = "persistence",
    sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")
)]
#[serde(rename_all = "snake_case")]
pub enum MailOutboxStatus {
    /// Row is waiting for first delivery attempt.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "pending"))]
    Pending,
    /// Row is claimed by a dispatcher.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "processing"))]
    Processing,
    /// Row is waiting for another delivery attempt.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "retry"))]
    Retry,
    /// Row was delivered and marked sent.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "sent"))]
    Sent,
    /// Row exhausted retry policy.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "failed"))]
    Failed,
    /// A newer row with the same supersede key replaced this row, which will not be delivered
    /// again; its payload is cleared like the other terminal states.
    ///
    /// It does not prove that the row was never handed to a sender: a retry row (whose earlier
    /// attempt may have reached the SMTP server) and a stale processing row can be superseded.
    #[cfg_attr(feature = "persistence", sea_orm(string_value = "superseded"))]
    Superseded,
}

impl MailOutboxStatus {
    /// Returns whether the status is terminal.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Sent | Self::Failed | Self::Superseded)
    }

    /// Returns the stable persisted status value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing => "processing",
            Self::Retry => "retry",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Superseded => "superseded",
        }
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
    /// Due rows that were not claimed because a newer row with the same supersede key exists.
    pub superseded: usize,
    /// When the earliest pending, retry or stale processing row becomes claimable, observed
    /// after the pass (an instant in the past when one already is).
    ///
    /// `None` when no such row exists or the persistence layer does not report it. Idle-aware
    /// schedulers use it to wake up for delayed sends instead of sleeping until their idle cap.
    pub next_due_at: Option<tokio::time::Instant>,
}

impl DispatchStats {
    /// Adds another counter set into this one.
    ///
    /// `next_due_at` is taken from `other`, the later pass.
    pub const fn merge(&mut self, other: Self) {
        self.claimed += other.claimed;
        self.sent += other.sent;
        self.retried += other.retried;
        self.failed += other.failed;
        self.superseded += other.superseded;
        self.next_due_at = other.next_due_at;
    }

    /// Returns whether the dispatch pass did any visible work.
    ///
    /// `next_due_at` is a hint about future work, not work done, so it is ignored.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.claimed == 0
            && self.sent == 0
            && self.retried == 0
            && self.failed == 0
            && self.superseded == 0
    }
}

#[cfg(feature = "runtime-component")]
impl DispatchStats {
    /// Classifies the pass for an idle-aware scheduler
    /// (`ScheduledRuntimeTaskGroup::scheduled_with_idle_backoff` in `aster_forge_tasks`).
    ///
    /// A pass that did work is active; an empty pass is idle and reports
    /// [`Self::next_due_at`] so the scheduler wakes up for the next delayed row.
    #[must_use]
    pub const fn dispatch_iteration(self) -> aster_forge_tasks::BackgroundTaskDispatchIteration {
        if self.is_empty() {
            aster_forge_tasks::BackgroundTaskDispatchIteration::idle()
                .with_next_due_at(self.next_due_at)
        } else {
            aster_forge_tasks::BackgroundTaskDispatchIteration::active()
        }
    }
}

/// Result of trying to claim one listed outbox row.
///
/// `T` is the persistence layer's proof of ownership (for the shared table, a
/// claim fence). The dispatcher hands it back to the outcome transitions, so
/// they can only change a row this claim still owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailOutboxClaim<T> {
    /// The row is now owned by this claim and must be delivered.
    Claimed(T),
    /// The row was claimed by someone else or is no longer claimable; skip it.
    Skipped,
    /// A newer row with the same supersede key exists, so the row was moved to
    /// [`MailOutboxStatus::Superseded`] instead of being claimed.
    Superseded,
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
    /// Correlation id of the request that enqueued the row, when the product supplied one.
    ///
    /// Products record it on their mail audit entries so they can be linked to the request-side
    /// entry. It survives retries; a superseding row carries its own id.
    pub correlation_id: Option<CorrelationId>,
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

    /// Correlation id of the request that enqueued the row.
    fn correlation_id(&self) -> Option<CorrelationId> {
        None
    }

    /// Captures the small metadata set that remains useful after the concrete row is consumed.
    fn dispatch_context(&self) -> MailOutboxDispatchContext {
        MailOutboxDispatchContext {
            id: self.id(),
            attempt_count: self.attempt_count(),
            template_code: self.template_code().to_string(),
            to_address: self.to_address().to_string(),
            to_name: self.to_name().map(str::to_string),
            correlation_id: self.correlation_id(),
        }
    }
}

/// Configuration for the shared mail outbox dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxDispatchConfig {
    /// Maximum rows loaded in one dispatch pass.
    pub batch_size: u64,
    /// Stale processing window in seconds. Product callbacks decide how this maps to timestamps.
    pub processing_stale_secs: i64,
    /// Maximum dispatch rounds during a drain pass.
    pub drain_max_rounds: usize,
    /// Delivery retry policy.
    pub retry_policy: MailOutboxRetryPolicy,
    /// Retry delays for marking a row as sent after delivery success.
    pub mark_sent_retry_delays_ms: &'static [u64],
}

impl MailOutboxDispatchConfig {
    /// Creates a dispatch config.
    #[must_use]
    pub const fn new(
        batch_size: u64,
        processing_stale_secs: i64,
        drain_max_rounds: usize,
        retry_policy: MailOutboxRetryPolicy,
    ) -> Self {
        Self {
            batch_size,
            processing_stale_secs,
            drain_max_rounds,
            retry_policy,
            mark_sent_retry_delays_ms: DEFAULT_MARK_SENT_RETRY_DELAYS_MS,
        }
    }
}

/// Upper bound for [`MailSendPolicy::delay`]: one day.
pub const MAIL_SEND_DELAY_MAX: Duration = Duration::from_hours(24);

/// Whether an enqueued mail replaces older unsent mail of the same purpose and recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MailSupersede {
    /// Every enqueued row is delivered on its own.
    #[default]
    Never,
    /// Enqueueing replaces every pending or retry row with the same supersede key (template
    /// code plus normalized recipient).
    ReplaceUnsent,
}

/// The requested delay is longer than [`MAIL_SEND_DELAY_MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("mail send delay must be at most {} seconds", MAIL_SEND_DELAY_MAX.as_secs())]
pub struct MailSendDelayTooLong;

/// How an enqueued mail is scheduled relative to other mail of the same purpose and recipient.
///
/// The default ([`MailSendPolicy::IMMEDIATE`]) keeps the historical behaviour: due at once, never
/// superseded. Products choose a policy per template from their own configuration. A policy can
/// only be built with a delay up to [`MAIL_SEND_DELAY_MAX`].
///
/// `delay` sets when the row becomes due (claimable), counted from its first request; it is not
/// a delivery deadline. The dispatcher picks the row up on its next poll after that, and delivery
/// can take longer still (SMTP latency, retries).
///
/// With [`MailSupersede::ReplaceUnsent`], the new row becomes due at the earlier of
/// `now + delay` and the earliest due time among the rows it replaced, so a stream of serial
/// requests cannot postpone the mail indefinitely: it becomes due at most `delay` after the first
/// request of the burst. Two enqueues whose transactions overlap cannot see each other's rows;
/// then the later one keeps its own due time (still at most `delay` after its own request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailSendPolicy {
    delay: Duration,
    supersede: MailSupersede,
}

impl MailSendPolicy {
    /// Due immediately, never supersedes.
    pub const IMMEDIATE: Self = Self {
        delay: Duration::ZERO,
        supersede: MailSupersede::Never,
    };

    /// A policy with `delay` and the given supersession.
    ///
    /// # Errors
    ///
    /// Returns [`MailSendDelayTooLong`] when `delay` exceeds [`MAIL_SEND_DELAY_MAX`].
    pub const fn new(
        delay: Duration,
        supersede: MailSupersede,
    ) -> Result<Self, MailSendDelayTooLong> {
        if delay.as_nanos() > MAIL_SEND_DELAY_MAX.as_nanos() {
            return Err(MailSendDelayTooLong);
        }
        Ok(Self { delay, supersede })
    }

    /// Due after `delay`; replaces unsent rows of the same purpose and recipient.
    ///
    /// # Errors
    ///
    /// Returns [`MailSendDelayTooLong`] when `delay` exceeds [`MAIL_SEND_DELAY_MAX`].
    pub const fn superseding(delay: Duration) -> Result<Self, MailSendDelayTooLong> {
        Self::new(delay, MailSupersede::ReplaceUnsent)
    }

    /// Delay before the row becomes due.
    #[must_use]
    pub const fn delay(&self) -> Duration {
        self.delay
    }

    /// Supersession mode.
    #[must_use]
    pub const fn supersede(&self) -> MailSupersede {
        self.supersede
    }
}

impl Default for MailSendPolicy {
    fn default() -> Self {
        Self::IMMEDIATE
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
/// Logging follows "log activity, not polling": a pass that lists no rows emits nothing, a pass
/// with activity emits one debug summary, and delivery failures, permanent failures and
/// persistence anomalies keep their per-row warnings and errors.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "The dispatcher keeps claim, delivery, outcome persistence, retry, and audit callbacks in one fenced dispatch transaction."
)]
///
/// # Errors
///
/// Returns the product callback error when listing, claiming, delivery, or outcome persistence fails.
pub async fn dispatch_mail_outbox<
    R,
    T,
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
    E: std::fmt::Display,
    List: FnMut(u64, i64) -> ListFut,
    ListFut: Future<Output = Result<Vec<R>, E>>,
    Claim: FnMut(&R) -> ClaimFut,
    ClaimFut: Future<Output = Result<MailOutboxClaim<T>, E>>,
    Deliver: FnMut(R) -> DeliverFut,
    DeliverFut: Future<Output = Result<String, E>>,
    MarkSent: FnMut(&T, usize) -> MarkSentFut,
    MarkSentFut: Future<Output = Result<bool, E>>,
    MarkRetry: FnMut(&T, i32, i64, String) -> MarkRetryFut,
    MarkRetryFut: Future<Output = Result<bool, E>>,
    MarkFailed: FnMut(&T, i32, String) -> MarkFailedFut,
    MarkFailedFut: Future<Output = Result<bool, E>>,
    OnSent: FnMut(MailOutboxDispatchContext, i32, String) -> OnSentFut,
    OnSentFut: Future<Output = ()>,
    OnFailed: FnMut(MailOutboxDispatchContext, i32, String) -> OnFailedFut,
    OnFailedFut: Future<Output = ()>,
{
    let rows = list_claimable(config.batch_size, config.processing_stale_secs).await?;
    let mut stats = DispatchStats::default();
    if rows.is_empty() {
        return Ok(stats);
    }
    let listed = rows.len();
    let mut skipped = 0_usize;

    for row in rows {
        let token = match try_claim(&row).await? {
            MailOutboxClaim::Claimed(token) => token,
            MailOutboxClaim::Skipped => {
                skipped += 1;
                continue;
            }
            MailOutboxClaim::Superseded => {
                stats.superseded += 1;
                continue;
            }
        };

        stats.claimed += 1;
        let context = row.dispatch_context();
        match deliver(row).await {
            Ok(subject) => {
                match retry_mark_sent(
                    context.id,
                    config.mark_sent_retry_delays_ms,
                    |_id, attempt| mark_sent(&token, attempt),
                )
                .await
                {
                    Ok(true) => {
                        stats.sent += 1;
                        let attempt_count = context.delivery_attempt_count();
                        on_sent(context, attempt_count, subject).await;
                    }
                    Ok(false) => {
                        tracing::warn!(
                            mail_outbox_id = context.id,
                            template_code = ?context.template_code,
                            to = ?context.to_address,
                            "mark_sent affected 0 rows after successful delivery; state will be rechecked"
                        );
                    }
                    Err(error) => {
                        tracing::error!(
                            mail_outbox_id = context.id,
                            template_code = ?context.template_code,
                            to = ?context.to_address,
                            stale_secs = config.processing_stale_secs,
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
                    .delivery_failure_decision(attempt_count, error.to_string())
                {
                    MailOutboxDeliveryFailureDecision::PermanentFailure {
                        attempt_count,
                        error_message,
                    } => {
                        if mark_failed(&token, attempt_count, error_message.clone()).await? {
                            stats.failed += 1;
                            on_failed(context.clone(), attempt_count, error_message.clone()).await;
                        }
                        tracing::warn!(
                            mail_outbox_id = context.id,
                            template_code = ?context.template_code,
                            to = ?context.to_address,
                            attempt_count,
                            error = ?error_message,
                            "mail outbox delivery permanently failed"
                        );
                    }
                    MailOutboxDeliveryFailureDecision::Retry {
                        attempt_count,
                        retry_delay_secs,
                        error_message,
                    } => {
                        if mark_retry(
                            &token,
                            attempt_count,
                            retry_delay_secs,
                            error_message.clone(),
                        )
                        .await?
                        {
                            stats.retried += 1;
                        }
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
                }
            }
        }
    }

    tracing::debug!(
        listed,
        skipped,
        claimed = stats.claimed,
        sent = stats.sent,
        retried = stats.retried,
        failed = stats.failed,
        superseded = stats.superseded,
        "mail outbox dispatch pass"
    );
    Ok(stats)
}

/// Runs mail outbox dispatch passes until no rows are claimed or the configured drain limit is hit.
///
/// The drain logs nothing of its own: each pass with activity already logs its summary, and an
/// empty pass logs nothing.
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

    for _ in 0..config.drain_max_rounds {
        let stats = dispatch().await?;
        let progressed = stats.claimed > 0 || stats.superseded > 0;
        total.merge(stats);
        if !progressed {
            break;
        }
    }

    Ok(total)
}

/// Retries a product-provided `mark_sent` operation after SMTP success.
///
/// This helper exists to narrow the duplicate-delivery window where SMTP has
/// accepted a message but the database row still says `Processing`. The caller
/// provides the actual persistence function so repositories, transactions,
/// timestamps, and product errors stay in the product crate.
///
/// # Errors
///
/// Returns the final persistence error after every configured mark-sent retry fails.
pub async fn retry_mark_sent<F, Fut, E>(
    id: i64,
    retry_delays_ms: &[u64],
    mut mark_sent: F,
) -> Result<bool, E>
where
    F: FnMut(i64, usize) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
    E: std::fmt::Display,
{
    let mut last_err = None;
    for (index, delay_ms) in retry_delays_ms.iter().enumerate() {
        if *delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }

        let attempt = index + 1;
        match mark_sent(id, attempt).await {
            Ok(updated) => return Ok(updated),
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
    use super::{
        DEFAULT_ERROR_MAX_LEN, DispatchStats, MAIL_SEND_DELAY_MAX, MailOutboxClaim,
        MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxDispatchRow,
        MailOutboxRetryPolicy, MailOutboxStatus, MailSendDelayTooLong, MailSendPolicy,
        MailSupersede, MailTemplateCode, StoredMailPayload, dispatch_mail_outbox, retry_delay_secs,
        retry_mark_sent, truncate_error,
    };
    use aster_forge_utils::correlation::CorrelationId;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    #[test]
    fn dispatch_stats_merge_adds_all_counters() {
        let mut stats = DispatchStats {
            claimed: 1,
            sent: 2,
            retried: 3,
            failed: 4,
            superseded: 5,
            next_due_at: Some(tokio::time::Instant::now()),
        };
        stats.merge(DispatchStats {
            claimed: 10,
            sent: 20,
            retried: 30,
            failed: 40,
            superseded: 50,
            next_due_at: None,
        });

        assert_eq!(
            stats,
            DispatchStats {
                claimed: 11,
                sent: 22,
                retried: 33,
                failed: 44,
                superseded: 55,
                next_due_at: None,
            }
        );
        assert!(!stats.is_empty());
        assert!(DispatchStats::default().is_empty());
        assert!(
            !DispatchStats {
                superseded: 1,
                ..DispatchStats::default()
            }
            .is_empty(),
            "superseding rows is work"
        );
        assert!(
            DispatchStats {
                next_due_at: Some(tokio::time::Instant::now()),
                ..DispatchStats::default()
            }
            .is_empty(),
            "a future due row is a hint, not work"
        );
    }

    #[cfg(feature = "runtime-component")]
    #[test]
    fn dispatch_stats_classify_for_idle_backoff() {
        let due = Some(tokio::time::Instant::now() + Duration::from_secs(42));
        let idle = DispatchStats {
            next_due_at: due,
            ..DispatchStats::default()
        }
        .dispatch_iteration();
        assert!(!idle.has_activity());
        assert!(!idle.failed_to_dispatch());
        assert_eq!(idle.next_due_at(), due);
        for busy in [
            DispatchStats {
                claimed: 1,
                ..DispatchStats::default()
            },
            DispatchStats {
                superseded: 1,
                next_due_at: due,
                ..DispatchStats::default()
            },
        ] {
            let iteration = busy.dispatch_iteration();
            assert!(iteration.has_activity());
            assert_eq!(iteration.next_due_at(), None);
        }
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

    #[test]
    fn mail_template_code_exposes_stable_storage_names() {
        assert_eq!(
            MailTemplateCode::RegisterActivation.as_str(),
            "register_activation"
        );
        assert_eq!(
            MailTemplateCode::ContactChangeConfirmation.as_str(),
            "contact_change_confirmation"
        );
        assert_eq!(MailTemplateCode::PasswordReset.as_str(), "password_reset");
        assert_eq!(
            MailTemplateCode::PasswordResetNotice.as_str(),
            "password_reset_notice"
        );
        assert_eq!(
            MailTemplateCode::ContactChangeNotice.as_str(),
            "contact_change_notice"
        );
        assert_eq!(
            MailTemplateCode::ExternalAuthEmailVerification.as_str(),
            "external_auth_email_verification"
        );
        assert_eq!(
            MailTemplateCode::LoginEmailCode.as_str(),
            "login_email_code"
        );
        assert_eq!(MailTemplateCode::UserInvitation.as_str(), "user_invitation");
    }

    #[test]
    fn mail_template_code_storage_names_fit_shared_schema() {
        let codes = [
            MailTemplateCode::RegisterActivation,
            MailTemplateCode::ContactChangeConfirmation,
            MailTemplateCode::PasswordReset,
            MailTemplateCode::PasswordResetNotice,
            MailTemplateCode::ContactChangeNotice,
            MailTemplateCode::ExternalAuthEmailVerification,
            MailTemplateCode::LoginEmailCode,
            MailTemplateCode::UserInvitation,
        ];

        for code in codes {
            assert!(
                code.as_str().len() <= 64,
                "mail template code `{}` exceeds shared schema length",
                code.as_str()
            );
        }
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
        assert!(MailOutboxStatus::Superseded.is_terminal());
        for status in [
            MailOutboxStatus::Pending,
            MailOutboxStatus::Processing,
            MailOutboxStatus::Retry,
            MailOutboxStatus::Sent,
            MailOutboxStatus::Failed,
            MailOutboxStatus::Superseded,
        ] {
            assert!(status.as_str().len() <= 16, "status column is 16 wide");
        }
        assert_eq!(MailOutboxStatus::Superseded.as_str(), "superseded");
    }

    #[test]
    fn send_policy_delay_cap_is_inclusive() {
        assert_eq!(MailSendPolicy::default(), MailSendPolicy::IMMEDIATE);
        assert_eq!(MailSendPolicy::IMMEDIATE.supersede(), MailSupersede::Never);
        assert_eq!(MailSendPolicy::IMMEDIATE.delay(), Duration::ZERO);
        let at_cap = MailSendPolicy::superseding(MAIL_SEND_DELAY_MAX).expect("the cap is allowed");
        assert_eq!(at_cap.delay(), MAIL_SEND_DELAY_MAX);
        assert_eq!(
            MailSendPolicy::superseding(MAIL_SEND_DELAY_MAX + Duration::from_nanos(1)),
            Err(MailSendDelayTooLong)
        );
        assert_eq!(
            MailSendPolicy::new(
                MAIL_SEND_DELAY_MAX + Duration::from_nanos(1),
                MailSupersede::Never
            ),
            Err(MailSendDelayTooLong)
        );
        assert_eq!(
            MailSendPolicy::superseding(Duration::ZERO)
                .expect("zero delay")
                .supersede(),
            MailSupersede::ReplaceUnsent
        );
    }

    #[derive(Debug)]
    struct NonCloneDispatchRow {
        id: i64,
        attempt_count: i32,
        template_code: String,
        to_address: String,
        to_name: Option<String>,
        correlation_id: Option<CorrelationId>,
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

        fn correlation_id(&self) -> Option<CorrelationId> {
            self.correlation_id.clone()
        }
    }

    #[tokio::test]
    async fn dispatch_mail_outbox_does_not_require_cloning_rows() {
        let delivered_payload_len = Arc::new(AtomicUsize::new(0));
        let delivered_payload_len_for_deliver = delivered_payload_len.clone();
        let sent_context = Arc::new(std::sync::Mutex::new(None::<MailOutboxDispatchContext>));
        let sent_context_for_hook = sent_context.clone();
        let config = MailOutboxDispatchConfig::new(
            20,
            60,
            1,
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
        );

        let stats = dispatch_mail_outbox(
            &config,
            |_batch_size, _stale_secs| async {
                Ok::<_, String>(vec![NonCloneDispatchRow {
                    id: 7,
                    attempt_count: 0,
                    template_code: "login_email_code".to_string(),
                    to_address: "operator@example.com".to_string(),
                    to_name: Some("Operator".to_string()),
                    correlation_id: Some(CorrelationId::parse("req-1").expect("valid id")),
                    payload_json: "x".repeat(4096),
                }])
            },
            |row: &NonCloneDispatchRow| {
                let id = row.id;
                async move {
                    // The claim token is what the outcome transitions receive back.
                    Ok::<_, String>(if id == 7 {
                        MailOutboxClaim::Claimed(format!("token-{id}"))
                    } else {
                        MailOutboxClaim::Skipped
                    })
                }
            },
            move |row| {
                let delivered_payload_len = delivered_payload_len_for_deliver.clone();
                async move {
                    delivered_payload_len.store(row.payload_json.len(), Ordering::SeqCst);
                    Ok::<_, String>("Subject".to_string())
                }
            },
            |token: &String, _attempt| {
                let matches = token == "token-7";
                async move { Ok::<_, String>(matches) }
            },
            |_token: &String, _attempt_count, _retry_delay_secs, _error_message| async {
                Ok::<_, String>(true)
            },
            |_token: &String, _attempt_count, _error_message| async { Ok::<_, String>(true) },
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
        assert_eq!(
            context.correlation_id.as_ref().map(CorrelationId::as_str),
            Some("req-1")
        );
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
                    Ok(true)
                }
            }
        })
        .await
        .expect("mark_sent should eventually succeed");

        assert!(updated);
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
                Err::<bool, _>("db down")
            }
        })
        .await
        .expect_err("mark_sent should fail");

        assert_eq!(error, "db down");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
