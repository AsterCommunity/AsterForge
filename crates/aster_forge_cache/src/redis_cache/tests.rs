use super::scripts::GCRA_BODY;
use super::startup::check_redis_eviction;
use super::{
    CacheBackend, GCRA_KEY_PREFIX, MemoryCache, REDIS_CACHE_FALLBACK_COOLDOWN, RedisAvailability,
    RedisCache, RedisCacheInner, RedisClient, RedisDriverError, check_redis_version,
    escape_scan_glob_literal, gcra_decision_from_reply, gcra_redis_key,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::time::sleep;

mod circuit;
mod fallback;
mod gcra;
mod startup;

#[derive(Default)]
struct FakeRedisClient {
    entries: Mutex<HashMap<String, Vec<u8>>>,
    /// GCRA buckets, keyed by the raw (prefixed) Redis key.
    gcra_buckets: Mutex<HashMap<Vec<u8>, u64>>,
    /// The fake server clock, in microseconds since the epoch.
    server_now: AtomicU64,
    gcra_calls: AtomicUsize,
    scan_pages: Mutex<HashMap<u64, Vec<String>>>,
    fail_operations: AtomicBool,
    fail_command_errors: AtomicBool,
    next_scan_cursor: AtomicU64,
    get_calls: AtomicUsize,
    take_calls: AtomicUsize,
    set_calls: AtomicUsize,
    set_nx_calls: AtomicUsize,
    increment_calls: AtomicUsize,
    delete_calls: AtomicUsize,
    scan_calls: AtomicUsize,
    delete_keys_calls: AtomicUsize,
    ping_calls: AtomicUsize,
    /// `PING` answers only after the operation timeout.
    hang_pings: AtomicBool,
    /// Scripted `INFO` replies by section; a missing section answers like a Redis 7 that
    /// does not evict.
    info_replies: Mutex<HashMap<&'static str, FakeInfo>>,
}

/// A scripted `INFO` reply.
#[derive(Clone)]
enum FakeInfo {
    Reply(String),
    /// An ACL `NOPERM`.
    Denied,
    /// A dropped connection.
    Dropped,
    /// No answer before the operation timeout.
    Hangs,
}

impl FakeRedisClient {
    fn set_fail_operations(&self, fail: bool) {
        self.fail_operations.store(fail, Ordering::SeqCst);
    }

    fn script_info(&self, section: &'static str, reply: FakeInfo) {
        self.info_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(section, reply);
    }

    fn set_fail_command_errors(&self, fail: bool) {
        self.fail_command_errors.store(fail, Ordering::SeqCst);
    }

    fn insert(&self, key: &str, value: &[u8]) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_string(), value.to_vec());
    }

    fn contains_key(&self, key: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(key)
    }

    fn get_call_count(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }

    fn take_call_count(&self) -> usize {
        self.take_calls.load(Ordering::SeqCst)
    }

    fn set_call_count(&self) -> usize {
        self.set_calls.load(Ordering::SeqCst)
    }

    fn set_nx_call_count(&self) -> usize {
        self.set_nx_calls.load(Ordering::SeqCst)
    }

    fn increment_call_count(&self) -> usize {
        self.increment_calls.load(Ordering::SeqCst)
    }

    fn gcra_call_count(&self) -> usize {
        self.gcra_calls.load(Ordering::SeqCst)
    }

    fn delete_call_count(&self) -> usize {
        self.delete_calls.load(Ordering::SeqCst)
    }

    fn scan_call_count(&self) -> usize {
        self.scan_calls.load(Ordering::SeqCst)
    }

    fn delete_keys_call_count(&self) -> usize {
        self.delete_keys_calls.load(Ordering::SeqCst)
    }

    fn ping_call_count(&self) -> usize {
        self.ping_calls.load(Ordering::SeqCst)
    }

    fn maybe_fail(&self) -> redis::RedisResult<()> {
        if self.fail_operations.load(Ordering::SeqCst) {
            Err(redis::RedisError::from((
                redis::ErrorKind::Io,
                "fake redis unavailable",
            )))
        } else if self.fail_command_errors.load(Ordering::SeqCst) {
            Err(redis::RedisError::from((
                redis::ErrorKind::Server(redis::ServerErrorKind::ResponseError),
                "ERR invalid expire time in 'setex' command",
            )))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl RedisClient for Arc<FakeRedisClient> {
    async fn get(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned())
    }

    async fn take(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
        self.take_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key))
    }

    async fn set_ex(&self, key: &str, value: Vec<u8>, _ttl: u64) -> redis::RedisResult<()> {
        self.set_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_string(), value);
        Ok(())
    }

    async fn set_nx_ex(
        &self,
        key: &str,
        value: Vec<u8>,
        _ttl: u64,
    ) -> redis::RedisResult<Option<String>> {
        self.set_nx_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.contains_key(key) {
            Ok(None)
        } else {
            entries.insert(key.to_string(), value);
            Ok(Some("OK".to_string()))
        }
    }

    async fn increment(
        &self,
        key: &str,
        delta: u64,
        ttl: u64,
    ) -> redis::RedisResult<Option<Vec<u8>>> {
        self.increment_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = match entries.get(key) {
            Some(value) => match crate::parse_counter(value) {
                Some(counter) => Some(counter),
                None => return Ok(None),
            },
            None => None,
        };
        let Some(next) = current
            .unwrap_or(0)
            .checked_add(delta)
            .filter(|next| *next <= crate::MAX_COUNTER_VALUE)
        else {
            return Ok(None);
        };
        if current.is_none() && ttl == 0 {
            entries.remove(key);
        } else {
            entries.insert(key.to_string(), next.to_string().into_bytes());
        }
        Ok(Some(next.to_string().into_bytes()))
    }

    async fn gcra(
        &self,
        key: &[u8],
        period_micros: u64,
        burst: u32,
    ) -> redis::RedisResult<Option<(i64, i64)>> {
        self.gcra_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        assert!(key.starts_with(super::GCRA_KEY_PREFIX));
        let limit = crate::GcraLimit::new(
            Duration::from_micros(period_micros),
            std::num::NonZeroU32::new(burst).expect("a validated burst"),
        )
        .expect("a validated limit");
        let now = self.server_now.load(Ordering::SeqCst);
        let mut buckets = self
            .gcra_buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stored = buckets.get(key).copied().filter(|tat| *tat > now);
        let Some(step) = crate::gcra::step(stored, now, limit) else {
            return Ok(None);
        };
        Ok(Some(match (step.decision, step.new_tat) {
            (crate::GcraDecision::Allowed { remaining }, Some(new_tat)) => {
                buckets.insert(key.to_vec(), new_tat);
                (1, i64::from(remaining))
            }
            (crate::GcraDecision::Limited { retry_after }, None) => (
                0,
                i64::try_from(retry_after.as_micros()).expect("below 2^53"),
            ),
            other => panic!("inconsistent GCRA step {other:?}"),
        }))
    }

    async fn delete(&self, key: &str) -> redis::RedisResult<()> {
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        Ok(())
    }

    async fn scan_prefix(
        &self,
        cursor: u64,
        pattern: &str,
    ) -> redis::RedisResult<(u64, Vec<Vec<u8>>)> {
        const PAGE_SIZE: usize = 2;

        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        let prefix = pattern
            .strip_suffix('*')
            .expect("prefix invalidation should scan a trailing-star pattern");
        let mut keys = if cursor == 0 {
            let mut keys: Vec<String> = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .keys()
                .filter(|key| key.starts_with(prefix))
                .cloned()
                .collect();
            keys.sort();
            keys
        } else {
            self.scan_pages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&cursor)
                .unwrap_or_default()
        };
        if keys.is_empty() {
            return Ok((0, Vec::new()));
        }
        let page_len = PAGE_SIZE.min(keys.len());
        let remaining = keys.split_off(page_len);
        let page = keys;
        let next_cursor = if remaining.is_empty() {
            0
        } else {
            let next_cursor = self.next_scan_cursor.fetch_add(1, Ordering::SeqCst) + 1;
            self.scan_pages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(next_cursor, remaining);
            next_cursor
        };
        Ok((
            next_cursor,
            page.into_iter().map(String::into_bytes).collect(),
        ))
    }

    async fn delete_keys(&self, keys: &[String]) -> redis::RedisResult<()> {
        self.delete_keys_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in keys {
            entries.remove(key);
        }
        Ok(())
    }

    async fn ping(&self) -> redis::RedisResult<String> {
        self.ping_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_pings.load(Ordering::SeqCst) {
            sleep(super::REDIS_CACHE_OPERATION_TIMEOUT * 2).await;
        }
        self.maybe_fail()?;
        Ok("PONG".to_string())
    }

    async fn info(&self, section: &'static str) -> redis::RedisResult<String> {
        let scripted = self
            .info_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(section)
            .cloned();
        match scripted {
            Some(FakeInfo::Reply(reply)) => Ok(reply),
            Some(FakeInfo::Denied) => Err(redis::RedisError::from((
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "NOPERM",
                "User cache has no permissions to run the 'info' command".to_string(),
            ))),
            Some(FakeInfo::Dropped) => Err(redis::RedisError::from(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))),
            Some(FakeInfo::Hangs) => {
                sleep(super::REDIS_CACHE_OPERATION_TIMEOUT * 2).await;
                Ok(String::new())
            }
            None if section == "server" => Ok("# Server\r\nredis_version:7.2.4\r\n".to_string()),
            None => Ok("# Memory\r\nmaxmemory:0\r\nmaxmemory_policy:noeviction\r\n".to_string()),
        }
    }
}

