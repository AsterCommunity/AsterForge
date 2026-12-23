#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use super::client::{GroupFillRequest, GroupLookupRequest};
use super::scripts::GCRA_BODY;
use super::startup::check_redis_eviction;
use super::{
    CacheBackend, GCRA_KEY_PREFIX, MemoryCache, REDIS_CACHE_FALLBACK_COOLDOWN, RedisAvailability,
    RedisCache, RedisCacheInner, RedisClient, RedisDriverError, check_redis_version,
    gcra_decision_from_reply, gcra_redis_key,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::time::sleep;

mod byte_deletes;
mod circuit;
mod deferred_gcra;
mod fallback;
mod gcra;
mod groups;
mod startup;

#[derive(Default)]
struct FakeRedisClient {
    entries: Mutex<HashMap<String, Vec<u8>>>,
    /// GCRA buckets, keyed by the raw (prefixed) Redis key.
    gcra_buckets: Mutex<HashMap<Vec<u8>, u64>>,
    /// The fake server clock, in microseconds since the epoch.
    server_now: AtomicU64,
    gcra_calls: AtomicUsize,
    /// Group generation and entry keys, raw: the fake runs the group scripts in Rust, without
    /// TTLs.
    group_keys: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
    fail_operations: AtomicBool,
    fail_command_errors: AtomicBool,
    /// `DEL` answers with a permission error (a command error), every other command works.
    refuse_deletes: AtomicBool,
    /// Pause one batch after the caller took its snapshot, before Redis applies the DEL.
    delete_pause: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// Runs inside a group lookup, before the fake answers: a test's interleaving point.
    group_lookup_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Runs after a write lands in the fake, before the fake answers: a test's interleaving
    /// point for a delete recorded while a write is in flight.
    write_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Pause the next NX reply after the server has decided, without blocking a worker.
    nx_reply_pause: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    get_calls: AtomicUsize,
    take_calls: AtomicUsize,
    set_calls: AtomicUsize,
    set_nx_calls: AtomicUsize,
    increment_calls: AtomicUsize,
    delete_calls: AtomicUsize,
    group_lookup_calls: AtomicUsize,
    group_fill_calls: AtomicUsize,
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

/// Whether the fake fails a class of calls from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Faults {
    Injected,
    Cleared,
}

impl FakeRedisClient {
    fn set_fail_operations(&self, faults: Faults) {
        self.fail_operations
            .store(faults == Faults::Injected, Ordering::SeqCst);
    }

    fn script_info(&self, section: &'static str, reply: FakeInfo) {
        self.info_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(section, reply);
    }

    fn set_fail_command_errors(&self, faults: Faults) {
        self.fail_command_errors
            .store(faults == Faults::Injected, Ordering::SeqCst);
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

    fn stored_value(&self, key: &str) -> Option<Vec<u8>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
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

    fn group_lookup_call_count(&self) -> usize {
        self.group_lookup_calls.load(Ordering::SeqCst)
    }

    fn group_fill_call_count(&self) -> usize {
        self.group_fill_calls.load(Ordering::SeqCst)
    }

    /// How many group keys (generations and entries) the fake holds.
    fn group_key_count(&self) -> usize {
        self.group_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn delete_keys_call_count(&self) -> usize {
        self.delete_keys_calls.load(Ordering::SeqCst)
    }

    fn ping_call_count(&self) -> usize {
        self.ping_calls.load(Ordering::SeqCst)
    }

    fn run_write_hook(&self) {
        if let Some(hook) = self
            .write_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            hook();
        }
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
        if self.refuse_deletes.load(Ordering::SeqCst) {
            return Err(redis::RedisError::from((
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "NOPERM",
                "User cache has no permissions to run the 'del' command".to_string(),
            )));
        }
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
        self.run_write_hook();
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
        let reply = {
            let mut entries = self.entries.lock().unwrap();
            if let std::collections::hash_map::Entry::Vacant(entry) = entries.entry(key.to_owned())
            {
                entry.insert(value);
                Some(String::from("OK"))
            } else {
                None
            }
        };
        if reply.is_some() {
            self.run_write_hook();
        }
        let pause = self.nx_reply_pause.lock().unwrap().take();
        if let Some(release) = pause {
            release.await.expect("release the NX reply");
        }
        Ok(reply)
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
        drop(entries);
        self.run_write_hook();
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
        let Some(step) = crate::rate::gcra::step(stored, now, limit) else {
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
        if self.refuse_deletes.load(Ordering::SeqCst) {
            return Err(redis::RedisError::from((
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "NOPERM",
                "User cache has no permissions to run the 'del' command".to_string(),
            )));
        }
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        Ok(())
    }

    async fn group_lookup(
        &self,
        request: GroupLookupRequest<'_>,
    ) -> redis::RedisResult<Vec<Vec<u8>>> {
        self.group_lookup_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self
            .group_lookup_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            hook();
        }
        self.maybe_fail()?;
        let mut keys = self
            .group_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut tag = Vec::new();
        for level in request.levels {
            let generation = keys
                .entry(level.clone())
                .or_insert_with(|| request.fresh_generation.to_vec());
            tag.extend_from_slice(generation);
        }
        let head = tag.len() + request.marker_version.len();
        if let Some(slot) = keys.get(request.entry)
            && slot.len() > head
            && slot.starts_with(&tag)
        {
            let version = slot[tag.len()..head].to_vec();
            match slot[head] {
                b'v' => return Ok(vec![version, slot[head + 1..].to_vec()]),
                b'm' => return Ok(vec![version]),
                _ => {}
            }
        }
        let mut marker = tag.clone();
        marker.extend_from_slice(request.marker_version);
        marker.push(b'm');
        keys.insert(request.entry.to_vec(), marker);
        Ok(vec![request.marker_version.to_vec()])
    }

    async fn group_fill(&self, request: GroupFillRequest<'_>) -> redis::RedisResult<bool> {
        self.group_fill_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail()?;
        let mut keys = self
            .group_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut tag = Vec::new();
        for level in request.levels {
            let Some(generation) = keys.get(level) else {
                return Ok(false);
            };
            tag.extend_from_slice(generation);
        }
        let mut expected = tag.clone();
        expected.extend_from_slice(request.version);
        let unchanged = keys
            .get(request.entry)
            .is_some_and(|slot| slot.len() > expected.len() && slot.starts_with(&expected));
        if !unchanged {
            return Ok(false);
        }
        if request.ttl_ms == 0 {
            keys.remove(request.entry);
            return Ok(false);
        }
        let mut slot = tag;
        slot.extend_from_slice(request.new_version);
        slot.push(b'v');
        slot.extend_from_slice(request.value);
        keys.insert(request.entry.to_vec(), slot);
        Ok(true)
    }

    async fn delete_keys(&self, keys: &[&[u8]]) -> redis::RedisResult<()> {
        self.delete_keys_calls.fetch_add(1, Ordering::SeqCst);
        let pause = self.delete_pause.lock().unwrap().take();
        if let Some(release) = pause {
            release.await.expect("release the paused DEL");
        }
        self.maybe_fail()?;
        if self.refuse_deletes.load(Ordering::SeqCst) {
            return Err(redis::RedisError::from((
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "NOPERM",
                "User cache has no permissions to run the 'del' command".to_string(),
            )));
        }
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut group_keys = self
            .group_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in keys {
            if let Ok(key) = std::str::from_utf8(key) {
                entries.remove(key);
            }
            group_keys.remove(*key);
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
        self.maybe_fail()?;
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
    assert_eq!(
        cache
            .availability
            .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN),
        aster_forge_logging::FailureRun::Started
    );
}

/// Closes the fallback circuit the way recovery does: an operation admitted once the cooldown
/// has passed (the probe) succeeds.
fn close_fallback_circuit<R: RedisClient>(cache: &RedisCacheInner<R>) {
    let probe = cache
        .availability
        .admit(Instant::now() + REDIS_CACHE_FALLBACK_COOLDOWN)
        .expect("after the cooldown the circuit admits a probe");
    cache.availability.mark_success(probe);
}

/// How long the next operation still skips Redis; `None` when it may reach it.
fn redis_unavailable_for<R: RedisClient>(cache: &RedisCacheInner<R>) -> Option<Duration> {
    cache.availability.admit(Instant::now()).err()
}

// ----- GCRA -----

const GCRA_T0: u64 = 1_800_000_000_000_000;

fn gcra_limit(period: Duration, burst: u32) -> crate::GcraLimit {
    crate::GcraLimit::new(period, std::num::NonZeroU32::new(burst).unwrap()).unwrap()
}

fn manual_clock(micros: u64) -> aster_forge_utils::time::ManualClock {
    crate::rate::gcra::tests::manual_clock(micros)
}

fn cache_with_recorder() -> (
    RedisCacheInner<Arc<FakeRedisClient>>,
    Arc<FakeRedisClient>,
    Arc<crate::rate::gcra::tests::CountingRecorder>,
) {
    let redis = Arc::new(FakeRedisClient::default());
    redis.server_now.store(GCRA_T0, Ordering::SeqCst);
    let recorder = Arc::new(crate::rate::gcra::tests::CountingRecorder::default());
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

fn other_events(recorder: &crate::rate::gcra::tests::CountingRecorder) -> Vec<crate::CacheEvent> {
    std::mem::take(&mut *recorder.others.lock().unwrap())
}

/// Moves the open circuit's deadline into the past, as if the cooldown had elapsed.
fn expire_cooldown<R: RedisClient>(cache: &RedisCacheInner<R>) {
    let past = Instant::now()
        .checked_sub(REDIS_CACHE_FALLBACK_COOLDOWN * 2)
        .expect("the monotonic clock is past one cooldown");
    cache
        .availability
        .mark_failure(past, REDIS_CACHE_FALLBACK_COOLDOWN);
}

fn events(recorder: &crate::rate::gcra::tests::CountingRecorder) -> Vec<crate::GcraEvent> {
    std::mem::take(&mut *recorder.events.lock().unwrap())
}
