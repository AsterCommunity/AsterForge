//! The outbox's dispatcher: a [`TaskConsumer`] over [`MailOutboxStore`] (#452, #100).
//!
//! Products run it with `aster_forge_tasks::run_task_consumer`, as they run their background
//! task lanes: capacity-bounded concurrent sending, a wakeup when a mail is enqueued, and idle
//! backoff between polls when nothing is due. [`MailOutboxConsumer::drain`] sends what is due at
//! shutdown.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_tasks::{TaskConsumer, TaskDispatchOutcome, TaskWakeup};
use tokio_util::sync::CancellationToken;

use super::entity::Model;
use super::{ClaimFence, MailOutboxEntry, MailOutboxStore, MailOutboxStoreError};
use crate::MailSender;
use crate::outbox::{
    DispatchStats, MailOutboxClaim, MailOutboxDelivery, MailOutboxDispatchConfig,
    MailOutboxDispatchContext, MailOutboxDispatchRow as _, dispatch_mail_outbox, drain_mail_outbox,
    log_summary, process_claim,
};

/// How many mails one process sends at once by default ([`MailOutboxHandler::concurrency`]).
pub const DEFAULT_MAIL_OUTBOX_CONCURRENCY: usize = 4;

/// How long an idle dispatcher waits at most before it looks for due mail again, by default
/// ([`MailOutboxHandler::poll_interval`]): the floor of a retry's latency, since an enqueue
/// wakes the dispatcher at once.
pub const DEFAULT_MAIL_OUTBOX_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// The longest idle backoff by default ([`MailOutboxHandler::idle_max_interval`]).
pub const DEFAULT_MAIL_OUTBOX_IDLE_MAX_INTERVAL: Duration = Duration::from_mins(5);

/// What the product gives the mail outbox dispatcher: the sender, the delivery of one claimed
/// row (rendering the mail and sending it), the sent and failed audits, and the dispatcher's
/// pace. Every method may read the product's runtime settings, which the consumer asks again
/// on every claim and every idle wait.
pub trait MailOutboxHandler: Send + Sync {
    /// The product's delivery error (rendering, its settings). The dispatcher logs it at DEBUG
    /// only, its chain escaped, and never stores it: it may hold personal data.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The sender every delivery sends through. Its send timeout bounds each delivery and sets
    /// the takeover window ([`MailOutboxDispatchConfig::processing_stale`]).
    fn sender(&self) -> Arc<dyn MailSender>;

