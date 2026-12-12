//! The expired-row cleanup of the verification stores, which the account flows' upkeep runs
//! (`AccountFlows::upkeep`, feature `accounts`; #706). Exported only with `test-support`, for tests
//! that pass their own budget.

use std::future::Future;
use std::num::NonZeroU32;

/// A store whose rows expire: deletes up to `limit` of them, oldest first, in batches each
/// committed on its own, and returns how many it deleted. Batches deleted before an error stay
/// deleted.
pub trait ExpiredRows {
    /// The store's error.
    type Error;

    /// Deletes up to `limit` expired rows (see the implementations).
    fn delete_expired(
        &self,
        limit: NonZeroU32,
    ) -> impl Future<Output = Result<u64, Self::Error>> + Send;
}
