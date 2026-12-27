//! The outbox's dispatcher: a [`TaskConsumer`] over [`MailOutboxStore`] (#452, #100).
//!
//! Products run it as its own runtime component (`MailOutboxConsumer::component`, feature
//! `runtime-component`), like a background task lane: capacity-bounded concurrent sending, a
//! wakeup when a mail is enqueued, and idle backoff between polls when nothing is due. At
//! shutdown the component stops the runner and drains what is due.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_tasks::TaskWakeup;
use aster_forge_tasks::{TaskConsumer, TaskDispatchOutcome};
use tokio_util::sync::CancellationToken;

use super::entity::Model;
use super::{ClaimFence, MailOutboxEntry, MailOutboxStore, MailOutboxStoreError};
use chrono::{DateTime, Utc};

use super::super::dispatch::ClaimPorts;
use crate::MailSender;
use crate::outbox::drain_mail_outbox;
use crate::outbox::{DispatchStats, dispatch_mail_outbox};
use crate::outbox::{
    MailOutboxClaim, MailOutboxDelivery, MailOutboxDispatchConfig, MailOutboxDispatchContext,
    MailOutboxMark,
};
use crate::outbox::{log_summary, process_claim};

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
    ///
    /// While mail is not configured (`MailDeliveryError::NotConfigured`), every claimed row fails
    /// as a transient error: it is retried with the retry policy's backoff and fails for good once
    /// its attempts run out. Keep the consumer paused (a [`Self::concurrency`] of zero) while the
    /// product knows mail is off, so rows wait instead of spending their attempts.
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
/// Run it as its own runtime component, `MailOutboxConsumer::component` (feature
/// `runtime-component`). Each claim is one fenced statement and
/// each outcome one more, so a mail costs about two round trips besides its share of the
/// listing. The runner sends up to [`MailOutboxHandler::concurrency`] mails at once, wakes when
/// its [`TaskWakeup`] ([`Self::wakeup`]) is notified, and otherwise polls with idle backoff
/// ([`MailOutboxHandler::poll_interval`] up to [`MailOutboxHandler::idle_max_interval`]). The
/// transaction that enqueues mail owns the wake: its [`MailOutboxWake`](super::MailOutboxWake)
/// is built from this consumer's wakeup, [`MailOutboxStore::create_in`] arms it, and the
/// transaction's effects boundary notifies it when the commit committed or its outcome is
/// unknown; a wakeup is an optimization, never a prerequisite: polling finds every due row,
/// and a notification never reaches another process (cross-instance wakeups are #99).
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
    /// retry policy) and `handler` the product's. The consumer owns its wakeup
    /// ([`Self::wakeup`]).
    #[must_use]
    pub fn new(store: MailOutboxStore, config: MailOutboxDispatchConfig, handler: H) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                config,
                handler,
                wakeup: TaskWakeup::default(),
            }),
        }
    }

    /// The wakeup of the dispatcher's runner, for building the
    /// [`MailOutboxWake`](super::MailOutboxWake) a mail-enqueueing transaction's effects own
    /// (`MailOutboxWake::new(consumer.wakeup().clone())`). The create arms it
    /// ([`MailOutboxStore::create_in`]) and its `finish` wakes the runner at the commit
    /// boundary. A handle made elsewhere (`TaskWakeup::default()`) compiles but wakes nothing:
    /// that mail then waits for the next poll. A notification never reaches another process
    /// either: polling finds every due row (cross-instance wakeups are #99).
    #[must_use]
    pub fn wakeup(&self) -> &TaskWakeup {
        &self.inner.wakeup
    }

    /// Sends the due rows at shutdown, one pass after another, until a pass claims nothing or
    /// the config's `drain_max_rounds` passes ran. Each pass lists up to the batch size of due
    /// rows, then claims and sends them one by one, with the runner's rules. The component's
    /// shutdown phase calls it after the runner stopped; product tests step the dispatcher with
    /// `dispatch_pass` (feature `test-support`) instead.
    ///
    /// # Errors
    ///
    /// Returns the store error of the pass that failed (listing, a claim or an outcome mark).
    pub(crate) async fn drain(&self) -> Result<DispatchStats, MailOutboxStoreError> {
        drain_mail_outbox(&self.inner.config, || self.pass()).await
    }

    /// One pass of a drain, for product tests that step the dispatcher (feature
    /// `test-support`, dev-dependencies only): production sends through the consumer's runner.
    ///
    /// # Errors
    ///
    /// Returns the store error when the listing, a claim or an outcome mark fails.
    #[cfg(feature = "test-support")]
    pub async fn dispatch_pass(&self) -> Result<DispatchStats, MailOutboxStoreError> {
        self.pass().await
    }

    /// One pass: what a drain repeats.
    pub(crate) async fn pass(&self) -> Result<DispatchStats, MailOutboxStoreError> {
        let Inner {
            store,
            config,
            handler,
            ..
        } = &*self.inner;
        dispatch_mail_outbox(
            config,
            &handler.sender(),
            |limit| store.list_due(limit),
            |listed, window| store.try_claim(listed, window),
            &self.ports(),
        )
        .await
    }

    /// The store and the handler as the engine's ports: the one set every path uses.
    fn ports(&self) -> StorePorts<'_, H> {
        StorePorts {
            store: &self.inner.store,
            handler: &self.inner.handler,
        }
    }
}

