//! Names, ages and drop-time cleanup of per-test databases and templates.
//!
//! A per-test database is named `forge_t_<unix seconds>_<12 hex>`: random, carrying its creation
//! time, and well within the 63-byte `PostgreSQL` and 64-byte `MySQL` limits. Only names that
//! match this pattern exactly are ever dropped by the age sweep.

use std::time::Duration;

#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
use crate::docker::unix_now;

#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
const TEST_DATABASE_PREFIX: &str = "forge_t_";
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
const RANDOM_HEX_LEN: usize = 12;
/// Environment variable overriding the age (in hours) after which leftover per-test databases
/// and stale templates are reclaimed.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub const MAX_AGE_HOURS_ENV: &str = "ASTER_TEST_RESOURCE_MAX_AGE_HOURS";
/// Default age after which leftovers are reclaimed. Tests run for minutes, so a database this old
/// cannot still be in use.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub const DEFAULT_MAX_AGE: Duration = Duration::from_hours(6);
/// Shortest reclamation age for per-test databases. They carry no liveness lock, so the age is
/// all that protects another process's running test; a shorter age would drop live databases.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub const MIN_MAX_AGE: Duration = Duration::from_hours(1);

/// Creates a fresh per-test database name.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub(crate) fn new_test_database_name() -> String {
    test_database_name_at(unix_now())
}

/// A per-test database name created at `now` (Unix seconds).
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
fn test_database_name_at(now: u64) -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{TEST_DATABASE_PREFIX}{now}_{}", &random[..RANDOM_HEX_LEN])
}

/// Creation time of a per-test database name, or `None` when the name is not a Forge per-test
/// name.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub(crate) fn test_database_created_at(name: &str) -> Option<u64> {
    let rest = name.strip_prefix(TEST_DATABASE_PREFIX)?;
    let (seconds, random) = rest.split_once('_')?;
    let valid_seconds = !seconds.is_empty()
        && seconds.len() <= 20
        && seconds.bytes().all(|byte| byte.is_ascii_digit());
    let valid_random = random.len() == RANDOM_HEX_LEN
        && random
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    (valid_seconds && valid_random)
        .then(|| seconds.parse().ok())
        .flatten()
}

/// Whether a resource created at `created_at` (Unix seconds) is older than `max_age` at `now`.
///
/// Exactly `max_age` old is not yet stale. A creation time in the future (clock skew) is never
/// stale.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub(crate) const fn is_stale(created_at: u64, now: u64, max_age: Duration) -> bool {
    now > created_at && now - created_at > max_age.as_secs()
}

/// The configured reclamation age: `ASTER_TEST_RESOURCE_MAX_AGE_HOURS` or six hours.
///
/// # Panics
///
/// Panics when the variable is set but not a whole number of hours of at least one
/// ([`MIN_MAX_AGE`]), including when it is not valid Unicode.
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
#[must_use]
pub fn max_age() -> Duration {
    match std::env::var(MAX_AGE_HOURS_ENV) {
        Ok(hours) => parse_max_age(&hours),
        Err(std::env::VarError::NotPresent) => DEFAULT_MAX_AGE,
        Err(std::env::VarError::NotUnicode(hours)) => {
            panic!(
                "{MAX_AGE_HOURS_ENV} must be a whole number of hours, at least 1, got {} (not valid Unicode)",
                hours.display()
            )
        }
    }
}

#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
fn parse_max_age(hours: &str) -> Duration {
    let parsed: u64 = hours
        .trim()
        .parse()
        .ok()
        .filter(|hours| *hours >= 1)
        .unwrap_or_else(|| {
            panic!("{MAX_AGE_HOURS_ENV} must be a whole number of hours, at least 1, got {hours:?}")
        });
    Duration::from_hours(parsed)
}

/// The age actually used to reclaim per-test databases: never below [`MIN_MAX_AGE`].
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub(crate) fn reclaim_age(max_age: Duration) -> Duration {
    max_age.max(MIN_MAX_AGE)
}

/// Whether a per-test resource guard (database, Redis namespace) still owns its resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ownership {
    /// The guard removes the resource when it goes away.
    Owned,
    /// The resource was removed explicitly; nothing is left to do.
    Released,
}

