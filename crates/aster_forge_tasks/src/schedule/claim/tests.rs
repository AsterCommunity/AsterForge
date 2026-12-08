//! Which store calls a tick makes for its claim.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_db::clock::Clock;
use aster_forge_logging::FailureEdge;
use aster_forge_utils::time::ManualClock;
use tokio_util::sync::CancellationToken;

use super::super::tests::{owner, test_key, test_start};
use super::super::{ScheduledTaskClaimRenewal, ScheduledTaskCompletion};
use super::{
    ScheduledPeriodicTask, ScheduledTaskCatalogEntry, ScheduledTaskClaim,
    ScheduledTaskClaimRequest, ScheduledTaskStore, claim_firing,
};
use crate::RecordedTaskHooks;

/// A catalog of one task that records the calls it gets.
#[derive(Clone)]
struct Catalog {
    state: Arc<Mutex<CatalogState>>,
    clock: Clock,
}

#[derive(Default)]
struct CatalogState {
    present: bool,
    due: bool,
    ensure_fails: bool,
    calls: Vec<&'static str>,
}

impl Catalog {
    fn state(&self) -> std::sync::MutexGuard<'_, CatalogState> {
        self.state.lock().expect("catalog state")
    }

    fn take_calls(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.state().calls)
    }
}

#[async_trait::async_trait]
impl ScheduledTaskStore for Catalog {
    type Error = std::io::Error;

    fn clock(&self) -> &Clock {
        &self.clock
    }

    async fn ensure_scheduled_task(
        &self,
        _: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<bool, Self::Error> {
        let mut state = self.state();
        state.calls.push("ensure");
        if state.ensure_fails {
            return Err(std::io::Error::other("catalog unavailable"));
        }
        let added = !state.present;
        if added {
            state.present = true;
            state.due = true;
        }
        Ok(added)
    }

    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> Result<Option<ScheduledTaskClaim>, Self::Error> {
        let mut state = self.state();
        state.calls.push("claim");
        Ok((state.present && state.due).then(|| ScheduledTaskClaim {
            key: request.key.clone(),
            owner_id: request.owner_id.clone(),
            scheduled_at: test_start(),
            claimed_at: test_start(),
            claim_expires_at: test_start(),
        }))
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

/// The row is ensured on the runner's first tick, until that succeeds. A due tick after it is one
/// claim. A declined one ensures the row again, and a row that was gone is claimed in that tick.
#[tokio::test]
async fn the_catalog_row_is_ensured_at_the_start_and_after_a_declined_claim() {
    let catalog = Catalog {
        state: Arc::default(),
        clock: Clock::new(Arc::new(ManualClock::new(test_start()))),
    };
    let task = ScheduledPeriodicTask {
        name: "cleanup",
        key: test_key(),
        display_name: "Cleanup",
        owner_id: owner("runtime-a"),
        claim_ttl: Duration::from_secs(30),
        interval_fn: |(): &()| Duration::from_secs(5),
        jitter_cap: None,
        shutdown_token: CancellationToken::new(),
        state: (),
        store: catalog.clone(),
        hooks: RecordedTaskHooks::new(
            |()| async { "ok" },
            |_| "panic",
            |(), _name: &str, _claim, _started_at, _finished_at, _outcome| async {},
        ),
    };
    let failures = FailureEdge::new();
    let mut catalogued = false;

    catalog.state().ensure_fails = true;
    claim_firing(&task, &mut catalogued, &failures)
        .await
        .expect_err("the first ensure failed");
    assert_eq!(catalog.take_calls(), ["ensure"]);
    catalog.state().ensure_fails = false;

    for (tick, present, due, claimed, calls) in [
        ("first", false, false, true, &["ensure", "claim"][..]),
        ("due", true, true, true, &["claim"]),
        ("not due", true, false, false, &["claim", "ensure"]),
        (
            "row gone",
            false,
            false,
            true,
            &["claim", "ensure", "claim"],
        ),
    ] {
        {
            let mut state = catalog.state();
            state.present = present;
            state.due = due;
        }
        let claim = claim_firing(&task, &mut catalogued, &failures)
            .await
            .expect("the tick decides");
        assert_eq!(claim.is_some(), claimed, "{tick}");
        assert_eq!(catalog.take_calls(), calls, "{tick}");
    }
}
