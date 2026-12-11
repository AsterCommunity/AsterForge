//! The dispatch engine behind [`MailOutboxConsumer`](crate::MailOutboxConsumer): one claimed
//! row's delivery and outcome ([`process_claim`]), a sequential pass over the due rows
//! ([`dispatch_mail_outbox`], what a drain repeats) and the `mark_sent` retries.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use aster_forge_logging::{EscapedChain, Instrument as _};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;

use super::delivery::{ClaimEnd, ClaimSlot};
use super::retry;
use super::template_code::LoggedTemplateCode;
use super::{
    DispatchStats, MailOutboxClaim, MailOutboxDelivery, MailOutboxDeliveryFailureDecision,
    MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxDispatchRow, MailOutboxMark,
};
use crate::{MailDeliveryError, MailSender};

/// What processing a claim needs from outside the engine: the dispatcher's clock and outcome
/// marks (the store's) and the delivery and audit hooks (the product's). One implementation
/// serves the consumer's runner, its passes and its drain, so the paths cannot drift apart.
pub(crate) trait ClaimPorts<R, F> {
    /// A persistence error (listing, claiming, marking, reading the clock).
    type Error: std::error::Error + 'static;
    /// The product's delivery error; logged escaped at DEBUG only, never stored.
    type DeliverError: std::error::Error + 'static;

    /// The dispatcher's clock now: the claim's window left is recomputed from it right before
    /// the send.
    fn now(&self) -> Result<DateTime<Utc>, Self::Error>;

    /// Renders and sends the claimed row.
    fn deliver(
        &self,
        delivery: MailOutboxDelivery<R>,
    ) -> impl Future<Output = Result<(), Self::DeliverError>>;

    /// Marks the claimed row sent (`attempt` counts the `mark_sent` retries).
    fn mark_sent(
        &self,
        fence: F,
        attempt: usize,
    ) -> impl Future<Output = Result<MailOutboxMark, Self::Error>>;

    /// Schedules the claimed row for another attempt `delay_secs` from now.
    fn mark_retry(
        &self,
        fence: F,
        attempt_count: i32,
        delay_secs: i64,
        error_message: String,
    ) -> impl Future<Output = Result<MailOutboxMark, Self::Error>>;

    /// Marks the claimed row permanently failed.
    fn mark_failed(
        &self,
        fence: F,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = Result<MailOutboxMark, Self::Error>>;

    /// Records a sent mail, after its mark.
    fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) -> impl Future<Output = ()>;

    /// Records a mail that failed for good, after its mark.
    fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = ()>;
}

/// Runs one dispatch pass: lists the due rows, then claims and processes them one by one
/// ([`process_claim`]). A drain repeats it; the consumer claims and processes rows itself.
///
/// `list_claimable` receives the batch size and returns the rows that are due, and the
/// processing rows whose claim deadline has passed. `try_claim` receives a listed row and this
/// dispatcher's takeover window ([`MailOutboxDispatchConfig::processing_stale`] for `sender`'s
/// send timeout) and claims it only if it is still claimable and unchanged since it was listed,
/// recording the claim's deadline; `None` when another dispatcher got there first.
///
/// # Errors
///
/// Returns the persistence error when listing, claiming or an outcome mark fails.
#[cfg(any(test, feature = "runtime-component", feature = "test-support"))]
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's row, fence, ports and callbacks are, which the caller chooses"
)]
pub(crate) async fn dispatch_mail_outbox<R, F, P, List, ListFut, Claim, ClaimFut>(
    config: &MailOutboxDispatchConfig,
    sender: &Arc<dyn MailSender>,
    mut list_claimable: List,
    mut try_claim: Claim,
    ports: &P,
) -> Result<DispatchStats, P::Error>
where
    R: MailOutboxDispatchRow,
    F: Clone,
    P: ClaimPorts<R, F>,
    List: FnMut(u64) -> ListFut,
    ListFut: Future<Output = Result<Vec<R>, P::Error>>,
    Claim: FnMut(R, Duration) -> ClaimFut,
    ClaimFut: Future<Output = Result<Option<MailOutboxClaim<R, F>>, P::Error>>,
{
    let processing_stale = config.processing_stale(sender.send_timeout());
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
        if rows.is_empty() {
            // Every idle pass: TRACE only (P4, P6).
            aster_forge_logging::trace!("no mail outbox rows due");
            return Ok(stats);
        }
        for listed in rows {
        let listed_id = listed.id();
        let Some(claim) = try_claim(listed, processing_stale).await? else {
            aster_forge_logging::trace!(
                mail_outbox_id = listed_id,
                "mail outbox claim skipped because the row was claimed or changed since it was listed"
            );
            continue;
        };
        stats.merge(process_claim(config, sender, claim, ports).await?);
        }
        log_summary(stats, "pass");
        Ok(stats)
    }
    .instrument(dispatch_span.clone())
    .await
}

