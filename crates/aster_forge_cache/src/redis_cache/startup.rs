//! GCRA's startup checks: the Redis version and its eviction setting, read from `INFO`.

use crate::{GcraStartupError, RedisEvictionPolicy};
use aster_forge_redis::RedisDriverError;

/// The oldest Redis `gcra_acquire` supports: its script reads `TIME` and then writes, which needs
/// effects replication (the default since Redis 5.0; Redis 7 only replicates effects).
pub(crate) const MIN_REDIS_VERSION: (u32, u32) = (5, 0);
const MIN_REDIS_VERSION_TEXT: &str = "5.0";

/// Checks `INFO server` for Redis 5.0 or later.
pub(super) fn check_redis_version(info: &str) -> std::result::Result<(), GcraStartupError> {
    let found = info
        .lines()
        .find_map(|line| line.trim().strip_prefix("redis_version:"))
        .map(str::trim)
        .ok_or(GcraStartupError::RedisVersionUnknown {
            required: MIN_REDIS_VERSION_TEXT,
        })?;
    let mut parts = found.split('.').map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        return Err(GcraStartupError::RedisVersionUnknown {
            required: MIN_REDIS_VERSION_TEXT,
        });
    };
    if (major, minor) < MIN_REDIS_VERSION {
        return Err(GcraStartupError::RedisVersionUnsupported {
            found: found.to_string(),
            required: MIN_REDIS_VERSION_TEXT,
        });
    }
    Ok(())
}

/// Redis's eviction setting, as `INFO memory` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RedisEviction {
    maxmemory: u64,
    policy: String,
}

impl RedisEviction {
    /// Whether Redis keeps every key until it expires: no memory limit, or a limit that makes
    /// writes fail instead of evicting.
    fn keeps_keys(&self) -> bool {
        self.maxmemory == 0 || self.policy == "noeviction"
    }
}

/// Reads `maxmemory` and `maxmemory_policy` from `INFO memory`; the error names the field that is
/// missing or unreadable.
fn parse_redis_eviction(info: &str) -> std::result::Result<RedisEviction, &'static str> {
    let field = |name: &str| {
        info.lines().find_map(|line| {
            let (key, value) = line.trim().split_once(':')?;
            (key == name).then(|| value.trim())
        })
    };
    let maxmemory = field("maxmemory")
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or("maxmemory")?;
    let policy = field("maxmemory_policy")
        .filter(|value| !value.is_empty())
        .ok_or("maxmemory_policy")?;
    Ok(RedisEviction {
        maxmemory,
        policy: policy.to_string(),
    })
}

/// The error of a startup check command: an outage (unreachable, transient) is
/// [`GcraStartupError::RedisUnavailable`]; anything else Redis answers with (an ACL `NOPERM`, a
/// renamed command) is [`GcraStartupError::RedisCheckRefused`]. Both refuse to start.
pub(super) fn startup_check_error(
    command: &'static str,
    error: RedisDriverError,
) -> GcraStartupError {
    if error.is_unavailable() {
        GcraStartupError::RedisUnavailable { command, error }
    } else {
        GcraStartupError::RedisCheckRefused { command, error }
    }
}

/// Applies the product's [`RedisEvictionPolicy`] to the `INFO memory` reply, or to its failure
/// (an ACL may allow `INFO server` but not `INFO memory`): `RequireNoEviction` refuses to start,
/// `AcceptEvictionRisk` warns once and goes on.
pub(super) fn apply_redis_eviction(
    info: std::result::Result<String, GcraStartupError>,
    choice: RedisEvictionPolicy,
) -> std::result::Result<(), GcraStartupError> {
    match (info, choice) {
        (Ok(info), choice) => check_redis_eviction(&info, choice),
        (Err(error), RedisEvictionPolicy::RequireNoEviction) => Err(error),
        (Err(error), RedisEvictionPolicy::AcceptEvictionRisk) => {
            aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "GCRA rate limits could not read INFO memory (redis_eviction = \
                 \"accept_eviction_risk\"): if Redis evicts, an evicted GCRA bucket starts full \
                 again and may admit up to its burst of extra attempts"
            );
            Ok(())
        }
    }
}

/// Applies the product's [`RedisEvictionPolicy`] to `INFO memory` at startup: refuse, or warn
/// once.
pub(super) fn check_redis_eviction(
    info: &str,
    choice: RedisEvictionPolicy,
) -> std::result::Result<(), GcraStartupError> {
    let observed = parse_redis_eviction(info);
    match choice {
        RedisEvictionPolicy::RequireNoEviction => {
            let eviction =
                observed.map_err(|field| GcraStartupError::RedisEvictionUnknown { field })?;
            if eviction.keeps_keys() {
                Ok(())
            } else {
                Err(GcraStartupError::RedisEvictionUnsafe {
                    maxmemory: eviction.maxmemory,
                    policy: eviction.policy,
                })
            }
        }
        RedisEvictionPolicy::AcceptEvictionRisk => {
            match observed {
                Ok(eviction) if eviction.keeps_keys() => {}
                Ok(eviction) => aster_forge_logging::warn!(
                    maxmemory = eviction.maxmemory,
                    maxmemory_policy = %eviction.policy,
                    "Redis may evict GCRA buckets (redis_eviction = \"accept_eviction_risk\"): an \
                     evicted bucket starts full again and may admit up to its burst of extra \
                     attempts"
                ),
                Err(field) => aster_forge_logging::warn!(
                    field,
                    "GCRA rate limits could not read the eviction setting from INFO memory \
                     (redis_eviction = \"accept_eviction_risk\"): if Redis evicts, an evicted \
                     GCRA bucket starts full again and may admit up to its burst of extra \
                     attempts"
                ),
            }
            Ok(())
        }
    }
}
