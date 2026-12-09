//! Rate limiting: GCRA budgets and their arithmetic (`gcra`) and the limiter, the one way to
//! reach [`CacheBackend::gcra_acquire`](crate::CacheBackend::gcra_acquire) (`limiter`).

pub(super) mod gcra;
pub(super) mod limiter;
