//! What a scheduled task's ticks log (#294): store failures edge-triggered per task, claim
//! decisions at DEBUG, all inside the `scheduled_task` span.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use tokio_util::sync::CancellationToken;

use super::tests::{owner, test_start};
use super::{
    ScheduledPeriodicTask, ScheduledTaskCatalogEntry, ScheduledTaskClaim,
    ScheduledTaskClaimRenewal, ScheduledTaskClaimRequest, ScheduledTaskCompletion,
    ScheduledTaskStore, run_scheduled_periodic_task,
};
use crate::{RecordedTaskHooks, ScheduledTaskKey, ScheduledTaskName};
use aster_forge_utils::reverse_dns::ReverseDns;

const FAILED: &str = "scheduled task tick failed; retrying next tick";

/// Fails the first three claims, declines the fourth and cancels the runtime with it.
#[derive(Clone)]
struct FlakyStore {
    claims: Arc<AtomicUsize>,
    shutdown: CancellationToken,
    clock: aster_forge_db::clock::Clock,
}

#[async_trait::async_trait]
impl ScheduledTaskStore for FlakyStore {
    type Error = std::io::Error;

    fn clock(&self) -> &aster_forge_db::clock::Clock {
        &self.clock
    }

    async fn ensure_scheduled_task(
        &self,
        _: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }

    async fn claim_scheduled_task(
        &self,
        _: ScheduledTaskClaimRequest<'_>,
    ) -> Result<Option<ScheduledTaskClaim>, Self::Error> {
        if self.claims.fetch_add(1, Ordering::SeqCst) < 3 {
            return Err(std::io::Error::other("schedule store unavailable"));
        }
        self.shutdown.cancel();
        Ok(None)
    }

    async fn renew_scheduled_task_claim(
        &self,
        _: ScheduledTaskClaimRenewal<'_>,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn release_scheduled_task_claim(
        &self,
        _: &ScheduledTaskClaim,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn complete_scheduled_task(
        &self,
        _: ScheduledTaskCompletion,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

#[tokio::test(start_paused = true)]
async fn tick_failures_warn_once_per_task_and_recovery_logs_info() {
    let shutdown = CancellationToken::new();
    let store = FlakyStore {
        claims: Arc::new(AtomicUsize::new(0)),
        shutdown: shutdown.clone(),
        clock: aster_forge_db::clock::Clock::new(Arc::new(
            aster_forge_utils::time::ManualClock::new(test_start()),
        )),
    };
    let logs = CapturedLogs::new();
    logs.capture_future(run_scheduled_periodic_task(ScheduledPeriodicTask {
        name: "cleanup",
        key: ScheduledTaskKey::new(
            ReverseDns::new("com.astercosm.test"),
            ScheduledTaskName::new("cleanup"),
        ),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: Duration::from_secs(30),
        interval_fn: |(): &()| Duration::from_secs(1),
        jitter_cap: None,
        shutdown_token: shutdown,
        state: (),
        store: store.clone(),
        hooks: RecordedTaskHooks::new(
            |()| async { "ok" },
            |_| "panic",
            |(), _name: &str, _claim, _started_at, _finished_at, _outcome| async {},
        ),
    }))
    .await;
    assert_eq!(store.claims.load(Ordering::SeqCst), 4);

    let events = logs.events();
    let failures = events
        .iter()
        .filter(|event| event.message == FAILED)
        .collect::<Vec<_>>();
    assert_eq!(
        failures.iter().map(|event| event.level).collect::<Vec<_>>(),
        [Level::Warn, Level::Debug, Level::Debug],
        "{}",
        logs.text()
    );
    assert!(
        failures
            .iter()
            .all(|event| event.field("operation") == Some("claim"))
    );
    let recovered = events
        .iter()
        .filter(|event| event.message == "scheduled task store calls recovered")
        .collect::<Vec<_>>();
    assert_eq!(recovered.len(), 1, "{}", logs.text());
    assert_eq!(recovered[0].level, Level::Info);
    let declined = events
        .iter()
        .find(|event| event.field("decision") == Some("declined"))
        .expect("the declined claim is logged");
    assert_eq!(declined.level, Level::Debug);
    assert!(
        events.iter().all(
            |event| event.spans.iter().any(|span| span.name == "scheduled_task"
                && span.fields.contains(&("task", "cleanup".to_owned())))
        ),
        "{}",
        logs.text()
    );
}
