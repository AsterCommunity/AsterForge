//! What the lease supervisor logs (#294): its `runtime_lease` span, edge-triggered acquisition
//! failures and the workload's exit reason.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::node;
use crate::lease::supervisor::{
    FencedWrite, RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseFence,
    RuntimeLeaseOwner, runtime_lease_expires_at,
};

const FAILED: &str = "runtime lease acquisition failed; retrying after the standby interval";

/// An acquired lease for `claim` at `generation`, dated from the Unix epoch: the supervisor reads
/// no expiry from it.
fn acquired(claim: &RuntimeLeaseClaim<'_>, generation: i64) -> RuntimeLeaseAcquire {
    RuntimeLeaseAcquire::Acquired {
        owner: RuntimeLeaseOwner {
            lease_id: claim.lease_id.clone(),
            owner_id: claim.owner_id.clone(),
            generation,
            expires_at: runtime_lease_expires_at(chrono::DateTime::UNIX_EPOCH, claim.ttl),
        },
    }
}

#[derive(Debug)]
struct Unavailable;
impl fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("lease store unavailable")
    }
}
impl std::error::Error for Unavailable {}

/// Fails the first `failures` acquisitions, then grants generation 7.
struct FlakyStore {
    failures: usize,
    attempts: AtomicUsize,
}

#[async_trait::async_trait]
impl crate::lease::supervisor::RuntimeLeaseStore for Arc<FlakyStore> {
    type Error = Unavailable;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Unavailable> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) < self.failures {
            Err(Unavailable)
        } else {
            Ok(acquired(&claim, 7))
        }
    }

    async fn renew(&self, _: &RuntimeLeaseFence, _: Duration) -> Result<FencedWrite, Unavailable> {
        Ok(FencedWrite::Applied)
    }

    async fn release(&self, _: &RuntimeLeaseFence) -> Result<(), Unavailable> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn acquisition_failures_warn_once_and_lease_events_run_in_the_lease_span() {
    let store = Arc::new(FlakyStore {
        failures: 3,
        attempts: AtomicUsize::new(0),
    });
    let config = RuntimeLeaseConfig::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.test.scheduler"),
        node('a'),
    )
    .ttl(Duration::from_secs(30))
    .renew_interval(Duration::from_secs(10))
    .standby_retry_interval(Duration::from_secs(1));
    let shutdown = CancellationToken::new();
    let started = Arc::new(Notify::new());
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        let workload_started = started.clone();
        tokio::join!(
            crate::lease::supervisor::supervise(
                store.clone(),
                config,
                shutdown.clone(),
                move |_, _| workload_started.notify_one(),
                |()| async {},
            ),
            async {
                started.notified().await;
                shutdown.cancel();
            }
        );
    })
    .await;

    let events = logs.events();
    let failures = events
        .iter()
        .filter(|event| event.message == FAILED)
        .map(|event| event.level)
        .collect::<Vec<_>>();
    assert_eq!(
        failures,
        [Level::Warn, Level::Debug, Level::Debug],
        "{}",
        logs.text()
    );
    let recovered = events
        .iter()
        .filter(|event| event.message == "runtime lease acquisition recovered")
        .collect::<Vec<_>>();
    assert_eq!(recovered.len(), 1, "{}", logs.text());
    assert_eq!(recovered[0].level, Level::Info);

    let acquired = events
        .iter()
        .find(|event| event.message == "runtime lease acquired")
        .expect("the acquisition is logged");
    assert_eq!(acquired.level, Level::Info);
    assert_eq!(acquired.spans.len(), 1, "{acquired:?}");
    assert_eq!(acquired.spans[0].name, "runtime_lease");
    let span = &acquired.spans[0].fields;
    for (name, value) in [
        ("lease_id", "com.astercosm.test.scheduler".to_owned()),
        ("owner_id", node('a').to_string()),
        ("generation", "7".to_owned()),
    ] {
        assert!(
            span.contains(&(name, value.clone())),
            "{name}={value} in {span:?}"
        );
    }
    assert!(
        events.iter().all(
            |event| event.spans.iter().any(|span| span.name == "runtime_lease")
                && event.field("lease_id").is_none()
                && event.field("owner_id").is_none()
        ),
        "every event is framed and none repeats the span's fields: {}",
        logs.text()
    );

    let stopped = events
        .iter()
        .find(|event| event.message == "runtime lease workload stopped")
        .expect("the exit is logged");
    assert_eq!(stopped.level, Level::Debug);
    assert_eq!(stopped.field("exit"), Some("shutdown"));
}

/// Fails the first `failures` renewals, then keeps the lease.
struct RenewFailures {
    failures: usize,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl crate::lease::supervisor::RuntimeLeaseStore for Arc<RenewFailures> {
    type Error = Unavailable;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Unavailable> {
        Ok(acquired(&claim, 1))
    }

    async fn renew(&self, _: &RuntimeLeaseFence, _: Duration) -> Result<FencedWrite, Unavailable> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.failures {
            Err(Unavailable)
        } else {
            Ok(FencedWrite::Applied)
        }
    }

    async fn release(&self, _: &RuntimeLeaseFence) -> Result<(), Unavailable> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn renewal_failures_warn_once_retry_at_debug_and_log_recovery() {
    let store = Arc::new(RenewFailures {
        failures: 2,
        calls: AtomicUsize::new(0),
    });
    let config = RuntimeLeaseConfig::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.test.scheduler"),
        node('a'),
    )
    .ttl(Duration::from_secs(30))
    .renew_interval(Duration::from_secs(10))
    .standby_retry_interval(Duration::from_secs(1));
    let shutdown = CancellationToken::new();
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        tokio::join!(
            crate::lease::supervisor::supervise(
                store.clone(),
                config,
                shutdown.clone(),
                |_, _| (),
                |()| async {},
            ),
            async {
                tokio::time::sleep(Duration::from_secs(13)).await;
                shutdown.cancel();
            }
        );
    })
    .await;

    let events = logs.events();
    let failures = events
        .iter()
        .filter(|event| {
            event.message == "runtime lease renewal failed; retrying until the local deadline"
        })
        .map(|event| event.level)
        .collect::<Vec<_>>();
    assert_eq!(failures, [Level::Warn, Level::Debug], "{}", logs.text());
    let recovered = events
        .iter()
        .filter(|event| event.message == "runtime lease renewal recovered")
        .collect::<Vec<_>>();
    assert_eq!(recovered.len(), 1, "{}", logs.text());
    assert_eq!(recovered[0].level, Level::Info);
    assert_eq!(store.calls.load(Ordering::SeqCst), 3);
    assert!(
        !events
            .iter()
            .any(|event| event.message == "runtime lease renewal failed; stopping workload"),
        "{}",
        logs.text()
    );
}
