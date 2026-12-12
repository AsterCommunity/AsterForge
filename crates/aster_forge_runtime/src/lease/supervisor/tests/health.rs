//! [`RuntimeLeaseHealth`] as the supervisor's store wrapper updates it (#640).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::lease::supervisor::{ObservedStore, RuntimeLeaseStore};
use crate::{
    FencedWrite, RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseHealth,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;

/// A store that stands by while it answers, loses every renewal, and can fail or stall.
struct StandbyStore {
    fail: AtomicBool,
    stall_renewal: AtomicBool,
}

#[async_trait::async_trait]
impl RuntimeLeaseStore for StandbyStore {
    type Error = std::io::Error;

    async fn try_acquire(
        &self,
        _: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, std::io::Error> {
        if self.fail.load(Ordering::Acquire) {
            Err(std::io::Error::other("database unavailable"))
        } else {
            Ok(RuntimeLeaseAcquire::Standby { owner: None })
        }
    }

    async fn renew(
        &self,
        _: &RuntimeLeaseFence,
        _: Duration,
    ) -> Result<FencedWrite, std::io::Error> {
        if self.stall_renewal.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
        Ok(FencedWrite::Fenced)
    }

    async fn release(&self, _: &RuntimeLeaseFence) -> Result<(), std::io::Error> {
        Ok(())
    }
}

const LEASE: ReverseDns = ReverseDns::new("com.example.scheduler");

/// A failed acquisition is unavailable, a standby that reached the store is available, a lost
/// renewal is unavailable, and a renewal abandoned at the local deadline is unavailable until
/// the next acquisition reaches the store.
#[tokio::test]
async fn the_health_follows_every_acquisition_and_renewal() {
    let health = RuntimeLeaseHealth::default();
    assert!(!health.observed());
    assert!(!health.available());
    let store = ObservedStore {
        inner: StandbyStore {
            fail: AtomicBool::new(true),
            stall_renewal: AtomicBool::new(false),
        },
        health: health.clone(),
    };
    let owner = RuntimeId::generate();
    let claim = RuntimeLeaseClaim {
        lease_id: &LEASE,
        owner_id: &owner,
        ttl: Duration::from_secs(30),
    };

    assert!(store.try_acquire(claim).await.is_err());
    assert!(health.observed());
    assert!(!health.available());
    store.inner.fail.store(false, Ordering::Release);
    store.try_acquire(claim).await.expect("standby");
    assert!(
        health.available(),
        "a standby that reaches the store is available"
    );

    let fence = RuntimeLeaseFence {
        lease_id: LEASE,
        owner_id: owner.clone(),
        generation: 1,
    };
    assert_eq!(
        store
            .renew(&fence, Duration::from_secs(30))
            .await
            .expect("renew"),
        FencedWrite::Fenced
    );
    assert!(!health.available(), "a lost renewal is unavailable");
    store.try_acquire(claim).await.expect("standby");
    assert!(health.available(), "reacquiring makes it available again");

    store.inner.stall_renewal.store(true, Ordering::Release);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(1),
            store.renew(&fence, Duration::from_secs(30))
        )
        .await
        .is_err(),
        "the renewal stalls past its deadline"
    );
    assert!(!health.available(), "an abandoned renewal is unavailable");
    store.try_acquire(claim).await.expect("standby");
    assert!(health.available());
}