/// One summary line for a pass or a consumer's claimed rows: DEBUG when anything was claimed
/// (#100); each failure keeps its own WARN or ERROR line.
pub(crate) fn log_summary(stats: DispatchStats, scope: &'static str) {
    if stats.claimed > 0 {
        aster_forge_logging::debug!(
            claimed = stats.claimed,
            sent = stats.sent,
            retried = stats.retried,
            failed = stats.failed,
            claims_lost = stats.claims_lost,
            scope,
            "mail outbox rows processed"
        );
    }
}

/// Delivers one claimed row and records its outcome; returns the row's counters.
///
/// The delivery runs under `sender`'s send timeout ([`MailSender::send_timeout`]): one that runs
/// longer is abandoned (its future dropped) and handled as a failed attempt, so a dispatcher is
/// done with a row before its own claim deadline. A claim whose window left cannot cover the send
/// timeout is released unsent (a retry mark due at once, the attempt count unchanged).
///
/// `deliver` receives the claimed row as a [`MailOutboxDelivery`], renders the mail and sends it
/// with [`MailOutboxDelivery::send`]. Whether that delivery's `send` succeeded is the only basis
/// of success: once it succeeded the attempt counts as sent, even if `deliver` then fails or
/// times out; a `deliver` that returns `Ok(())` without sending is a failed attempt.
///
/// `mark_sent` (through [`retry_mark_sent`], every retry with the same fence), `mark_retry` and
/// `mark_failed` receive the claim's fence and write only while the row still carries it. A row
/// taken over by another dispatcher returns [`MailOutboxMark::ClaimLost`]: it counts in
/// [`DispatchStats::claims_lost`] and no outcome hook runs.
///
/// # Errors
///
/// Returns the persistence error when an outcome mark fails.
#[expect(
    clippy::too_many_lines,
    reason = "One claimed row's delivery, outcome marks and audit hooks form one fenced step."
)]
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's row, fence, ports and callbacks are, which the caller chooses"
)]
pub(crate) async fn process_claim<R, F, P>(
    config: &MailOutboxDispatchConfig,
    sender: &Arc<dyn MailSender>,
    claim: MailOutboxClaim<R, F>,
    ports: &P,
) -> Result<DispatchStats, P::Error>
where
    R: MailOutboxDispatchRow,
    F: Clone,
    P: ClaimPorts<R, F>,
{
    let send_timeout = sender.send_timeout();
    let processing_stale_ms =
        duration_to_u64_millis_saturating(config.processing_stale(send_timeout));
    let mut stats = DispatchStats::default();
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
            deadline,
        } = claim;
        stats.claimed = stats.claimed.saturating_add(1);
        // WARN and ERROR events repeat the row id: the DEBUG span is off at the default
        // INFO level, and an operator must find the row.
        let mail_outbox_id = context.id;

        // Test hook: the row is claimed and its delivery is about to start; whatever time passed
        // since the claim (a batch claimed ahead, a pooled connection) counts against it below.
        aster_forge_db::pause_point!("mail_outbox_delivery.before_send");
        // The window left now, right before the send: a send starts only when the rest of the
        // claim's window covers it, its `mark_sent` retries and a share of the margin for clock
        // skew, so no takeover can race it.
        let window_left = deadline
            .signed_duration_since(ports.now()?)
            .to_std()
            .unwrap_or_default();
        let needed = config.send_budget(send_timeout);
        if window_left < needed {
            // Another dispatcher may take the row over before a send started now and its marks
            // could end.
            let error_message = config.retry_policy.truncate_error(&format!(
                "mail outbox claim released unsent: {} ms of its takeover window were left, \
                 less than the {} ms a send and its marks need",
                window_left.as_millis(),
                needed.as_millis()
            ));
            aster_forge_logging::warn!(
                mail_outbox_id,
                window_left_ms = duration_to_u64_millis_saturating(window_left),
                needed_ms = duration_to_u64_millis_saturating(needed),
                "mail outbox claim released unsent: its takeover window cannot cover a send and its marks"
            );
            match ports
                .mark_retry(fence, context.attempt_count, 0, error_message)
                .await?
            {
                MailOutboxMark::Applied => {
                    stats.retried = stats.retried.saturating_add(1);
                }
                MailOutboxMark::ClaimLost => {
                    stats.claims_lost = stats.claims_lost.saturating_add(1);
                }
            }
            return Ok(());
        }

        // A fresh slot for this claim; the delivery holds the only other handle.
        let slot = ClaimSlot::default();
        let claim_end = ClaimEnd(slot.clone());
        let delivery = MailOutboxDelivery::new(row, Arc::clone(sender), slot);
        let outcome = tokio::time::timeout(send_timeout.get(), ports.deliver(delivery)).await;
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
                match retry_mark_sent(
                    context.id,
                    config.mark_sent_retry_delays_ms,
                    |_id, attempt| ports.mark_sent(fence.clone(), attempt),
                )
                .await
                {
                    Ok(MailOutboxMark::Applied) => {
                        stats.sent = stats.sent.saturating_add(1);
                        let attempt_count = context.delivery_attempt_count();
                        ports.on_sent(context, attempt_count, subject).await;
                    }
                    Ok(MailOutboxMark::ClaimLost) => {
                        stats.claims_lost = stats.claims_lost.saturating_add(1);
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
                    } => match ports
                        .mark_failed(fence, attempt_count, error_message.clone())
                        .await?
                    {
                        MailOutboxMark::Applied => {
                            stats.failed = stats.failed.saturating_add(1);
                            ports.on_failed(context, attempt_count, error_message).await;
                            aster_forge_logging::warn!(
                                mail_outbox_id,
                                permanent,
                                error = &error as &dyn std::error::Error,
                                "mail outbox delivery permanently failed"
                            );
                        }
                        MailOutboxMark::ClaimLost => {
                            stats.claims_lost = stats.claims_lost.saturating_add(1);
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
                    } => match ports.mark_retry(
                        fence,
                        attempt_count,
                        retry_delay_secs,
                        error_message,
                    )
                    .await?
                    {
                        MailOutboxMark::Applied => {
                            stats.retried = stats.retried.saturating_add(1);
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
                            stats.claims_lost = stats.claims_lost.saturating_add(1);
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
    Ok(stats)
}

/// Runs mail outbox dispatch passes until no rows are claimed or the configured drain limit is hit.
///
/// # Errors
///
/// Returns the dispatcher error from a drain round that does not complete successfully.
#[cfg(any(test, feature = "runtime-component"))]
pub(crate) async fn drain_mail_outbox<E, Dispatch, DispatchFut>(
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
/// retry is fenced on the same claim as the first attempt ([`process_claim`] passes the claim's
/// fence to every call); a mark that finds the claim lost returns
/// [`MailOutboxMark::ClaimLost`], which ends the retries.
///
/// # Errors
///
/// Returns the final persistence error after every configured mark-sent retry fails.
pub(crate) async fn retry_mark_sent<F, Fut, E>(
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
    for (attempt, delay_ms) in (1_usize..).zip(retry_delays_ms) {
        if *delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }

        match mark_sent(id, attempt).await {
            Ok(mark) => {
                aster_forge_logging::trace!(
                    mark_attempt = attempt,
                    outcome = mark.as_str(),
                    "marked mail outbox row as sent"
                );
                return Ok(mark);
            }
            Err(error) => {
                // The last failure is returned, and the dispatcher reports it at ERROR (P1).
                let attempts_left = retry_delays_ms.len().saturating_sub(attempt);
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
        None => mark_sent(id, retry_delays_ms.len().saturating_add(1)).await,
    }
}
