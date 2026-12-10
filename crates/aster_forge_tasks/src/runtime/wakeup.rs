//! Coalescing broadcast notifications for independently polling consumers.

use tokio::sync::watch;

/// Per-instance enqueue/configuration signal shared by any number of consumers.
///
/// Each runner subscribes before its startup claim. Unlike a shared `Notify::notify_one`,
/// a notification reaches every subscriber; unlike `notify_waiters`, a subscribed runner
/// retains an unread change while its claim is in flight. Repeated changes coalesce.
/// Durable storage and periodic polling remain authoritative, including across processes.
#[derive(Debug, Clone)]
pub struct TaskWakeup {
    sender: watch::Sender<()>,
    id: uuid::Uuid,
}

impl Default for TaskWakeup {
    fn default() -> Self {
        Self {
            sender: watch::channel(()).0,
            id: uuid::Uuid::new_v4(),
        }
    }
}

impl TaskWakeup {
    /// Notify after durable enqueue/configuration commit. No payload or credentials are stored.
    pub fn notify(&self) {
        self.sender.send_replace(());
        aster_forge_logging::trace!(
            wakeup_id = %self.id,
            subscribers = self.sender.receiver_count(),
            "task consumers notified"
        );
    }

    /// Test support (feature `test-support`, `[dev-dependencies]` only): an observer that
    /// reports what a runner subscribed now would see, so a product test can assert that its
    /// code woke consumers (for example the
    /// [`ensure_active_task`](crate::ensure_active_task) wake contract).
    ///
    /// Like a runner's subscription, it sees only notifications made after this call.
    ///
    /// ```
    /// use aster_forge_tasks::TaskWakeup;
    ///
    /// let wakeup = TaskWakeup::default();
    /// let mut observer = wakeup.observe();
    /// assert!(!observer.take());
    /// wakeup.notify();
    /// wakeup.notify();
    /// // Coalesced, as a runner sees them: one wake, then nothing new.
    /// assert!(observer.take());
    /// assert!(!observer.take());
    /// ```
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn observe(&self) -> WakeObserver {
        WakeObserver {
            receiver: self.subscribe(),
        }
    }

    #[cfg(any(test, feature = "runtime-component"))]
    pub(crate) fn id(&self) -> uuid::Uuid {
        self.id
    }

    #[cfg(any(test, feature = "runtime-component", feature = "test-support"))]
    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.sender.subscribe()
    }
}

/// Test support (feature `test-support`, `[dev-dependencies]` only): whether a [`TaskWakeup`]
/// was notified, as a subscribed runner would see it. Made by [`TaskWakeup::observe`].
#[cfg(feature = "test-support")]
#[derive(Debug)]
pub struct WakeObserver {
    receiver: watch::Receiver<()>,
}

#[cfg(feature = "test-support")]
impl WakeObserver {
    /// Whether the wakeup was notified since the observer was made or since the last `take`
    /// that returned `true`, and marks that seen. Coalesces like a runner: any number of
    /// notifications in between read as one `true`. A notification made before every
    /// [`TaskWakeup`] handle was dropped is still reported.
    pub fn take(&mut self) -> bool {
        self.receiver.borrow_and_update().has_changed()
    }
}

#[cfg(test)]
mod tests;
