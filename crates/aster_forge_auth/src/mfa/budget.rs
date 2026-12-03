//! The second-factor attempt budget: a GCRA tier per account on the cache's `GcraLimiter`.

use std::time::Duration;

use aster_forge_cache::{GcraDecision, GcraError, GcraFallback, GcraLimitConfig, GcraLimiter};
use aster_forge_db::schema::ReverseDns;

use crate::AccountId;

/// The attempt budget of one kind of second-factor check (login, a sensitive action), per
/// account.
///
/// Every verification takes one attempt first, before any crypto or store work: an attempt
/// over the budget never reaches the store, so it cannot spend a step or a recovery code of the
/// account's owner. Accepted attempts cost an attempt too: GCRA has no reset, the budget
/// refills by itself (one attempt every `seconds_per_request`).
///
/// How many attempts reach the store depends on where the bucket lives. On a shared Redis
/// cache there is one bucket per account for every instance: a concurrent burst reaches the
/// store at most `burst_size` times, then once every `seconds_per_request`. On a memory cache,
/// and under the [`GcraFallback::Local`] fallback while Redis is unavailable, every instance
/// keeps its own bucket: across N instances a burst reaches the store up to N × `burst_size`
/// times, and the budget refills N attempts every `seconds_per_request`.
///
/// Built once at startup from the product's [`GcraLimiter`] (`GcraLimiter::new(cache,
/// cfg.rate_limit.redis_eviction)`) and a `[rate_limit]` tier, such as
/// `second_factor = { seconds_per_request = 180, burst_size = 5 }`. The fallback is fixed to
/// `Local`: a running system degrades to per-instance budgets (logged and counted by the cache)
/// rather than locking every user out.
#[derive(Clone, Debug)]
pub struct SecondFactorBudget {
    limiter: GcraLimiter,
    limit: GcraLimitConfig,
    scope: ReverseDns,
}

/// Whether an attempt was admitted.
pub(crate) enum Admission {
    Admitted,
    Limited { retry_after: Duration },
}

/// Why the budget gave no decision. The attempt is not admitted and the store is not touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SecondFactorBudgetError {
    /// The cache's bucket map is full of live buckets (see `GcraRefusal::CapacityExhausted`).
    #[error("the second-factor budget refused the attempt: the bucket map is full")]
    CapacityExhausted,
    /// The cache gave no decision.
    #[error("the second-factor budget gave no decision")]
    NoDecision(#[source] GcraError),
}

impl SecondFactorBudget {
    /// The budget `limit` per account under `scope`, which separates budgets that must not
    /// share attempts (for example `com.example.product.mfa-login` and
    /// `com.example.product.mfa-sensitive`).
    #[must_use]
    pub const fn new(limiter: GcraLimiter, limit: GcraLimitConfig, scope: ReverseDns) -> Self {
        Self {
            limiter,
            limit,
            scope,
        }
    }

    /// Takes one attempt of `account`'s budget.
    pub(crate) async fn admit(
        &self,
        account: AccountId,
    ) -> Result<Admission, SecondFactorBudgetError> {
        let key = format!("{}/{}", self.scope, account);
        let outcome = self
            .limiter
            .acquire(&key, self.limit, GcraFallback::Local)
            .await
            .map_err(SecondFactorBudgetError::NoDecision)?;
        match outcome.decision() {
            GcraDecision::Allowed { .. } => Ok(Admission::Admitted),
            GcraDecision::Limited { retry_after } => Ok(Admission::Limited { retry_after }),
            // `GcraRefusal` is non-exhaustive; every refusal is "not admitted".
            GcraDecision::Refused { .. } => Err(SecondFactorBudgetError::CapacityExhausted),
        }
    }
}
