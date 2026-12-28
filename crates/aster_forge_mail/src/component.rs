//! The mail outbox runtime component (#605): [`MailOutboxConsumer::component`].
//!
//! Products own the handler (rendering, the sender, the sent and failed audits). Forge owns the
//! lifecycle: it runs the consumer, stops its claiming at shutdown, joins the running deliveries,
//! and then sends what is due with one drain, before the components that follow mail (the audit
//! shutdown record, the database close) shut down.

use aster_forge_runtime::{
    Registration, RuntimeComponentBundle, RuntimeComponentKind, RuntimeComponentRegistry,
};
use aster_forge_tasks::{BackgroundTaskComponent, TaskConsumerConfig, TaskRuntimeStatus};

use crate::{MAIL_OUTBOX_COMPONENT, MailOutboxConsumer, MailOutboxHandler};

/// Stable shutdown phase name of the mail outbox drain, after the consumer stopped.
pub const MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE: &str = "mail_outbox_drain";

/// The mail outbox as one runtime component, [`MAIL_OUTBOX_COMPONENT`]: made by
/// [`MailOutboxConsumer::component`].
///
/// Its shutdown, after every component in `after` (the background task groups, which may still
/// enqueue mail):
///
/// 1. the consumer's runner, which stopped claiming when the service stopped, finishes or
///    cancels its running deliveries within `config`'s budget and is joined (phase
///    `background_tasks`, as in any [`BackgroundTaskComponent`]). A delivery still running when
///    the budget ends is cancelled; its row stays claimed until its takeover window passes, and
///    the next process (or this one's drain, once due) takes it over under a new fence;
/// 2. [`MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE`] sends what is due, pass after pass
///    (the consumer's own drain); a failed drain fails the phase, and the rows stay due for
///    the next process.
///
/// Name [`MAIL_OUTBOX_COMPONENT`] among the dependencies of whatever must follow the mail: the
/// audit component (so the sent and failed audits come before its shutdown record) and the
/// database.
#[must_use = "a component does nothing until it is registered"]
pub struct MailOutboxComponent<H> {
    consumer: MailOutboxConsumer<H>,
    runner: BackgroundTaskComponent,
    status: TaskRuntimeStatus,
    after: &'static [&'static str],
}

impl<H: MailOutboxHandler + 'static> MailOutboxConsumer<H> {
    /// This consumer as the runtime component [`MAIL_OUTBOX_COMPONENT`]: Forge runs it with
    /// `config`'s shutdown budget, stops its claiming at shutdown, and drains it, after every
    /// component in `after` (`&[]` for none). See [`MailOutboxComponent`].
    ///
    /// Build the transaction's [`MailOutboxWake`](crate::MailOutboxWake) from [`Self::wakeup`];
    /// its commit boundary wakes the runner.
    pub fn component(
        &self,
        config: TaskConsumerConfig,
        after: &'static [&'static str],
    ) -> MailOutboxComponent<H> {
        let runner = BackgroundTaskComponent::new(MAIL_OUTBOX_COMPONENT).consumer(
            crate::outbox::store::consumer::OutboxRunner(self.clone()),
            config,
        );
        // The group has exactly this one consumer, so exactly one status.
        let status = runner.consumer_statuses().swap_remove(0);
        MailOutboxComponent {
            consumer: self.clone(),
            runner,
            status,
            after,
        }
    }
}

impl<H> MailOutboxComponent<H> {
    /// The status of the consumer's runner, for the product's role health; every clone reads
    /// the same runner.
    #[must_use]
    pub fn status(&self) -> TaskRuntimeStatus {
        self.status.clone()
    }
}

/// Registers the drain after the runner's phase, on the same component.
fn register_drain<H: MailOutboxHandler + 'static>(
    registry: &mut RuntimeComponentRegistry,
    consumer: MailOutboxConsumer<H>,
    after: &'static [&'static str],
) {
    registry
        .component(MAIL_OUTBOX_COMPONENT)
        .kind(RuntimeComponentKind::Mail)
        .depends_on_all(after)
        .shutdown_once(
            MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE,
            None,
            consumer,
            |consumer| async move {
                aster_forge_db::pause_point!("mail_outbox_drain.before");
                consumer.drain().await?;
                Ok(())
            },
        );
}

/// The consumer's runner stops claiming on the registry's shutdown token, the runtime's.
impl<H: MailOutboxHandler + 'static> RuntimeComponentBundle for MailOutboxComponent<H> {
    fn register(self, registry: &mut RuntimeComponentRegistry, _: Registration) {
        let Self {
            consumer,
            runner,
            after,
            ..
        } = self;
        registry.register_bundle(runner);
        register_drain(registry, consumer, after);
    }
}
