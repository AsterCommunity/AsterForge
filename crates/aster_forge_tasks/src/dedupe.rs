//! Dedupe keys for idempotent task enqueueing.
//!
//! Runtime leases prevent multiple instances from normally running the same
//! scheduler, and task processing leases prevent duplicate execution of one
//! persisted row. Dedupe keys cover the remaining boundary: enqueueing the same
//! logical task more than once during leader handoff, retries, or split-brain
//! windows. Product repositories should persist the key, an
//! [`IdempotencyKey`], in a nullable unique binary column
//! (`aster_forge_db_migration::ddl::binary_key`, [`IdempotencyKey::MAX_BYTES`]
//! wide) and return the existing row when a duplicate insert races.

use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, SecondsFormat, Utc};

/// Builds a stable dedupe key for one scheduled task firing:
/// `schedule:<namespace>:<task_name>:<scheduled_at, RFC 3339 in seconds>`, where `namespace` is
/// the product's reverse-DNS namespace (the one its `ScheduledTaskKey`s and
/// `LeasedScheduledRuntimeConfig` use).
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
