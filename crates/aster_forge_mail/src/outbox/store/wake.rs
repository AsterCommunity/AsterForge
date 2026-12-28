//! The commit-boundary wake of a transaction that enqueued mail (#1010).

use aster_forge_db::transaction::{TransactionEffects, TransactionOutcome};
use aster_forge_tasks::TaskWakeup;

/// The outbox dispatcher's wake for one mail-enqueueing transaction: its
/// [`TransactionEffects`](aster_forge_db::transaction::TransactionEffects).
///
/// Build it from the wakeup the product's `MailOutboxConsumer` holds (a clone of
/// `MailOutboxConsumer::wakeup()`, feature `runtime-component`); a `TaskWakeup` made elsewhere
/// compiles but wakes no runner. Pass it to [`MailOutboxStore::create_in`](super::MailOutboxStore::create_in)
/// for every row the transaction enqueues, and hand the same value to the transaction's
/// boundary (`with_transaction_effects` or `with_transaction_effects_retrying`). The create arms
/// it once a row is written or already present; when the boundary finishes, the wake is
/// notified if the transaction committed or its commit outcome is unknown, matching the
/// outbox's contract, and nothing is notified for a transaction known to have rolled back.
///
/// The wake has the same shape in caller-transaction and deferred flows: whoever owns the
/// transaction boundary builds and finishes the wake. A product puts the wake in its
/// transaction's effects (as the effects value itself, or inside its own effects collector) and
/// passes `&mut MailOutboxWake` to the caller-transaction flows (`administer_in`,
/// `issue_invitation_in`, `send_email_code_in`); Forge's deferred flows build a fresh wake per
/// attempt inside `with_transaction_effects_retrying` and pass the boundary's
/// `&mut MailOutboxWake` down. The flow only arms the wake its caller owns.
///
/// The wake is only an optimization: polling finds every due row, and a notification never
/// reaches another process (cross-instance wakeups are #99).
#[derive(Debug)]
pub struct MailOutboxWake {
    wakeup: TaskWakeup,
    armed: bool,
}

impl MailOutboxWake {
    /// A wake for `wakeup`, the handle the product's `MailOutboxConsumer` was built with. Starts
    /// unarmed: only a successful [`MailOutboxStore::create_in`](super::MailOutboxStore::create_in)
    /// arms it.
    #[must_use]
    pub fn new(wakeup: TaskWakeup) -> Self {
        Self {
            wakeup,
            armed: false,
        }
    }

    /// Arms the wake for the transaction's commit boundary.
    pub(super) fn arm(&mut self) {
        self.armed = true;
    }
}

impl TransactionEffects for MailOutboxWake {
    fn finish(self, outcome: TransactionOutcome) -> impl std::future::Future<Output = ()> + Send {
        if self.armed && outcome.may_have_committed() {
            self.wakeup.notify();
        }
        std::future::ready(())
    }
}
