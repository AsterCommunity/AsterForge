//! The scheduler's lease store wrapper, which feeds its readiness status.

use std::time::Duration;

/// A runtime lease store that reports each acquisition and renewal outcome to the scheduler's
/// readiness status.
pub(super) struct ObservedLeaseStore<S> {
    pub(super) inner: S,
    pub(super) status: Option<crate::TaskRuntimeStatus>,
}

/// Marks the scheduler unavailable when a renewal future is dropped before it
/// returns (the supervisor abandons a renewal at the lease's local deadline).
struct UnsettledRenewal<'a>(Option<&'a crate::TaskRuntimeStatus>);

impl Drop for UnsettledRenewal<'_> {
    fn drop(&mut self) {
        if let Some(status) = self.0 {
            status.observe_available(false);
        }
    }
}

#[async_trait::async_trait]
impl<S: aster_forge_runtime::RuntimeLeaseStore> aster_forge_runtime::RuntimeLeaseStore
    for ObservedLeaseStore<S>
{
    type Error = S::Error;
    async fn try_acquire(
        &self,
        claim: aster_forge_runtime::RuntimeLeaseClaim<'_>,
    ) -> Result<aster_forge_runtime::RuntimeLeaseAcquire, Self::Error> {
        let result = self.inner.try_acquire(claim).await;
        if let Some(status) = &self.status {
            status.observe_available(result.is_ok());
        }
        result
    }
    async fn renew(
        &self,
        fence: &aster_forge_runtime::RuntimeLeaseFence,
        ttl: Duration,
    ) -> Result<bool, Self::Error> {
        let mut unsettled = UnsettledRenewal(self.status.as_ref());
        let result = self.inner.renew(fence, ttl).await;
        unsettled.0 = None;
        if let Some(status) = &self.status {
            status.observe_available(matches!(result, Ok(true)));
        }
        result
    }
    async fn release(
        &self,
        fence: &aster_forge_runtime::RuntimeLeaseFence,
    ) -> Result<(), Self::Error> {
        self.inner.release(fence).await
    }
}