    /// Renders the claimed row's mail and sends it with [`MailOutboxDelivery::send`]. Only a
    /// successful `send` of this delivery marks the row sent: a delivery that returns `Ok(())`
    /// without sending is a failed attempt, and one that fails after sending still counts as
    /// sent.
    fn deliver(
        &self,
        delivery: MailOutboxDelivery<MailOutboxEntry>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Records a sent mail (the product's audit), after the row was marked sent. `attempt_count`
    /// counts this attempt; `subject` is the sent subject.
    fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) -> impl Future<Output = ()> + Send;

    /// Records a mail that failed for good (the product's audit), after the row was marked
    /// failed. `error_message` is the stored, truncated error.
    fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = ()> + Send;

    /// How many mails this process sends at once; zero pauses sending.
    fn concurrency(&self) -> usize {
        DEFAULT_MAIL_OUTBOX_CONCURRENCY
    }

    /// The longest wait before looking for due mail when nothing woke the dispatcher.
    fn poll_interval(&self) -> Duration {
        DEFAULT_MAIL_OUTBOX_POLL_INTERVAL
    }

    /// The longest idle backoff: consecutive idle polls back off from
    /// [`Self::poll_interval`] up to this.
    fn idle_max_interval(&self) -> Duration {
        DEFAULT_MAIL_OUTBOX_IDLE_MAX_INTERVAL
    }
}

/// The mail outbox dispatcher (#452): a [`TaskConsumer`] that claims due rows of
/// [`MailOutboxStore`] and delivers them through a [`MailOutboxHandler`].
///
/// Run it with `aster_forge_tasks::run_task_consumer`. Each claim is one fenced statement and
/// each outcome one more, so a mail costs about two round trips besides its share of the
/// listing. The runner sends up to [`MailOutboxHandler::concurrency`] mails at once, wakes when
/// the [`TaskWakeup`] given here is notified, and otherwise polls with idle backoff
/// ([`MailOutboxHandler::poll_interval`] up to [`MailOutboxHandler::idle_max_interval`]). The
/// product notifies that wakeup after a transaction that enqueued mail commits
/// ([`MailOutboxStore::create_in`]); a wakeup is an optimization, never a prerequisite: polling
/// finds every due row, and a notification never reaches another process (cross-instance
/// wakeups are #99).
///
/// The claim, delivery and outcome rules are the outbox's: a claim records its own takeover
/// deadline and is released unsent when its window left cannot cover the send timeout, the
/// claim's own send record decides success, and every mark is fenced on the claim
/// ([`MailOutboxDispatchConfig`]). A claim the runner never started is released at once with its
/// attempt count unchanged. A started send is not cancelled at shutdown: it ends within the send
/// timeout.
pub struct MailOutboxConsumer<H> {
    inner: Arc<Inner<H>>,
}

struct Inner<H> {
    store: MailOutboxStore,
    config: MailOutboxDispatchConfig,
    handler: H,
    wakeup: TaskWakeup,
}

impl<H> Clone for MailOutboxConsumer<H> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<H> std::fmt::Debug for MailOutboxConsumer<H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MailOutboxConsumer")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

/// A row the [`MailOutboxConsumer`] claimed and has not processed yet: its
/// [`TaskConsumer::Task`]. Only the consumer makes and uses one.
pub struct MailOutboxClaimed(MailOutboxClaim<Model, ClaimFence>);

impl std::fmt::Debug for MailOutboxClaimed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MailOutboxClaimed")
            .field("id", &self.0.row.id)
            .finish_non_exhaustive()
    }
}

impl<H: MailOutboxHandler> MailOutboxConsumer<H> {
    /// The dispatcher of `store`'s rows: `config` is the outbox's (batch size, drain rounds,
    /// retry policy), `handler` the product's, and `wakeup` the signal the product notifies
    /// after an enqueue commits.
    #[must_use]
    pub fn new(
        store: MailOutboxStore,
        config: MailOutboxDispatchConfig,
        handler: H,
        wakeup: TaskWakeup,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                config,
                handler,
                wakeup,
            }),
        }
    }

    /// Sends the due rows at shutdown, one [pass](Self::dispatch_pass) after another, until a
    /// pass claims nothing or the config's `drain_max_rounds` passes ran. Stop the consumer's
    /// runner first.
    ///
    /// # Errors
    ///
    /// Returns the store error of the pass that failed (listing, a claim or an outcome mark).
    pub async fn drain(&self) -> Result<DispatchStats, MailOutboxStoreError> {
        drain_mail_outbox(&self.inner.config, || self.dispatch_pass()).await
    }

    /// One deterministic pass, for the shutdown [drain](Self::drain) and for tests: lists up to
    /// the config's batch size of due rows, then claims and sends them one by one, with the
    /// runner's claim, delivery and outcome rules. Production sends through
    /// `run_task_consumer`, never a loop of passes.
    ///
    /// # Errors
    ///
    /// Returns the store error when the listing, a claim or an outcome mark fails.
    pub async fn dispatch_pass(&self) -> Result<DispatchStats, MailOutboxStoreError> {
        let Inner {
            store,
            config,
            handler,
            ..
        } = &*self.inner;
        let sender = handler.sender();
        dispatch_mail_outbox(
            config,
            &sender,
            |limit| store.list_due(limit),
            |listed, window| store.try_claim(listed, window),
            |delivery: MailOutboxDelivery<Model>| {
                handler.deliver(delivery.map(MailOutboxEntry::from))
            },
            |fence, _attempt| store.mark_sent_now(fence),
            |fence, attempt_count, delay_secs, error_message| async move {
                store
                    .mark_retry_in(fence, attempt_count, delay_secs, &error_message)
                    .await
            },
            |fence, attempt_count, error_message| async move {
                store
                    .mark_failed_now(fence, attempt_count, &error_message)
                    .await
            },
            |context, attempt_count, subject| handler.on_sent(context, attempt_count, subject),
            |context, attempt_count, error_message| {
                handler.on_failed(context, attempt_count, error_message)
            },
        )
        .await
    }
}