fn cache_with_fake_redis(
    default_ttl: u64,
) -> (RedisCacheInner<Arc<FakeRedisClient>>, Arc<FakeRedisClient>) {
    let redis = Arc::new(FakeRedisClient::default());
    (
        RedisCacheInner::new(redis.clone(), default_ttl, crate::CacheMetrics::disabled()),
        redis,
    )
}

fn open_fallback_circuit<R: RedisClient>(cache: &RedisCacheInner<R>) {
    assert!(
        cache
            .availability
            .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN)
    );
}

// ----- GCRA -----

const GCRA_T0: u64 = 1_800_000_000_000_000;

fn gcra_limit(period: Duration, burst: u32) -> crate::GcraLimit {
    crate::GcraLimit::new(period, std::num::NonZeroU32::new(burst).unwrap()).unwrap()
}

fn manual_clock(micros: u64) -> aster_forge_utils::time::ManualClock {
    crate::gcra::tests::manual_clock(micros)
}

fn cache_with_recorder() -> (
    RedisCacheInner<Arc<FakeRedisClient>>,
    Arc<FakeRedisClient>,
    Arc<crate::gcra::tests::CountingRecorder>,
) {
    let redis = Arc::new(FakeRedisClient::default());
    redis.server_now.store(GCRA_T0, Ordering::SeqCst);
    let recorder = Arc::new(crate::gcra::tests::CountingRecorder::default());
    (
        RedisCacheInner::new(
            redis.clone(),
            60,
            crate::CacheMetrics::new(recorder.clone()),
        ),
        redis,
        recorder,
    )
}

fn other_events(recorder: &crate::gcra::tests::CountingRecorder) -> Vec<crate::CacheEvent> {
    std::mem::take(&mut *recorder.others.lock().unwrap())
}

/// Moves the open circuit's deadline into the past, as if the cooldown had elapsed.
fn expire_cooldown<R: RedisClient>(cache: &RedisCacheInner<R>) {
    let past = Instant::now()
        .checked_sub(REDIS_CACHE_FALLBACK_COOLDOWN * 2)
        .expect("the monotonic clock is past one cooldown");
    let _ = cache
        .availability
        .mark_failure(past, REDIS_CACHE_FALLBACK_COOLDOWN);
}

fn events(recorder: &crate::gcra::tests::CountingRecorder) -> Vec<crate::GcraEvent> {
    std::mem::take(&mut *recorder.events.lock().unwrap())
}