/// The engine's ports over the store's marks and clock and the product's handler.
struct StorePorts<'a, H> {
    store: &'a MailOutboxStore,
    handler: &'a H,
}

impl<H: MailOutboxHandler> ClaimPorts<Model, ClaimFence> for StorePorts<'_, H> {
    type Error = MailOutboxStoreError;
    type DeliverError = H::Error;

    fn now(&self) -> Result<DateTime<Utc>, MailOutboxStoreError> {
        self.store.now()
    }

    fn deliver(
        &self,
        delivery: MailOutboxDelivery<Model>,
    ) -> impl Future<Output = Result<(), H::Error>> {
        self.handler.deliver(delivery.map(MailOutboxEntry::from))
    }

    fn mark_sent(
        &self,
        fence: ClaimFence,
        _attempt: usize,
    ) -> impl Future<Output = Result<MailOutboxMark, MailOutboxStoreError>> {
        self.store.mark_sent_now(fence)
    }

    async fn mark_retry(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        delay_secs: i64,
        error_message: String,
    ) -> Result<MailOutboxMark, MailOutboxStoreError> {
        self.store
            .mark_retry_in(fence, attempt_count, delay_secs, &error_message)
            .await
    }

    async fn mark_failed(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        error_message: String,
    ) -> Result<MailOutboxMark, MailOutboxStoreError> {
        self.store
            .mark_failed_now(fence, attempt_count, &error_message)
            .await
    }

    fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) -> impl Future<Output = ()> {
        self.handler.on_sent(context, attempt_count, subject)
    }

    fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = ()> {
        self.handler
            .on_failed(context, attempt_count, error_message)
    }
}

/// The consumer as the [`TaskConsumer`] its component runs (#605 review): crate-private, so
/// [`MailOutboxConsumer::component`] is the only way to run the dispatcher, with its stop, join
/// and drain. A product cannot put the consumer into a `BackgroundTaskComponent` group of its own,
/// which would run it without the drain and under another component name.
pub(crate) struct OutboxRunner<H>(pub(crate) MailOutboxConsumer<H>);

impl<H> Clone for OutboxRunner<H> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<H: MailOutboxHandler + 'static> MailOutboxConsumer<H> {
    /// Test only (feature `test-support`): the dispatcher as a bare [`TaskConsumer`], so product
    /// and Forge tests can drive single claims and executions. Production runs it only through
    /// `component`.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn task_consumer(
        &self,
    ) -> impl TaskConsumer<Error = MailOutboxStoreError, Task: std::fmt::Debug> + 'static {
        OutboxRunner(self.clone())
    }
}

impl<H: MailOutboxHandler + 'static> TaskConsumer for OutboxRunner<H> {
    type Task = MailOutboxClaimed;
    type Error = MailOutboxStoreError;

    fn concurrency(&self) -> usize {
        self.0.inner.handler.concurrency()
    }

    fn poll_interval(&self) -> Duration {
        self.0.inner.handler.poll_interval()
    }

    fn idle_max_interval(&self) -> Duration {
        self.0.inner.handler.idle_max_interval()
    }

    fn name(&self) -> &'static str {
        "mail_outbox"
    }

    fn wakeup(&self) -> &TaskWakeup {
        self.0.wakeup()
    }

    fn error_kind(&self, error: &Self::Error) -> &'static str {
        match error {
            MailOutboxStoreError::Clock(_) => "clock",
            MailOutboxStoreError::InvalidEntry { .. }
            | MailOutboxStoreError::InvalidIdempotencyKey(_)
            | MailOutboxStoreError::IdempotencyConflict
            | MailOutboxStoreError::AfterInsert(_)
            | MailOutboxStoreError::Database(_) => "database",
        }
    }

    async fn claim(&self, available: usize) -> Result<Vec<Self::Task>, Self::Error> {
        let Inner {
            store,
            config,
            handler,
            ..
        } = &*self.0.inner;
        let limit = u64::try_from(available)
            .unwrap_or(u64::MAX)
            .min(config.batch_size);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let window = config.processing_stale(handler.sender().send_timeout());
        let mut claimed = Vec::new();
        let listed = store.list_due(limit).await?;
        for row in listed {
            match store.try_claim(row, window).await {
                Ok(Some(claim)) => claimed.push(claim),
                Ok(None) => {}
                Err(error) => {
                    // The runner never sees this batch: release what it already claimed, so
                    // those rows are due again now instead of waiting out their windows.
                    for claim in claimed {
                        if let Err(release) = store.release_unstarted(claim.fence).await {
                            aster_forge_logging::warn!(
                                mail_outbox_id = claim.row.id,
                                error = &release as &dyn std::error::Error,
                                "a claimed mail outbox row could not be released after a failed claim; it waits for its takeover window"
                            );
                        }
                    }
                    return Err(error);
                }
            }
        }
        Ok(claimed.into_iter().map(MailOutboxClaimed).collect())
    }

    async fn execute(
        &self,
        task: Self::Task,
        _cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, Self::Error> {
        let stats = process_claim(
            &self.0.inner.config,
            &self.0.inner.handler.sender(),
            task.0,
            &self.0.ports(),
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
        // Due again at once, its attempt count and last error unchanged: nothing was attempted.
        let _mark = self.0.inner.store.release_unstarted(task.0.fence).await?;
        Ok(())
    }
}

#[cfg(all(test, feature = "migrations"))]
pub(super) mod tests;
