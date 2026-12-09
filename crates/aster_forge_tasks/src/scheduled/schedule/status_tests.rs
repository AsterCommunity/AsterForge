use super::observed_lease_store::ObservedLeaseStore;
use super::*;
use aster_forge_runtime::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseStore};
use std::sync::atomic::{AtomicBool, Ordering};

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
        _: &aster_forge_runtime::RuntimeLeaseFence,
        _: Duration,
    ) -> Result<bool, std::io::Error> {
        if self.stall_renewal.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
        Ok(false)
    }
    async fn release(
        &self,
        _: &aster_forge_runtime::RuntimeLeaseFence,
    ) -> Result<(), std::io::Error> {
        Ok(())
    }
}

#[tokio::test]
async fn healthy_standby_is_ready_and_errors_loss_or_exit_are_not() {
    let status = crate::TaskRuntimeStatus::default();
    let running = status.start();
    let store = ObservedLeaseStore {
        inner: StandbyStore {
            fail: AtomicBool::new(true),
            stall_renewal: AtomicBool::new(false),
        },
        status: Some(status.clone()),
    };
    let claim = RuntimeLeaseClaim {
        lease_id: &aster_forge_utils::reverse_dns::ReverseDns::new("com.example.scheduler"),
        owner_id: &super::tests::owner("standby"),
        ttl: Duration::from_secs(30),
    };
    assert!(store.try_acquire(claim).await.is_err());
    assert!(!status.ready());
    store.inner.fail.store(false, Ordering::Release);
    assert!(matches!(
        store.try_acquire(claim).await.unwrap(),
        RuntimeLeaseAcquire::Standby { .. }
    ));
    assert!(status.ready());
    let fence = aster_forge_runtime::RuntimeLeaseFence {
        lease_id: aster_forge_utils::reverse_dns::ReverseDns::new("com.example.scheduler"),
        owner_id: super::tests::owner("standby"),
        generation: 1,
    };
    assert!(!store.renew(&fence, Duration::from_secs(30)).await.unwrap());
    assert!(!status.ready());
    store.try_acquire(claim).await.unwrap();
    assert!(status.ready());

    // A renewal abandoned at the local deadline clears readiness until the
    // next acquisition attempt reports a healthy store again.
    store.inner.stall_renewal.store(true, Ordering::Release);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(1),
            store.renew(&fence, Duration::from_secs(30))
        )
        .await
        .is_err(),
        "the renewal stalls"
    );
    assert!(!status.ready());
    store.try_acquire(claim).await.unwrap();
    assert!(status.ready());

    drop(running);
    assert!(!status.ready());
}
