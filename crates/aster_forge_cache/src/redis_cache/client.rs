//! The Redis commands the backend issues, behind a trait so tests can fake the server.

use super::scripts::{GROUP_FILL_SCRIPT, GROUP_LOOKUP_SCRIPT, INCREMENT_SCRIPT, gcra_script};
use async_trait::async_trait;
use redis::{AsyncCommands, ExistenceCheck, SetExpiry, SetOptions};

#[async_trait]
pub(super) trait RedisClient: Send + Sync {
    async fn get(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>>;
    async fn take(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>>;
    async fn set_ex(&self, key: &str, value: Vec<u8>, ttl: u64) -> redis::RedisResult<()>;
    async fn set_nx_ex(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl: u64,
    ) -> redis::RedisResult<Option<String>>;
    async fn delete(&self, key: &str) -> redis::RedisResult<()>;
    async fn increment(
        &self,
        key: &str,
        delta: u64,
        ttl: u64,
    ) -> redis::RedisResult<Option<Vec<u8>>>;
    /// Runs the GCRA script for the bucket at `key` (already prefixed).
    async fn gcra(
        &self,
        key: &[u8],
        period_micros: u64,
        burst: u32,
    ) -> redis::RedisResult<Option<(i64, i64)>>;
    /// Runs the group lookup script (see [`GROUP_LOOKUP_SCRIPT`]): `levels` are the generation
    /// keys, root first, `entry` the entry key.
    async fn group_lookup(
        &self,
        request: GroupLookupRequest<'_>,
    ) -> redis::RedisResult<Vec<Vec<u8>>>;
    /// Runs the group fill script (see [`GROUP_FILL_SCRIPT`]); `true` when it stored the value.
    async fn group_fill(&self, request: GroupFillRequest<'_>) -> redis::RedisResult<bool>;
    /// One `DEL` of raw keys.
    async fn delete_keys(&self, keys: &[&[u8]]) -> redis::RedisResult<()>;
    async fn ping(&self) -> redis::RedisResult<String>;
    async fn info(&self, section: &'static str) -> redis::RedisResult<String>;
}

/// The arguments of [`GROUP_LOOKUP_SCRIPT`].
pub(super) struct GroupLookupRequest<'a> {
    /// The generation key of each level, root first.
    pub(super) levels: &'a [Vec<u8>],
    pub(super) entry: &'a [u8],
    /// The generation a missing level gets.
    pub(super) fresh_generation: &'a [u8],
    /// The version of the marker a miss leaves.
    pub(super) marker_version: &'a [u8],
    /// How long a marker, and a generation the lookup creates, lasts.
    pub(super) window_ms: u64,
}

/// The arguments of [`GROUP_FILL_SCRIPT`].
pub(super) struct GroupFillRequest<'a> {
    pub(super) levels: &'a [Vec<u8>],
    pub(super) entry: &'a [u8],
    /// The generations the lookup saw, concatenated.
    pub(super) tag: &'a [u8],
    /// The entry version the lookup saw.
    pub(super) version: &'a [u8],
    /// The version the stored value gets.
    pub(super) new_version: &'a [u8],
    pub(super) value: &'a [u8],
    /// `0` removes the entry instead of storing it.
    pub(super) ttl_ms: u64,
}

pub(super) struct RedisConnectionManager {
    conn: redis::aio::ConnectionManager,
}

impl RedisConnectionManager {
    pub(super) fn new(conn: redis::aio::ConnectionManager) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl RedisClient for RedisConnectionManager {
    async fn get(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
        let mut conn = self.conn.clone();
        conn.get::<_, Option<Vec<u8>>>(key).await
    }

    async fn take(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
        let mut conn = self.conn.clone();
        redis::Script::new(
            r#"
            local value = redis.call("GET", KEYS[1])
            if value then
                redis.call("DEL", KEYS[1])
            end
            return value
            "#,
        )
        .key(key)
        .invoke_async::<Option<Vec<u8>>>(&mut conn)
        .await
    }

    async fn set_ex(&self, key: &str, value: Vec<u8>, ttl: u64) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        conn.set_ex::<_, _, ()>(key, value, ttl).await
    }

    async fn set_nx_ex(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl: u64,
    ) -> redis::RedisResult<Option<String>> {
        let options = SetOptions::default()
            .conditional_set(ExistenceCheck::NX)
            .with_expiration(SetExpiry::EX(ttl));
        let mut conn = self.conn.clone();
        conn.set_options::<_, _, Option<String>>(key, value, options)
            .await
    }

    async fn delete(&self, key: &str) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        conn.del::<_, ()>(key).await
    }

    async fn increment(
        &self,
        key: &str,
        delta: u64,
        ttl: u64,
    ) -> redis::RedisResult<Option<Vec<u8>>> {
        let mut conn = self.conn.clone();
        redis::Script::new(INCREMENT_SCRIPT)
            .key(key)
            .arg(delta)
            .arg(ttl)
            .invoke_async::<Option<Vec<u8>>>(&mut conn)
            .await
    }

    async fn gcra(
        &self,
        key: &[u8],
        period_micros: u64,
        burst: u32,
    ) -> redis::RedisResult<Option<(i64, i64)>> {
        let mut conn = self.conn.clone();
        redis::Script::new(&gcra_script())
            .key(key)
            .arg(period_micros)
            .arg(burst)
            .invoke_async::<Option<(i64, i64)>>(&mut conn)
            .await
    }

    async fn group_lookup(
        &self,
        request: GroupLookupRequest<'_>,
    ) -> redis::RedisResult<Vec<Vec<u8>>> {
        let mut conn = self.conn.clone();
        let script = redis::Script::new(GROUP_LOOKUP_SCRIPT);
        let mut invocation = script.prepare_invoke();
        for level in request.levels {
            invocation.key(level.as_slice());
        }
        invocation
            .key(request.entry)
            .arg(request.fresh_generation)
            .arg(request.window_ms)
            .arg(request.marker_version)
            .invoke_async::<Vec<Vec<u8>>>(&mut conn)
            .await
    }

    async fn group_fill(&self, request: GroupFillRequest<'_>) -> redis::RedisResult<bool> {
        let mut conn = self.conn.clone();
        let script = redis::Script::new(GROUP_FILL_SCRIPT);
        let mut invocation = script.prepare_invoke();
        for level in request.levels {
            invocation.key(level.as_slice());
        }
        invocation
            .key(request.entry)
            .arg(request.tag)
            .arg(request.version)
            .arg(request.new_version)
            .arg(request.value)
            .arg(request.ttl_ms)
            .invoke_async::<bool>(&mut conn)
            .await
    }

    async fn delete_keys(&self, keys: &[&[u8]]) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        conn.del::<_, ()>(keys).await
    }

    async fn ping(&self) -> redis::RedisResult<String> {
        let mut conn = self.conn.clone();
        redis::cmd("PING").query_async::<String>(&mut conn).await
    }

    async fn info(&self, section: &'static str) -> redis::RedisResult<String> {
        let mut conn = self.conn.clone();
        redis::cmd("INFO")
            .arg(section)
            .query_async::<String>(&mut conn)
            .await
    }
}