#[async_trait::async_trait]
impl<H: MailOutboxHandler + 'static> TaskConsumer for MailOutboxConsumer<H> {
    type Task = MailOutboxClaimed;
    type Error = MailOutboxStoreError;

    fn concurrency(&self) -> usize {
        self.inner.handler.concurrency()
    }

    fn poll_interval(&self) -> Duration {
        self.inner.handler.poll_interval()
    }

    fn idle_max_interval(&self) -> Duration {
        self.inner.handler.idle_max_interval()
    }

    fn name(&self) -> &'static str {
        "mail_outbox"
    }

    fn wakeup(&self) -> &TaskWakeup {
        &self.inner.wakeup
    }

    fn error_kind(&self, error: &Self::Error) -> &'static str {
        match error {
            MailOutboxStoreError::Clock(_) => "clock",
            _ => "database",
        }
    }

    async fn claim(&self, available: usize) -> Result<Vec<Self::Task>, Self::Error> {
        let Inner {
            store,
            config,
            handler,
            ..
        } = &*self.inner;
        let limit = u64::try_from(available)
            .unwrap_or(u64::MAX)
            .min(config.batch_size);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let window = config.processing_stale(handler.sender().send_timeout());
        let mut claimed = Vec::new();
        for listed in store.list_due(limit).await? {
            if let Some(claim) = store.try_claim(listed, window).await? {
                claimed.push(MailOutboxClaimed(claim));
            }
        }
        Ok(claimed)
    }

    async fn execute(
        &self,
        task: Self::Task,
        _cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, Self::Error> {
        let Inner {
            store,
            config,
            handler,
            ..
        } = &*self.inner;
        let sender = handler.sender();
        let stats = process_claim(
            config,
            &sender,
            task.0,
            &mut |delivery: MailOutboxDelivery<Model>| {
                handler.deliver(delivery.map(MailOutboxEntry::from))
            },
            &mut |fence, _attempt| store.mark_sent_now(fence),
            &mut |fence, attempt_count, delay_secs, error_message: String| async move {
                store
                    .mark_retry_in(fence, attempt_count, delay_secs, &error_message)
                    .await
            },
            &mut |fence, attempt_count, error_message: String| async move {
                store
                    .mark_failed_now(fence, attempt_count, &error_message)
                    .await
            },
            &mut |context, attempt_count, subject| handler.on_sent(context, attempt_count, subject),
            &mut |context, attempt_count, error_message| {
                handler.on_failed(context, attempt_count, error_message)
            },
        )
        .await?;
        log_summary(stats, "consumer");
        Ok(TaskDispatchOutcome {
            canceled: 0,
            succeeded: stats.sent,
            retried: stats.retried,
            failed: stats.failed,
        })
    }

    async fn release_unstarted(&self, task: Self::Task) -> Result<(), Self::Error> {
        let MailOutboxClaim { row, fence, .. } = task.0;
        let error_message = self
            .inner
            .config
            .retry_policy
            .truncate_error("mail outbox claim released unstarted: the dispatcher stopped");
        // Due again at once, the attempt not counted: nothing was sent.
        let _mark = self
            .inner
            .store
            .mark_retry_in(fence, row.attempt_count(), 0, &error_message)
            .await?;
        Ok(())
    }
}

#[cfg(all(test, feature = "migrations"))]
pub(super) mod tests;
