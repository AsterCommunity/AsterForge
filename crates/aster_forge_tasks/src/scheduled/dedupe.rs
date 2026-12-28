//! Dedupe keys for idempotent task enqueueing.
//!
//! The task queue stores a product-supplied key in `aster_forge_tasks.dedupe_key` (unique per
//! namespace): a second enqueue with a taken key returns the task already holding it. The product
//! owns the key and its scope. Forge's scheduled runner ([`crate::ScheduledTaskDbStore`]) claims
//! each firing so owners do not normally overlap, and records one final outcome, but it does not
//! guarantee the body runs at most once per firing: after two failed lease renewals another
//! runner may take over while the old body still runs. A scheduled body that enqueues work or
//! has other duplicate-prone side effects must use this helper (or its own idempotency) rather
//! than rely on the claim alone.

use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, SecondsFormat, Utc};

/// Builds a stable dedupe key for one product-scheduled firing:
/// `schedule:<namespace>:<task_name>:<scheduled_at, RFC 3339 in seconds>`, where `namespace` is
/// the product's reverse-DNS namespace (the one its `ScheduledTaskKey`s and
/// `LeasedScheduledRuntimeConfig` use).
///
/// Use it when a product's scheduled body enqueues a Forge task (or its own row with a dedupe
/// key) that must happen at most once per firing, across leader handoff, retries, split-brain
/// and overlapping executions after a takeover: pass it to [`crate::NewTask::dedupe`] together
/// with the same namespace's queue. Claiming a firing and recording its one final result is not
/// an at-most-once body guarantee (a renewal failure can let another runner take over while the
/// old body still runs), so a body that enqueues work or has repeatable side effects needs this
/// key or its own idempotency; Forge does not apply it on the body's behalf. Like any dedupe
/// key, it is product-owned and stays with the queued task until retention purges that task.
///
/// # Errors
///
/// [`IdempotencyKeyError`] when the key breaks a rule: `TooLong` past
/// [`IdempotencyKey::MAX_BYTES`], or `InvalidCharacter` when `task_name` holds a space, a control
/// character or non-ASCII (a `ReverseDns` never does).
pub fn scheduled_task_dedupe_key(
    namespace: &ReverseDns,
    task_name: &str,
    scheduled_at: DateTime<Utc>,
) -> Result<IdempotencyKey, IdempotencyKeyError> {
    IdempotencyKey::parse(&format!(
        "schedule:{namespace}:{task_name}:{}",
        scheduled_at.to_rfc3339_opts(SecondsFormat::Secs, true)
    ))
}

#[cfg(test)]
mod tests {
    use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
    use aster_forge_utils::reverse_dns::ReverseDns;
    use chrono::{TimeZone, Utc};

    use super::scheduled_task_dedupe_key;

    fn at() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 26, 1, 2, 3).unwrap()
    }

    #[test]
    fn scheduled_task_dedupe_key_is_stable_and_compact() {
        let namespace = ReverseDns::new("com.astercosm.yggdrasil");
        let key = scheduled_task_dedupe_key(&namespace, "task-cleanup", at()).unwrap();

        assert_eq!(
            key.as_str(),
            "schedule:com.astercosm.yggdrasil:task-cleanup:2026-06-26T01:02:03Z"
        );
    }

    #[test]
    fn scheduled_task_dedupe_key_reports_the_broken_rule() {
        // `schedule:` + `:` + `:2026-06-26T01:02:03Z` is 31 bytes around the two names; the
        // shortest namespaces are three bytes (`a.b`).
        let fixed = "schedule:".len() + ":".len() + ":2026-06-26T01:02:03Z".len();
        let name = "n".repeat(IdempotencyKey::MAX_BYTES - fixed - 3);
        assert_eq!(
            scheduled_task_dedupe_key(&ReverseDns::new("a.b"), &name, at())
                .unwrap()
                .as_str()
                .len(),
            IdempotencyKey::MAX_BYTES
        );
        assert_eq!(
            scheduled_task_dedupe_key(&ReverseDns::new("a.bc"), &name, at()),
            Err(IdempotencyKeyError::TooLong {
                max_bytes: IdempotencyKey::MAX_BYTES
            })
        );
        assert_eq!(
            scheduled_task_dedupe_key(&ReverseDns::new("com.example"), "clean up", at()),
            Err(IdempotencyKeyError::InvalidCharacter)
        );
    }
}