/// Runs `cleanup` to completion on a dedicated thread with its own runtime, waiting at most
/// `timeout`. Used by guard `Drop` fallbacks, which may run inside or outside a runtime and must
/// never panic.
pub(crate) fn blocking_cleanup<F>(what: &str, timeout: Duration, cleanup: F)
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let (done, finished) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("forge-test-cleanup".to_owned())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    // The timeout runs inside the dedicated runtime too, so a hung cleanup ends
                    // the thread instead of outliving the guard.
                    runtime.block_on(async {
                        tokio::time::timeout(timeout, cleanup)
                            .await
                            .unwrap_or_else(|_| Err("timed out".to_owned()))
                    })
                });
            let _ = done.send(result);
        });
    if let Err(error) = spawned {
        tracing::warn!(%what, %error, "could not start test resource cleanup");
        return;
    }
    // A little longer than the inner timeout, so the inner one reports first.
    match finished.recv_timeout(timeout + Duration::from_secs(1)) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%what, %error, "test resource cleanup failed"),
        Err(_) => tracing::warn!(%what, ?timeout, "test resource cleanup was not confirmed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
    #[test]
    fn test_database_names_round_trip_and_fit_both_backends() {
        let name = test_database_name_at(1_700_000_000);
        assert!(name.len() <= 63, "{name}");
        assert_eq!(test_database_created_at(&name), Some(1_700_000_000));
        assert_ne!(test_database_name_at(1_700_000_000), name, "random part");
        let latest = test_database_name_at(u64::MAX);
        assert!(latest.len() <= 63, "{latest}");
        assert_eq!(test_database_created_at(&latest), Some(u64::MAX));
        assert!(test_database_created_at(&new_test_database_name()).is_some());
    }

    #[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
    #[test]
    fn only_exact_forge_names_parse() {
        assert_eq!(
            test_database_created_at("forge_t_1700000000_0123456789ab"),
            Some(1_700_000_000)
        );
        for name in [
            "forge_t_1700000000_0123456789a",    // short random
            "forge_t_1700000000_0123456789abc",  // long random
            "forge_t_1700000000_0123456789AB",   // upper case
            "forge_t__0123456789ab",             // no time
            "forge_t_17x0000000_0123456789ab",   // not a number
            "forge_x_1700000000_0123456789ab",   // other prefix
            "asterdrive_it_0123456789abcdef",    // product name
            "forge_t_1700000000_0123456789ab_x", // suffix
            "forge_t_99999999999999999999999_0123456789ab",
        ] {
            assert_eq!(test_database_created_at(name), None, "{name}");
        }
    }

    #[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
    #[test]
    fn staleness_boundaries() {
        let max_age = Duration::from_hours(6);
        let six_hours = max_age.as_secs();
        assert!(!is_stale(1_000, 1_000 + six_hours - 1, max_age));
        assert!(
            !is_stale(1_000, 1_000 + six_hours, max_age),
            "exactly at the threshold"
        );
        assert!(is_stale(1_000, 1_000 + six_hours + 1, max_age));
        assert!(!is_stale(1_000, 999, max_age), "future creation time");
        assert!(!is_stale(1_000, 1_000, Duration::ZERO));
        assert!(is_stale(1_000, 1_001, Duration::ZERO));
        assert!(!is_stale(u64::MAX, 0, max_age));
        assert!(is_stale(0, u64::MAX, max_age));
    }

    #[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
    #[test]
    fn the_reclamation_age_never_drops_young_databases() {
        assert_eq!(parse_max_age("6"), Duration::from_hours(6));
        assert_eq!(parse_max_age(" 1 "), MIN_MAX_AGE);
        for invalid in ["0", "-1", "1.5", "", "six"] {
            assert!(
                std::panic::catch_unwind(|| parse_max_age(invalid)).is_err(),
                "{invalid:?}"
            );
        }
        assert_eq!(reclaim_age(Duration::ZERO), MIN_MAX_AGE);
        assert_eq!(reclaim_age(Duration::from_mins(59)), MIN_MAX_AGE);
        assert_eq!(
            reclaim_age(Duration::from_hours(6)),
            Duration::from_hours(6)
        );
    }

    #[test]
    fn blocking_cleanup_reports_without_panicking() {
        blocking_cleanup("ok", Duration::from_secs(5), async { Ok(()) });
        blocking_cleanup("err", Duration::from_secs(5), async {
            Err("boom".to_owned())
        });
        let (finished, ended) = std::sync::mpsc::channel::<()>();
        blocking_cleanup("slow", Duration::from_millis(10), async move {
            let _ended_on_drop = finished;
            std::future::pending::<()>().await;
            Ok(())
        });
        // The hung cleanup future is dropped by the inner timeout: its sender closes.
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "the hung cleanup future was dropped by the inner timeout"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_cleanup_completes_inside_a_current_thread_runtime() {
        let (sender, receiver) = std::sync::mpsc::channel();
        blocking_cleanup("inside", Duration::from_secs(5), async move {
            sender.send(()).map_err(|error| error.to_string())
        });
        assert!(receiver.try_recv().is_ok());
    }
}
