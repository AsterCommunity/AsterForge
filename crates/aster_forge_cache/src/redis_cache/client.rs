//! The Redis commands the backend issues, behind a trait so tests can fake the server.

use super::scripts::{INCREMENT_SCRIPT, gcra_script};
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
    /// One `SCAN` page; keys come back raw, since a scan may meet keys that are not UTF-8.
    async fn scan_prefix(
        &self,
        cursor: u64,
        pattern: &str,
    ) -> redis::RedisResult<(u64, Vec<Vec<u8>>)>;
    async fn delete_keys(&self, keys: &[String]) -> redis::RedisResult<()>;
    async fn ping(&self) -> redis::RedisResult<String>;
    async fn info(&self, section: &'static str) -> redis::RedisResult<String>;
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

    async fn scan_prefix(
        &self,
        cursor: u64,
        pattern: &str,
    ) -> redis::RedisResult<(u64, Vec<Vec<u8>>)> {
        let mut conn = self.conn.clone();
        let mut scan_cmd = redis::cmd("SCAN");
        scan_cmd
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(100)
            .query_async::<(u64, Vec<Vec<u8>>)>(&mut conn)
            .await
    }

    async fn delete_keys(&self, keys: &[String]) -> redis::RedisResult<()> {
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
