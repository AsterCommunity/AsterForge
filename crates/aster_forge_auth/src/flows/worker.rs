//! The deferred mail worker: [`DeferredMailWorker`].

use std::future::Future;
use std::sync::Arc;

use tokio::task::JoinSet;

use super::Inner;
use super::hooks::AccountHooks;

/// Requests delivered at once.
const CONCURRENCY: usize = 2;

/// Delivers the requests [`super::AccountFlows`] queues: [`Self::run`] it on the product's runtime
/// for the life of the process. Until it runs, and after it ends, every request is refused
/// ([`super::RequestRefused::WorkerStopped`]) alike.
#[must_use = "requests are refused until the worker runs"]
pub struct DeferredMailWorker<H: AccountHooks> {
    pub(super) inner: Arc<Inner<H>>,
}

impl<H: AccountHooks> std::fmt::Debug for DeferredMailWorker<H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredMailWorker")
            .finish_non_exhaustive()
    }
}

/// Stops the queue when the worker ends, however it ends (its future dropped included).
struct StopOnDrop<H: AccountHooks>(Arc<Inner<H>>);

impl<H: AccountHooks> Drop for StopOnDrop<H> {
    fn drop(&mut self) {
        self.0.queue.stop();
    }
}

impl<H: AccountHooks> DeferredMailWorker<H> {
    /// The worker's future: spawn it at once. Requests are accepted from this call on (not from
    /// the future's first poll), so a request right after the spawn is not refused, and a future
    /// never polled would accept requests it never delivers. It delivers
    /// requests, two at a time, each in its own task and its own transaction, until `shutdown`
    /// completes; then it refuses new requests, delivers those still waiting, and ends. A request
    /// whose delivery panics is logged and dropped; the worker goes on. Dropping the future
    /// stops the worker too: from then on every request is refused.
    ///
    /// What is lost: a request refused because the queue was full, a request dropped after three
    /// retries (a deadlock) or an error, and the waiting requests when the process is killed.
    /// None of them wrote anything or took any allowance; the user asks again.
    #[must_use = "spawn the worker's future at once: requests are accepted from this call on"]
    pub fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> impl Future<Output = ()> + Send + 'static {
        let started = self.inner.queue.start();
        match started {
            Some(refused_before) => {
                aster_forge_logging::info!(refused_before, "the deferred mail worker runs");
            }
            None => aster_forge_logging::error!("the deferred mail worker was already started"),
        }
        // Only the one worker of its flows stops the queue (a worker runs once: `run` takes it).
        let stop = started.is_some().then(|| StopOnDrop(self.inner));
        async move {
            let Some(stop) = stop else {
                return;
            };
            let inner = &stop.0;
            let mut shutdown = std::pin::pin!(shutdown);
            let mut running: JoinSet<()> = JoinSet::new();
            let mut stopping = false;
            loop {
                while running.len() < CONCURRENCY {
                    let Some(request) = inner.queue.pop() else {
                        break;
                    };
                    let inner = Arc::clone(inner);
                    running.spawn(async move { inner.deliver(request).await });
                }
                if stopping && running.is_empty() {
                    break;
                }
                tokio::select! {
                    () = &mut shutdown, if !stopping => {
                        stopping = true;
                        inner.queue.stop();
                    }
                    () = inner.queue.changed.notified(), if !stopping => {}
                    Some(joined) = running.join_next(), if !running.is_empty() => {
                        if let Err(error) = joined
                            && error.is_panic()
                        {
                            aster_forge_logging::error!(
                                "an account flow request panicked; it was dropped"
                            );
                        }
                    }
                }
            }
            aster_forge_logging::info!("the deferred mail worker stopped");
        }
    }
}
