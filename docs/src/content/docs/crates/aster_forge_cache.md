---
title: "aster_forge_cache"
---

> API 参考：[docs.rs/aster_forge_cache](https://docs.rs/aster_forge_cache)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

默认 features（`memory`、`redis-rustls`）不编译 Redis，也不编译 TLS。`redis` feature 启用 Redis backend。默认 feature `redis-rustls` 在 Redis 开启时选 rustls（aws-lc-rs）：它是弱依赖 feature `aster_forge_redis?/rustls-aws-lc-rs`，不开 Redis 就不编译 TLS（#386，[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/) 2026-12-08 修订）。保留默认 feature 的产品不需要 `aster_forge_redis` 依赖就能用 `rediss://`；Cargo 合并 feature 后，cache、events、config 共用 `aster_forge_redis` 上的这一个选择。要 native-tls 或不要 TLS 的产品在用到的这几个 crate 上都写 `default-features = false`，再在 [`aster_forge_redis`](/crates/aster_forge_redis/) 上选；保留默认又选 native-tls 会得到 `aster_forge_redis` 两个后端同开的编译错误。
没有编译 TLS 后端时，`rediss://` endpoint 在构造时返回 `CacheError::RedisClient(RedisClientError::Tls(TlsNotCompiled))`，信息写明要开启的 feature。

`aster_forge_cache` 提供共享缓存抽象和内存/Redis 后端构造。公共 API 是 byte-oriented 的 object-safe trait，并通过扩展 trait 提供 JSON 便利方法。

## 适用场景

- 产品需要一个 `Arc<dyn CacheBackend>`。
- 本地开发或 Redis 不可用时回退到内存缓存。
- 多个服务复用同样的 Redis 健康检查和 fallback 逻辑。
- 需要原子 `take`、`set if absent` 或 prefix invalidation。

不适合放在这里的内容：

- 产品缓存 key 命名规范。
- 缓存失效的业务策略。
- Session、token、验证码等产品语义。

## Cargo feature

默认 feature：

- `memory`

可选 feature：

- `redis`：启用 Redis backend，连接经 `aster_forge_redis` 构造（URL 或 base URL 加凭据、`ConnectionManager` 的超时和重连上限）。Redis backend 内部使用 memory fallback，所以会自动启用 `memory`。TLS 后端见上文：默认 `redis-rustls`，否则在 `aster_forge_redis` 上选。
- `redis-rustls`（默认）：`redis` 开启时给 `aster_forge_redis` 选 `rustls-aws-lc-rs`。
- `runtime-component`：启用 `CacheHealthComponent` 等 runtime health 组件。
- `test-support`：测试专用，只在 `[dev-dependencies]` 里开。启用 `cache_backend_forward!` 宏（写 `CacheBackend` 测试替身用）和它展开所需的 `__private`；生产构建不编译，生产包装器按 `CacheBackend` 的"没有默认实现"规则自己写转发。docs.rs 不构建它。

只使用内存缓存时：

```toml
aster_forge_cache = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["memory"] }
```

使用 Redis 和标准 health component 时：

```toml
aster_forge_cache = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["redis", "runtime-component"] }
```

## 配置结构

`CacheConfig` 可以直接嵌进产品启动配置结构：

```rust
#[derive(serde::Deserialize)]
struct Config {
    #[serde(default)]
    cache: aster_forge_cache::CacheConfig,
}
```

```rust
let config = aster_forge_cache::CacheConfig {
    backend: "redis".to_string(),
    endpoint: "redis://127.0.0.1/".into(),
    default_ttl: 3600,
};
let cache = aster_forge_cache::create_cache(
    &config,
    aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
    // aster_forge_metrics 的 CacheClientMetrics（`cache` feature），或产品自己的 recorder；
    // 不计数时显式传 CacheMetrics::disabled()。
    aster_forge_cache::CacheMetrics::new(std::sync::Arc::new(
        aster_forge_metrics::CacheClientMetrics::new(&provider)?,
    )),
).await?;
```

每个构造入口（`create_cache`、`MemoryCache::new`）都必须传 `CacheMetrics`：`CacheMetrics::new(recorder)` 接入 recorder，或者显式写 `CacheMetrics::disabled()` 表示不计数。没有默认值，所以"不计数"在调用处是可见的选择。backend 在发生降级的地方自己上报 `CacheEvent`，不依赖调用方记得去记（见下文"指标"）。`aster_forge_metrics` 的 `CacheClientMetrics`（`cache` feature）是现成的 recorder。

缓存构造不涉及 GCRA：不读 `INFO`，不需要淘汰策略参数，也不要求 Redis 版本。只有用 GCRA 的产品才在启动时构造 `GcraLimiter`，由它做 Redis 版本与淘汰检查（见下文 GCRA 一节）。

默认配置使用 `memory` backend、空 `endpoint` 和 3600 秒 TTL，和 Aster 产品配置文件里的历史默认值保持一致。

`CacheConfig::normalized_backend()` 是 backend 名称的统一解析入口，会去除首尾空白并折叠 ASCII 大小写。cache factory 和标准 health check 都复用这套语义，因此 `" ReDiS "` 不会在静态校验通过后又被 factory 当成 memory。

配置文件里应该使用 `endpoint`。为了不破坏已有部署，`CacheConfig` 反序列化时仍接受历史键 `redis_url` 作为 alias；Rust API 不保留 `redis_url` 字段。反序列化拒绝未知键（与 logging 配置同样的严格度）：`[cache]` 段里拼错的字段名（如 `default_tll`）让启动失败并指名该键，不再被静默忽略后落回默认值。

`endpoint` 是 `aster_forge_utils::url::CredentialedUrl`（untagged，#626 取代了 `CacheEndpoint`）：完整 URL 字符串仍按原格式反序列化；需要传入
原始 Redis 凭据时使用结构化 inline table：

```toml
[cache]
backend = "redis"
endpoint = { base_url = "redis://cache.example:6379/0", username = "app", password = "RAW_PASSWORD" }
default_ttl = 3600
```

没有 ACL username 的 Redis 省略 `username`，或在产品映射时构造
`CredentialedUrl::Credentials { base_url, username: None, password: Some(password) }`。base URL 已带 userinfo 会被拒绝；
完整 URL 与结构化模式不会互相覆盖或重复编码。`Debug` 始终脱敏。`backend = "redis"` 时空白 endpoint 在校验和 `create_cache` 时都被拒绝（错误写出 `cache.endpoint` 或 `cache.endpoint.base_url`），`FallbackToMemory` 也不会因此启动在 fallback 上。
结构化 endpoint 可以反序列化原始 username/password；再次序列化配置时只保留非敏感的
`base_url`，不会把凭据写入 JSON、TOML、日志或运行时快照。

`create_cache()` 是唯一的构造入口，返回 `Result<Arc<dyn CacheBackend>>`；调用方用 policy 显式决定配置的 backend **不可用**时怎么办（#388）：

- `CacheBackendFailurePolicy::ReturnError`：返回错误，由产品启动层映射和处理。
- `CacheBackendFailurePolicy::FallbackToMemory`：只在 backend 不可用时（`CacheError::is_unavailable()` 为真，比如启动时 Redis 不可达）记录 warn、计数（`CacheEvent::StartedOnLocalFallback`），照样建 **Redis** cache，只是 fallback circuit 一开始就是打开的：它先用本地 memory fallback 服务，Redis 回来后按 circuit 的探测自己重连（#614）。这和运行中断连后的状态完全一样，不需要重启；以前这里建的是一个永久的 memory cache，进程不会再连 Redis，health 一直 degraded 到重启为止，多实例限流也悄悄变成了按进程。

Redis 连接用 `aster_forge_redis::connection_manager` 建的惰性 `ConnectionManager`：构造时不连接，第一条命令才连，连接失败后下一条命令自己重连。cache 构造时发一个 `PING` 判断 Redis 是否应答，这个 `PING` 的错误就是首次连接的错误。

**配置错误在两种 policy 下都返回 `Err`**（fail-fast）：未知或没编译的 backend、无效的 Redis URL 或 endpoint、没有 Redis TLS 后端时的 `rediss://`、客户端拒绝的 TLS 握手（证书不受信任或不匹配、`rediss://` 指向明文端口），以及 Redis 确定性拒绝的连接（如认证失败）。这些错误每次启动都会一样失败，降级到 memory 只会把配置错误藏起来。分类是 `CacheError::is_unavailable()` 对错误种类的穷尽 match，Redis 部分沿用 `RedisDriverError::is_unavailable()`（它按类型识别 rustls 的握手失败，不看文本）。原来那个任何错误都降级、直接返回 `Arc<dyn CacheBackend>` 的 `create_cache(config, metrics)` 已删除，`create_cache_with_policy` 改名为 `create_cache`。

`CacheError` 的 `Display` 是固定文本，不含配置值、URL 或 Redis 自己的文本（#307）：

- `InvalidConfiguration { field, problem }`：`field` 是字段名（目前只有 `backend`），`problem` 是 `CacheConfigProblem::UnknownBackend`（既不是 `memory` 也不是 `redis`）或 `BackendNotCompiled { feature }`（`redis` 但没开 `redis` feature）。
- `RedisClient(RedisClientError)`：endpoint 打不开（URL、凭据、TLS 后端、首次连接），原错误是 source。
- `RedisHealthCheck(RedisDriverError)`：Redis 对健康检查回了错误。`RedisDriverError` 来自 `aster_forge_redis`，只打印 kind 和错误码；是不是故障用它的 `is_unavailable()` 判断，不看文本。
- `RedisHealthCheckTimeout { timeout_ms }`、`RedisFallbackMode { remaining_ms }`。
- `GcraChecksFailed(GcraStartupError)`：Redis 能应答，但没通过启动时推迟的 GCRA 检查（见下文），GCRA 仍走每次调用的 fallback；source 说明哪项没过。它不是不可用（`is_unavailable()` 为假）。

GCRA 的启动检查不在构造里，所以两种 policy 都绕不过它们：Redis 应答但没通过（版本太旧、可能淘汰、拒绝 `INFO`），`GcraLimiter::new` 就拒绝启动。只有一种情况例外：Redis **不应答**，而 cache 是按 `FallbackToMemory` 建的，这时检查推迟，见下一节。Forge 只提供机制，不替产品决定 Redis 不可用时“启动失败”还是“降级运行”。

### 启动时 Redis 不可达：推迟的 GCRA 检查（#614）

`FallbackToMemory` 表示产品选择了"Redis 宕机也启动"。这时 `GcraLimiter::new` 读不到 `INFO`，如果因此拒绝启动，就等于把产品的选择收回了。所以检查推迟到 Redis 应答时再做：

```text
GcraLimiter::new 运行检查
  ├─ 通过 ───────────────────────────────────────────▶ GCRA 由 Redis 判定
  ├─ Redis 应答但没通过（太旧、会淘汰、NOPERM）────────▶ 拒绝启动（和以前一样）
  └─ Redis 不可用
       ├─ ReturnError ───────────────────────────────▶ 拒绝启动（和以前一样）
       └─ FallbackToMemory ─▶ 待检查（WARN 一次，GcraEvent::ChecksDeferred）

待检查 / 检查失败：每次 acquire 都走调用方的 GcraFallback（Local 或 Refuse），和运行中断连一样；
待检查时计 GcraEvent::RedisUnavailable（Redis 没应答），检查失败时计 GcraEvent::RedisUnfit（Redis
应答了但不合格）。circuit 放行探测时（检查失败后至少隔一个冷却期，5 秒），
一次 acquire 或一次健康检查重跑检查（同一时间只有一个调用在跑，其余直接走 fallback）：
  ├─ 通过 ────────────▶ 之后 GCRA 由 Redis 判定（INFO 一次），不再检查
  ├─ Redis 仍不可用 ──▶ circuit 重新打开，仍是待检查
  └─ Redis 应答但不合格 ▶ 检查失败：ERROR（每段失败只记一次，之后 DEBUG）、
                         每次失败计 GcraEvent::LateChecksFailed、健康检查报 degraded 并带原因
                         （CacheError::GcraChecksFailed）；GCRA 留在 fallback，之后再查，
                         Redis 修好后不用重启
```

Redis 启动时就能应答的部署不受影响：检查照旧在启动时一次做完，失败就拒绝启动。

eviction policy 属于每个 limiter，不属于 cache：上面的状态按 `RedisEvictionPolicy` 分开保存，
`GcraReady` 带着自己 limiter 的 policy，acquire 只看自己那份状态。同一个会淘汰的 Redis 上，
`RequireNoEviction` 的 limiter 留在 fallback（健康检查报原因），`AcceptEvictionRisk` 的 limiter 照常用 Redis。

## CacheBackend 边界

核心 trait：

- `backend_name` / `scope`
- `get_bytes`
- `take_bytes`
- `set_bytes`
- `set_bytes_if_absent`：返回 `SetIfAbsent::Claimed`（本次调用写入并占有了这个 key）或 `SetIfAbsent::NotClaimed`（没有占有、什么都没写：已有存活值、同一个 key 的另一次写入正在进行，或本地 reservation 集合已满——memory backend 和 Redis backend 的本地 fallback 都有）。它是 fail closed 的：拿不准自己是不是第一个写入者时一律 `NotClaimed`，nonce、防重放、槽位占用不会执行两次。TTL 为 `0` 的 `Claimed` 什么都不保留。`SetIfAbsent` 和 `FillOutcome` 都是 `#[must_use]`
- `increment`
- `check_gcra_support` / `gcra_acquire`（只经 `GcraLimiter` 调用）
- `delete`
- `delete_many`
- `lookup_in_group` / `fill_in_group` / `delete_in_group` / `delete_one_in_group` / `invalidate_group`（见下文“缓存组”）
- `health_check`

写 `CacheBackend` 测试替身时，可在 `[dev-dependencies]` 开 `test-support` feature，用 `aster_forge_cache::cache_backend_forward!` 宏转发全部方法（`except <方法>` 留给自己写覆盖），所以 `scope` / `gcra_acquire` 等没有默认实现的方法仍不能悄悄漏转发（#989）。生产包装器不用这个宏，自己写转发方法；`test-support` 不开时宏不存在，生产代码调不到它：

```rust
use std::sync::Arc;
use aster_forge_cache::{CacheBackend, cache_backend_forward};

// 测试替身：只覆盖 get_bytes，其余方法由宏转发到内层 cache。
struct Counting { inner: Arc<dyn CacheBackend> }
#[async_trait::async_trait]
impl CacheBackend for Counting {
    cache_backend_forward!(inner; except get_bytes);
    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> { self.inner.get_bytes(key).await }
}
```

`delete_one_in_group(group, leaf)` 是单条目删除（默认用 `delete_in_group(group, &[leaf])`，backend 可覆写）；`GroupFill` 是 `Clone`（clone 出来的是同一个 guard：同一 lookup 的两次 fill 只有第一次落地，失效之后两份都不写）。

`scope() -> CacheScope` 回答 backend 的状态由谁看到：memory 是 `CacheScope::Process`（每个实例各一份），Redis 是 `CacheScope::Shared`（连到同一个 Redis 的所有实例共享，Redis 暂时不可用、走本地 fallback 时也仍是 `Shared`，包括启动时就不可达的情况）。它是构造出来的 backend 的性质，不是配置。需要按"进程内还是全部署"区别行为的使用方（例如中间件的限流档位，#190）问构造出来的 backend 或 `GcraLimiter::scope()`，不要比较 `backend_name()` 或配置字符串。`scope` 没有默认实现，包装器必须转发，否则装饰器会把共享 backend 悄悄变成进程内的（或反过来）。`as_str()` 给出 `process` / `shared`，用于 `scope` 日志字段。

`CacheExt` 提供 JSON 方法：

- `get<T>`
- `set<T>`
- `take<T>`
- `lookup<T>`：读取缓存组里的条目（`CacheBackend::lookup_in_group`），反序列化失败当作未命中
- `fill<T>`：用 `lookup` 给出的 `GroupFill` 写回，返回 `FillOutcome::{Stored, NotStored}`；值无法序列化时也是 `NotStored`

JSON 反序列化失败时返回 `None`，不会抛出产品错误。对关键业务状态不要只靠这个静默行为，产品侧应该有兜底或重建逻辑。

`increment(key, delta, ttl_secs) -> Option<u64>` 是原子计数器：

- key 不存在或已过期时创建为 `delta`；否则加上 `delta` 并返回新值。并发 increment 不会丢更新；`delta` 非零时每次调用看到的新值互不相同（`delta == 0` 的并发调用可能看到相同的值）。increment 与同一 key 上的 `set_bytes_if_absent` 也是原子的：两者竞争时结果总等价于某个先后顺序（memory backend 的条件写入与计数走同一个按 key 串行化的 compute）。值以规范十进制整数存储（与 Redis `INCRBY` 相同），`get_bytes` 在两种 backend 上读到的形式一致；`set_bytes` 写入的合法计数值也会被继续累加。
- TTL 只在**创建** key 的那次调用生效，之后的 increment 不刷新也不替换过期时间：计数窗口从第一次 increment 开始，不会被延长。找到存活计数器的调用忽略 TTL 参数，`Some(0)` 也一样（照常累加并保留原过期时间）。`None` 用 backend 默认 TTL；创建 key 的调用传 `Some(0)` 时返回新值但不保留任何东西（与 `set_bytes` 的零 TTL 语义一致）。已经存在且没有过期时间的 key 保持没有过期时间。
- 值域为 `0..=i64::MAX`（`MAX_COUNTER_VALUE`，Redis 整数是有符号 64 位）。`delta` 或结果超过上限、现有值不是规范的非负十进制整数（如 `abc`、`007`、`-5`、`1.5`）、或 Redis 上 key 是其他类型（WRONGTYPE）时返回 `None`，key 保持原样；不会回绕也不会饱和。`parse_counter` 按同一规则解析计数值。
- Redis 用一个 Lua 脚本原子完成（检查、`INCRBY`、仅创建时 `EXPIRE`），只用 `EVAL`，不提高 Redis 版本要求；新值以字符串返回，避免 Lua double 让超过 2^53 的值失真。memory 用 moka 的按 key 串行化 compute，过期时间沿用创建时的值。
- 失败约定与其他写操作一致：Redis 不可用或命令错误时在本地 fallback 计数（计数只在本实例内，恢复后 Redis 重新权威并清除本地影子）；值被拒绝（nil 回复）不是故障，不会转去本地计数，也不会打开 circuit。
- trait 方法没有默认实现：不能原子计数的 backend 返回 `None`，包装器必须转发，避免装饰器悄悄丢掉计数。

GCRA（"leaky bucket as a meter"，crates.io 发布限流和 `governor` 用的同一种算法）配额（#189、#206）只经 `GcraLimiter` 使用：

```rust
use aster_forge_cache::{
    GcraDecision, GcraError, GcraFallback, GcraLimitConfig, GcraLimiter, GcraRefusal,
    RedisEvictionPolicy,
};

// 产品的 `[rate_limit]` 配置：各档位（auth、public、api、write 等是产品语义）都是
// GcraLimitConfig，加一个 redis_eviction；非法值在加载配置时就失败。
#[derive(serde::Deserialize)]
struct RateLimitConfig {
    #[serde(default)]
    redis_eviction: RedisEvictionPolicy,
    second_factor: GcraLimitConfig,
}

// 启动时构造一次：在 Redis 上检查版本与淘汰设置，失败就拒绝启动。
// time_source：进程唯一的 Arc<dyn TimeSource>（#443），memory backend 和 Redis 回落的本地 bucket 读它。
let limiter = GcraLimiter::new(cache.clone(), config.rate_limit.redis_eviction, time_source.clone()).await?;

match limiter.acquire(&key, config.rate_limit.second_factor, GcraFallback::Local).await {
    Ok(outcome) => match outcome.decision() {
        GcraDecision::Allowed { remaining } => { /* 放行 */ }
        GcraDecision::Limited { retry_after } => { /* 429 + Retry-After */ }
        GcraDecision::Refused { reason: GcraRefusal::CapacityExhausted } => { /* 不放行，与限流区分 */ }
    },
    Err(GcraError::InvalidKey { .. }) => { /* 调用方的 bug：key 超过 512 字节 */ }
    Err(_) => { /* 没有判定：保护凭据的配额按"不放行"处理 */ }
}
```

```toml
[rate_limit]
redis_eviction = "require_no_eviction"  # 默认值，可省略
second_factor = { seconds_per_request = 60, burst_size = 5 }
```

- **配置类型**：`GcraLimitConfig { seconds_per_request, burst_size }` 与中间件的进程内限流（`rate_limit_quota`、`NormalizedStringRateLimiter`、IP 限流）共用，同一个档位在两处含义相同（中间件有一个并排测试，governor 与 GCRA 对同一组时间点给出相同结果）。它构造即有效：`GcraLimitConfig::new` 与反序列化都拒绝 `burst_size × seconds_per_request` 超过 `MAX_GCRA_SPAN`（100 年）的值，未知字段也拒绝。需要亚秒周期时在代码里用 `GcraLimit::new`，`GcraLimit::from(config)` 两者互通。
- **启动检查（fail-fast）**：`GcraLimiter::new(cache, redis_eviction, time_source.clone())` 调一次 backend 的 `check_gcra_support`。memory backend 没有可检查的；不能原子判定的 backend（如 noop）返回 `GcraStartupError::Unsupported`。Redis 上：
  - `INFO server`：低于 Redis 5.0 返回 `RedisVersionUnsupported`（错误信息写明版本要求），读不到版本返回 `RedisVersionUnknown`。脚本先读 `TIME` 再写入，需要 effects replication，所以要求 5.0。
  - `INFO memory`（不用 `CONFIG GET`，托管 Redis 常禁用 `CONFIG`）：按 `redis_eviction` 处理，见下文。
  - Redis 拒绝某条 `INFO`（比如 ACL 返回 `NOPERM`）时返回 `RedisCheckRefused { command, error }`；不可达或瞬时状态时返回 `RedisUnavailable { command, error }`；在操作超时内没有回答时返回 `RedisTimedOut { command, timeout_ms }`。`error` 是 `RedisDriverError` source，按 `RedisDriverError::is_unavailable()` 区分，不看错误文本，`Display` 也不带 Redis 的回复。三者都拒绝启动。
- **`redis_eviction`（默认 `require_no_eviction`，fail-fast）**：Redis 在内存压力下淘汰一个存活的 GCRA 桶，下一次获取就会把它当成满桶，最多多放行 `B` 次，而且 Redis 正常回答，`GcraFallback` 不会介入。这会悄悄削弱安全限流，所以默认拒绝启动，放宽要在配置里显式写出：
  - `require_no_eviction`（默认）：只接受 `maxmemory:0` 或 `maxmemory_policy:noeviction`。其他设置返回 `GcraStartupError::RedisEvictionUnsafe { maxmemory, policy }`，字段缺失或无法解析返回 `RedisEvictionUnknown { field }`，`INFO memory` 被拒绝或不可达也拒绝启动。错误信息写明读到的值、改法和 `redis_eviction = "accept_eviction_risk"`。只在启动时检查一次：这个设置要写进部署的 Redis 配置里。
  - `accept_eviction_risk`：用于同时充当通用缓存、需要淘汰的 Redis。总是启动；读到的设置会淘汰（或读不出，包括 `INFO memory` 被拒绝）时，启动时记一次 warn，带上读到的 `maxmemory` 和 `maxmemory_policy`，并接受上面的最坏情况。设置不淘汰时不记日志。
  - 保护凭据的限流应保持默认，必要时给它一个独立的、不淘汰的 Redis。缓存本身不受这个设置影响：会淘汰的 Redis 照样可以做通用缓存。
- **构造即保证**：`CacheBackend::gcra_acquire` 要一个 `&GcraReady` 证明，它只能由 `GcraLimiter::new` 在检查通过后构造，且不是 `Clone`/`Copy`，包装器只能转发、不能留存。所以产品没法绕过启动检查直接调 backend。`check_gcra_support` 和 `gcra_acquire` 都没有默认实现，包装器必须转发两者，否则装饰器会悄悄跳过内层 backend 的检查。
- **范围**：`GcraLimiter::scope()` 和 `GcraLimiter::backend_name()` 转发它所在 cache 的 `scope()` 和 `backend_name()`；中间件的限流档位据此在进程内（governor）和全部署（本 GCRA）之间选择，产品只需建一个 `GcraLimiter`。
- **时钟**：`GcraLimiter::new` 的第三个参数是进程唯一的 `Arc<dyn aster_forge_utils::time::TimeSource>`，与 `aster_forge_db::clock::Clock::new` 用的是同一个（生产 `SystemClock`，测试 utils `test-support` 的 `ManualClock`；#443 起没有默认系统时钟，也没有 `with_clock`）；它只用于 memory backend 和 Redis 的本地 fallback，Redis 本身总用服务端 `TIME`。

- **保证**：桶允许一次突发 `B`（`limit.burst()`），之后每个周期 `T`（`limit.period()`）再放行一次。**任意**长度为 `t` 的区间内至多放行 `B + t/T` 次，不存在窗口边界上的例外（固定窗口计数器在边界附近会放行两倍）。
- **独立的命名空间（结构保证）**：GCRA 桶不是字节 API 的 key。任何 `get_bytes`、`set_bytes`、`delete`、`take_bytes` 或缓存组调用都读不到、写不了、也重置不了桶，两种 backend 都一样。
  - Redis 上，桶的 key 以 `\xff\xfe` 开头，后面是保留前缀，再接调用方的 key。字节 API 的 key 是 `&str`，而合法 UTF-8 字符串不会以 `0xFF` 开头，所以从类型上就不可能撞上。缓存组的 key 以 `\xff\xfd` 开头，同样碰不到桶。
  - memory 上，桶存在独立的表里，不在 moka 中。
  - 因此 #189 不提供重置：桶按每个周期一次自行回填。
- **原子**：读取、判定、写回对单个桶原子，`M` 个并发尝试打在满桶 `B` 上恰好放行 `min(M, B)`。被限流（`Limited`）或被拒绝（`Refused`）的尝试不写任何东西，不消耗配额；`retry_after` 不为零，向上取整到整微秒。
- **时间**：
  - Redis 在脚本里用服务端 `TIME` 判定，所有实例共用一个时钟，实例间的时钟偏差因此不存在。服务端时钟向前跳会让桶提前回填，最多提前跳变的量；向后跳只会限得更严。因此要求 Redis ≥ 5.0（脚本先读 `TIME` 再写入需要 effects replication），`GcraLimiter::new` 已校验。
  - memory backend 和 Redis 的本地 fallback 拿到锁之后才读注入的 `Clock`，读到的时间不会过期；读时钟发生在锁内，时钟实现不能回调同一个 cache 的 GCRA。
  - 时钟回拨（任一时间源）只会限得更严，`GcraDecision::Limited` 的 `retry_after` 提示最多一个周期（memory 与 Lua 同样钳制）：桶照样拒绝，只是 Retry-After 不会随回拨量放大。
  - 所有数值都保持在 2^53 以下，Redis Lua（double）与 Rust 的计算逐位一致：`GcraLimit::new` 要求周期至少 1 微秒且为整微秒、`burst × period` 不超过 `MAX_GCRA_SPAN`（100 年）；时钟早于 epoch 或晚于约 2112 年时返回 `GcraError::ClockOutOfRange`。
- **有界的状态**：
  - 桶在重新装满时失效：Redis key 用绝对时间 `PEXPIREAT ceil(TAT / 1000) + 1` 毫秒过期，与写入的执行时刻无关，不会早于 TAT，最多晚 2 毫秒（`SET` 同时带一个相对 `PX`，即使 `PEXPIREAT` 被拒绝，已写入的桶也会过期）；memory 上 `TAT ≤ now` 即视为空桶。
  - **Redis 淘汰**：Redis 必须把桶保留到过期为止，即 `maxmemory 0` 或 `maxmemory-policy noeviction`。任何淘汰策略（包括 `volatile-*`，桶都带 TTL）下，桶被提前淘汰后视为满桶，最多多放行 `B` 次。`redis_eviction` 决定是拒绝启动（默认 `require_no_eviction`）还是接受这个风险并记 warn（`accept_eviction_risk`），见上文。
  - memory 的桶表每个 store 最多保存 `DEFAULT_GCRA_BUCKET_CAPACITY`（262,144）个存活的桶，可用 `with_gcra_capacity` 调整。key 最长 `MAX_GCRA_KEY_BYTES`（512 字节），超过返回 `GcraError::InvalidKey { len, max }`。
  - **权衡**：存活的桶从不淘汰，因为淘汰等于送攻击者一份新配额。代价是大量不同的 key 可以占满桶表。占满时，表会按过期顺序清掉已过期的桶；仍然满就返回 `GcraDecision::Refused { reason: CapacityExhausted }`，并记 warn（不含 key）、经 recorder 计数，调用方能把它与限流区分开。按过期顺序排列的索引让"满且无可清理"的拒绝无需扫描整表。
- **Redis 不可用时（47 于 2026-12-03 决定）**：每次调用必须显式传 `GcraFallback`，没有默认值，降级行为在调用处可见。
  - 只有"不可用"才走降级：circuit 已打开、连接失败或超时、服务端瞬时状态（`LOADING`、`TRYAGAIN` 等）。确定性命令错误（权限、脚本错误等）返回 `GcraError::CommandFailed`，无论选哪种 fallback：否则一个拒绝脚本的 Redis 会在健康检查正常的情况下，悄悄把所有配额都变成单实例的。
  - **推荐 `GcraFallback::Local`**：运行中的系统遇到不受自己控制的故障时降级，而不是硬拒绝（fail-fast 只适用于启动）。由本实例的本地桶判定，`outcome.source()` 为 `GcraSource::LocalFallback`，每次记 warn（不含 key），并经 recorder 上报 `GcraEvent::RedisUnavailable` 与 `GcraEvent::FallbackUsed`。
    - **最坏情况**：故障期间每个实例各有一个桶。攻击者把尝试分散到 `N` 个实例上，一次最多得到 `N × B`，区间 `t` 内最多 `N × (B + t/T)`。
    - 本地桶与 Redis 的回答、字节影子完全隔离：故障、恢复、再故障时会延续同一个本地桶，不会被重置。
  - `GcraFallback::Refuse`：返回 `GcraError::Unavailable`，同样每次 warn 并计数。只用于确实不能降级的少数配额，在调用处写明理由。
  - 超时的结果**未知**：超时的脚本可能已经记下这次尝试，重试可能重复消耗配额；`Local` 下同一次超时还可能同时计入两边。只会多计，不会少计。
  - memory backend 没有共享存储，忽略这个参数。
- **指标**：backend 在发生的地方上报 `CacheEvent::Gcra(GcraEvent::{RedisUnavailable, FallbackUsed, CapacityExhausted { source }})`，不在锁内调用 recorder。
- **实现**：Redis 用一个 Lua 脚本原子完成（`TIME`、`GET`、计算、仅放行时 `SET ... PX`），只用 `EVAL`。memory 用一把锁保护整张桶表，锁内不 await。
- trait 方法没有默认实现：不能原子判定的 backend（如 noop）在 `check_gcra_support` 返回 `GcraStartupError::Unsupported`（于是不会有 limiter），`gcra_acquire` 返回 `GcraError::Unsupported`；包装器必须转发；crate 外的 backend 用公开的 `GcraOutcome::new(decision, source)` 构造结果。

## 指标（#205）

每一处运行时降级都记日志**并且**计数，由 backend 在发生的地方上报 `CacheMetricsRecorder::record(CacheEvent)`，不依赖调用方：

| `CacheEvent` | 何时 | 日志 |
| --- | --- | --- |
| `RedisCircuitOpened { reason: Unavailable \| Timeout }` | Redis 不可用或操作超时，fallback circuit 从关闭变为打开。每次故障只记一次：circuit 已打开时的失败、冷却期后探测仍失败都不再记 | warn |
| `RedisCircuitClosed` | circuit 打开后（含冷却期结束后的探测）第一次成功，每次故障恢复只记一次 | info |
| `RedisCommandFailed { operation }` | Redis 用确定性命令错误回答（WRONGTYPE、NOPERM、脚本错误），circuit 保持关闭。每次都计数 | 每个 operation 一次故障记一次 warn，重复记 debug，该 operation 再次成功记 info |
| `StartedOnLocalFallback` | `FallbackToMemory` 下启动时 Redis 不可用，Redis cache 在本地 fallback 上启动（circuit 打开）；Redis 回来时照常记 `RedisCircuitClosed` | warn |
| `GroupDeletesCollapsed` | Redis 没确认的组删除超过 1,024 个 key，收拢成它们根组的失效（见「缓存组」） | 该次故障首次 warn，重复 debug，追上后 info |
| `ByteDeletesEvicted` | Redis 没确认的字节键删除超过 1,024 个 key，最旧的 key 被逐出（一次可逐出多个，每个被逐出的 key 各计一次；被逐出 key 的陈旧窗口回退为它的 Redis TTL，见「Redis fallback」的字节键补删） | 首次逐出 warn，重复 debug，待删表清空时 info |
| `Gcra(GcraEvent)` | GCRA 的 `RedisUnavailable`（Redis 没应答）、`RedisUnfit`（Redis 应答但没通过推迟的检查，acquire 走了 fallback）、`FallbackUsed`、`CapacityExhausted { source }`；推迟的检查：`ChecksDeferred`（启动时推迟，一次）、`LateChecksFailed`（Redis 应答但检查没过，每次检查都计） | fallback 的使用记 debug（circuit 打开时已 warn）；bucket 表满一次故障记一次 warn，重复记 debug，再放得下新 bucket 时记 info；推迟记 warn，检查失败每段记一次 error，检查通过记 info |

选中的 backend 记一条 INFO `cache backend selected`：Redis 带 `endpoint_host`（只有主机名，不带凭据、端口、路径和查询），memory 带 `default_ttl_ms`。每次读取在 TRACE 级记 `operation`、`hit`、`source`（`redis`、`local_fallback` 或 `memory`），从不记录 key。

circuit 有三个状态：关闭、打开（冷却期内跳过 Redis）、探测（冷却期结束，操作重新访问 Redis，成功才算关闭）。之前冷却期结束时直接清空状态，之后的成功就找不到"打开"，恢复既没记日志也没计数；现在恢复一定记一次。每次打开开始一个新的 epoch：在打开之前发出的请求，其成功回答照常返回给调用方，但不能关闭新打开的 circuit，冷却期因此不会被一个迟到的旧回答提前结束。

`aster_forge_metrics::CacheClientMetrics`（`cache` feature）把这些事件记到 `aster.cache.*`：`aster.cache.redis.circuit.transitions{state, reason}`、`aster.cache.redis.command.failures{operation}`、`aster.cache.startup.fallbacks`、`aster.cache.group.delete.collapses`、`aster.cache.byte.delete.evictions`、`aster.cache.gcra.events{event, source}`。`CacheMetrics::disabled()` 什么都不记。

## 缓存组（#451）

需要一起失效的缓存条目放进一个 `CacheGroup`。`invalidate_group` 的代价和组里有多少条目无关：Redis 上是一条 `DEL`，memory 上是一次操作。它取代了原来的 `invalidate_prefix`，后者要扫描整个 keyspace（Redis `SCAN`、memory 遍历全部条目），在大 Redis 上一次要几秒。

```rust
use aster_forge_cache::{CacheExt, CacheGroup};

// 根是代码选定的 &'static str，子段可以是任何 Display 值；组可以嵌套。
fn team_access(team_id: i64) -> CacheGroup {
    CacheGroup::new("team_access").child(team_id)
}

// 读穿：先 lookup，未命中时 lookup 之后再读数据源，用 lookup 给的 fill 写回。
let lookup = cache.lookup::<CachedTeamAccess>(&team_access(team_id), &user_id.to_string()).await;
let access = match lookup.value {
    Some(access) => access,
    None => {
        let access = load_from_database(team_id, user_id).await?;
        // `NotStored` 只意味着下一次读取会再回源，读穿不需要处理它。
        let _stored = cache.fill(lookup.fill, &access, Some(60)).await;
        access
    }
};

// 变更提交之后：
cache.invalidate_group(&team_access(team_id)).await;                    // 整个组
cache.delete_in_group(&team_access(team_id), &[&user_id.to_string()]).await; // 单个条目
```

机制：

- 组的每一层（根、每个子段）有一个 **generation**。条目存储时带上它所有层的 generation（tag），只有每一层的 generation 都还是当前值时才可见。`invalidate_group` 删掉这一层的 generation；下一次 lookup 生成新的，旧 tag 的条目再也匹配不上，靠自己的 TTL 过期。失效一个组也失效它下面的所有组（`webdav_path` 包含 `webdav_path/personal:7`）。
- generation **永不复用**：Redis 用 128 位随机数，memory 用计数器。所以 generation 过期或被淘汰只会造成未命中，不会让旧条目重新可见。fill 会把组每一层 generation 的寿命延长到至少和条目一样长，所以 generation 不会在活着的条目下面过期。
- **fill 是 compare-and-set**。`lookup_in_group` 返回值和一个 `GroupFill`：未命中时留下一个标记（约一分钟），并发未命中共享同一个标记，第一个 fill 成功。`fill_in_group` 只在 lookup 之后既没有失效这个条目的任何一层组、也没有 `delete_in_group` 这个条目、也没有别的 fill 写过时才写入。因此"lookup 之后读数据源"的值，不可能在变更的失效之后被写回（读后回填竞争）。命中时的 fill 也一样，可以用来刷新。
- 保证：**`invalidate_group` 返回之后开始的 lookup，永远看不到它之前 fill 的值**，两种 backend 都成立（`tests/group_contract` 的线性一致性测试）。
- 段按长度前缀编码，`"a:b"/"c"` 和 `"a"/"b:c"` 是不同的组；组与字节 API 的 key 互不可见。`CacheGroup` 的 `Debug` 只显示根和深度，不显示子段。
- `fill_in_group` 的 TTL 语义同 `set_bytes`：`None` 用默认 TTL，`Some(0)` 删除条目并返回 `FillOutcome::NotStored`（写入成功才是 `FillOutcome::Stored`）。另一种 backend 或另一个 memory 存储发出的 fill（以及 `GroupLookup::uncached()` 的 fill）什么都不写；Redis 发出的 fill 可以由连到同一个 Redis 的任何实例使用。

Redis 的特殊情况：

- lookup 和 fill 各是一个 Lua 脚本（一次往返），脚本先调用 `redis.replicate_commands()`（Redis 7 之前 `PTTL` 是 random 命令）。多 key 脚本要求单节点 Redis，和 backend 现在的连接方式一致。
- Redis **不可用**时，组读写走本地 fallback 自己的组存储；Redis 恢复（circuit 关闭）时这些本地条目全部作废，下一次故障不会读到上一次故障期间写的值。Redis 回了**确定性命令错误**时，lookup 是不缓存的未命中（`GroupLookup::uncached()`），不读 fallback。
- Redis 没确认的删除（失效或 `delete_in_group`）会被记下，在本实例下一次从 Redis 读组之前先补删；补删成功之前本实例不从 Redis 读组。超过 1,024 个 key 时收拢成它们根组的失效（只会多失效，不会丢失效），记 `CacheEvent::GroupDeletesCollapsed` 和一次 warn，追上后 info。其他实例在补删之前仍可能读到旧值，最长到条目 TTL。
- Redis 淘汰 generation 或条目只会造成未命中。从 RDB/AOF 恢复会把补删之后的失效回滚到快照时刻，和其他缓存值一样；缓存 Redis 一般不开持久化。

memory backend 进程重启时所有条目一起消失，不存在旧值。组条目有自己的 64 MiB 预算，generation 8 MiB，与字节缓存的预算分开。

## TTL 契约

- `ttl_secs: None` 使用 backend 构造时的默认 TTL。
- `ttl_secs: Some(0)` 表示立即过期。`set_bytes` 等价于删除该 key（Redis 会拒绝 `SETEX 0`，backend 统一归一化为这个语义而不是发出非法命令）；`set_bytes_if_absent` 只报告 key 当前是否有存活值（`Claimed` 表示没有），无论结果如何都不会留下值。
- per-entry TTL 是精确的：memory backend 通过 moka 的 per-entry `Expiry` 以每个值的绝对过期时间判定，比默认 TTL 更长的条目不会被提前驱逐，`default_ttl = 0` 也不会让整个缓存变成只写不存——与 Redis SETEX 的语义一致。
- `default_ttl = 0` 时，`ttl_secs: None` 的写与显式 `Some(0)` 等价、什么都不保留：Redis 上 `set_bytes` 归一化为删除，`set_bytes_if_absent` 只报存在性，`increment` 创建即删除，`fill_in_group` 删除条目并返回 `NotStored`；memory 上值立即过期。显式给出正 TTL 的写不受默认 TTL 为 0 的影响。
- insert-if-absent 的本地 reservation 与被保护值同寿命：值过期后 key 立即可被重新 reserve 插入（零 TTL 值的 reservation 也随之立即失效，因为谁"赢得"一个立即过期的值本就不可观测）。reservation 由 RAII guard 持有：reserve 后输给并发插入的调用方在 drop 时自动释放 reservation，不会在值被 TTL 驱逐后假性阻塞后续插入。
- memory 和 Redis backend 对这些边界的行为一致，单元测试和真实 Redis 容器测试共同锁定契约。

## Redis fallback

Redis backend 有健康检查和 fallback circuit。fallback circuit 只对可用性故障打开：连接 IO 错误、cluster 连接缺失，以及 `LOADING`/`TRYAGAIN`/`CLUSTERDOWN`/`MASTERDOWN`/`READONLY` 等瞬时服务端错误。这个判断就是 `aster_forge_redis::RedisDriverError::is_unavailable()`，events 和 config 的 Redis 错误用的是同一个（#307）。确定性命令错误（如 WRONGTYPE、非法参数）只会记录 warn 并对单次操作走 fallback，不会把整个 backend 切到降级状态。

故障期写入只落在本地影子副本里。任何**成功**的 Redis 操作（`get`/`set`/`take`/`set_if_absent`）都会清除该 key 的本地影子：Redis 恢复权威地位后，影子不是冗余就是陈旧，留着它会在下一次故障时复活从未持久化的数据。

产品侧应该决定：

- 是否使用 Forge 标准 health check 暴露 Redis fallback。
- fallback 期间是否允许登录、验证码、任务调度等功能继续运行。
- 是否把 fallback 状态暴露到 metrics 或 admin overview。

Forge 只负责后端机制，不负责产品可用性策略。

### Redis 没确认的字节键删除（#923、#927、#928）

`delete`、`delete_many` 以及 `take_bytes` 的 pop 没有获得 Redis 确认（连接失败、超时或命令错误）时，这个删除会留在本实例的待补删表里；连接失败或超时时删除可能已经在 Redis 执行，所以一次失败的 `take_bytes` 不保证原值还在 Redis：

- 补删成功之前不读这个 key 的 Redis 值（`get_bytes` / `take_bytes` 只看本地影子），避免读出本该被删除的旧值。`set_bytes_if_absent` 先重放待补删；若该 key 仍在待补删表里，存在性判定同样按本地影子：本地有存活值即 `NotClaimed`，否则零 TTL 只报 `Claimed`、非零 TTL 先试 Redis NX（成功即取消待补删），NX 未命中或不可用时在本地影子写入并返回 `Claimed`——Redis 里应删的旧值不会回答 `NotClaimed`。
- `get_bytes`、`take_bytes`、`set_bytes_if_absent`、`delete`、`delete_many` 先尝试补删。非零 TTL 的 `set_bytes` 和 `increment` 不主动补删；零 TTL 的 `set_bytes` 走删除路径。空批次不发 `DEL`。
- 同一实例最多一批补删在途。若补删先取快照，同键写等该批结束，即使该键随后被逐出；读取仍按待删表使用本地影子。若写先取得待删记录，补删跳过该记录，其他键照常处理。写成功只取消自己取得的那一代；写入期间新记的删除保留。`NX` 未命中且期间有补删被跳过时，释放记录后补做一次，旧值不再被遮蔽时再尝试一次认领。
- `increment` 遇到非数字值或溢出时，脚本拒绝并返回空结果，既不取消待删也不转为本地计数。请求失败或取消不确认删除；客户端等待结束并不证明 Redis 没有执行命令。这是单实例的补删排序，不是跨连接、跨实例的分布式写入保证。
- 超过 1,024 个参数的 `delete_many` 只在 Redis 未确认时复用参数数组，在锁外排序去重；不把整个大批次复制进待删表。逐出数按原表和本批的不同键总数计算，同批同龄键不保证保留顺序。
- 表按 1,024 个 key 封顶，超过时逐出最旧的 key（一次批量删除可逐出多个）；每个被逐出的 key 各记一次 `CacheEvent::ByteDeletesEvicted`（`aster.cache.byte.delete.evictions`），首次逐出记 WARN，重复逐出记 DEBUG。补删或成功写入取消最后一条待删记录时记一次 INFO，下一轮逐出会再次告警。部分补删不重置告警。被逐出的 key 若带有过期时间，陈旧窗口回退为它的 Redis TTL；没有过期时间的 key 的旧值可能一直保留，直到显式删除成功或通过其他方式修复。
- 其他实例在本实例补删之前仍可能从 Redis 读到旧值：带过期时间的 key 最长到它的 Redis TTL；没有过期时间的 key 可能一直保留，直到显式删除成功或通过其他方式修复。

## 健康检查

需要 Cargo feature：`runtime-component`。

如果产品使用 `aster_forge_runtime::RuntimeComponentRegistry`，可以直接注册标准 cache diagnostics：

```rust
registry.register_bundle(aster_forge_cache::CacheHealthComponent::new(cache.clone()));
```

这个检查注册在 `cache` component 下，只进入 diagnostics scope，并且是 optional health check。由 backend 自己的 `health_check()` 决定（不再比较配置字符串，#614：构造出来的永远是配置的 backend）：

- 成功时返回 healthy。
- Redis 不可用（`CacheError::is_unavailable()`：circuit 打开、探测超时或失败）返回 degraded，detail `fallback = "local"`，两种 failure policy 都一样：请求仍由本地 fallback 服务（47 的决定，#614）。**`ReturnError` 下运行中断连以前是 unhealthy，现在是 degraded**：readiness 要对它做反应的部署要看 degraded。failure policy 只决定启动：启动时连不上 Redis，`ReturnError` 照旧拒绝启动。
- Redis 应答但没通过推迟的 GCRA 检查（`CacheError::GcraChecksFailed`）返回 degraded，消息带原因，detail `gcra = "fallback"`。
- 其他失败返回 unhealthy。
- report detail 都包含 `active_backend`。

产品仍然决定这个 diagnostics 结果是否影响 readiness、admin overview 或告警策略。普通产品不应该再重复写 cache backend fallback/ping 的 report 拼装。

新产品接入时用 `CacheHealthComponent::new(..)`，这样 health 也保持 component 化（`cache_health_component(..)` 只是它的转发，已删除，#608）。

## 测试要求

- memory backend 的 TTL、take、set-if-absent。
- Redis backend 可用时的读写和缓存组失效。
- 原始保留字符密码的真实 Redis 连接和读写，以及错误/debug 脱敏。
- Redis 不可用时回退 memory。
- TTL 边界：`Some(0)` 立即过期、1 秒 TTL 在服务端真实过期。
- Redis 错误分类：WRONGTYPE 等命令错误不触发 fallback circuit。
- `increment` 契约（`tests/increment_contract`，memory 与真实 Redis 跑同一套）：创建与累加、零 delta、大值与 `i64::MAX` 溢出、非整数值、零 TTL、TTL 只在创建时设置且过期后重新计数、默认 TTL、8 任务 × 50 次并发无丢失且返回值唯一、与 delete/take/delete_many 的交互、300 轮 set_if_absent 与 increment 竞争的线性一致性；Redis 专项：服务端 TTL 不被刷新、已存在无过期 key 保持无过期、WRONGTYPE 不降级；fake driver 单元测试覆盖 circuit 打开、IO 故障、命令错误回退、拒绝值不回退、超限 delta 不访问 Redis。
- 缓存组：
  - 契约（`tests/group_contract`，memory、转发包装器与真实 Redis 跑同一套）：填充与命中、JSON 形式、段编码不冲突且与字节 key 隔离、嵌套失效与兄弟隔离、读后回填（组失效、父组失效、单条删除之后 fill 都被拒绝）、命中 fill 刷新、并发未命中共享标记（串行，以及 8 个 barrier 同时启动的 fill 恰好一个成功、存储的是胜者的值）、读后回填在组的 generation 被另一次 lookup 重建之后仍被拒绝、零 TTL fill、2,000 个条目一次失效、8 个读者与 200 次失效的线性一致性（失效 `k` 返回后开始的读不会看到早于 `k` 的值）。
  - Redis 专项（`tests/redis_groups`）：lookup 创建的 generation 有填充窗口、fill 把 generation 延长到条目 TTL 且不缩短、被淘汰的 generation 是未命中且换成新值、10 与 10,000 个条目时失效都只让 keyspace 少一个 key；`--ignored` 的计时探针对比旧的 `SCAN` 失效；ACL 拒绝 `PEXPIRE` 时 fill 什么都不发布（同一受限连接上不需要延长的 fill 成功作为对照）。所有键名带随机运行 id，不依赖共享容器里的其他数据。
  - memory 单元测试：失效不碰任何条目、被淘汰的 generation、旧 tag 写入的条目不可见、`clear` 作废条目与 fill、别的存储的 fill、默认 TTL 与过期、generation 延长。
  - fake driver：lookup/fill 各一次脚本调用、失效一次 `DEL`（1 与 500 个条目）、故障期间的本地组在恢复后作废、未确认的失效在下一次 Redis 读之前补删、被拒绝的删除让 lookup 变成不缓存的未命中、超过上限收拢到根并计数、另一种 backend 与 detached 的 fill、跨越恢复的 fallback lookup（Redis 失败后、回退前 circuit 被别的操作关闭）的 fill 被拒绝。
- `gcra_acquire`：
  - 契约（`tests/gcra_contract`，memory 与转发包装器，经 `GcraLimiter` 调用，注入的手动时钟）：恰好放行 `B`、第 `B+1` 次被限流且 `retry_after` 恰为一个周期、恰好在 `T` 时放行而 `T − 1ns` 时不放行、被限流的尝试不消耗配额、`burst = 1`、时钟回拨不提前放行且 `retry_after` 不超过一个周期、最大跨度与 `u32::MAX` 突发、key 512/513 字节、时钟超出范围、首次获取与访问器、48 个并发尝试对 `B = 1/5/47` 恰好放行 `B`、字节 API 碰不到桶。
  - 桶表单元测试：恰好在 TAT 过期（TAT−1 仍存活、TAT 已空出）、恰好在容量时放行、容量 + 1 时拒绝（warn 不含 key，并计数）、按过期顺序只清理已过期的桶、表与索引大小一致、时钟在拿到锁之后读取、48 个线程恰好放行 `B`。
  - Redis：
    - 差分测试：用同一段算术脚本（时间换成固定参数），在真实 Redis 上跑 1800 个边界组合，与 Rust 的 `gcra::step` 逐一对比返回值和存储值（存储值在同一次脚本执行里读出，短 TTL 不会让它消失）。
    - 真实服务端时钟：突发与限流，且调用方时钟被忽略。
    - 4 个连接的并发恰好放行 `B`。
    - `PEXPIRETIME` 恰为 `ceil(TAT/1000) + 1` 毫秒、不早于 TAT（周期带亚毫秒余数），被限流的尝试不改变它；差分测试对每个放行的组合核对 `PEXPIREAT` 的参数。
    - 时间范围顶端（`now = 2^52`、最大跨度、`burst = 1`）连续两次：第二次是限流，不是损坏状态（Rust 与差分测试都覆盖）；`now < 0` 是时钟超出范围。
    - 脚本内的权限错误（ACL 禁止 `GET`）是 `CommandFailed` 而不是 `CorruptState`；ACL 禁止 `INFO` 时缓存照常构造、字节 API 可用，只有 `GcraLimiter::new` 以 `RedisCheckRefused { command: "INFO server" }` 拒绝启动（两种 `redis_eviction` 都一样）。
    - 保留 key 上的 WRONGTYPE 是 `CorruptState` 且不降级。
    - 缓存组失效删组条目、不删桶（用独立的 Redis db，不碰其他测试的 key）。
    - 版本检查在 5.0 两侧（`INFO server` 解析）；测试容器在两种 `redis_eviction` 下都通过启动检查。
    - ACL 只允许 `INFO server`、禁止 `INFO memory`：`accept_eviction_risk` 启动并恰好一条 warn，`require_no_eviction` 返回 `RedisCheckRefused { command: "INFO memory" }`。
    - ACL 禁止 `PEXPIREAT`：获取返回 `CommandFailed`，已写入的桶仍有过期时间。
    - 淘汰设置：`require_no_eviction` 接受 `noeviction`、`maxmemory 0`（任意策略），拒绝 `maxmemory > 0` 时的全部七种淘汰策略并写明读到的值和 `accept_eviction_risk`，字段缺失或无法解析（空、`-1`、`64mb`）也拒绝；`accept_eviction_risk` 总是启动，会淘汰或读不出时恰好一条 warn（带读到的设置），不淘汰时没有日志。真实 Redis（`maxmemory 64mb`、`allkeys-lru`）上：缓存照常可用，默认设置拒绝启动 limiter，`accept_eviction_risk` 启动并 warn 一次；其余容器测试都用默认设置跑在没有 `maxmemory` 的 Redis 上。
    - 启动检查的每种失败（fake driver）：版本过旧、`INFO server` 被拒绝/连接断开/超时、`INFO memory` 被拒绝/断开/超时，分别是对应的 `GcraStartupError`；只有 `accept_eviction_risk` 容忍读不出的 `INFO memory`，且恰好一条 warn。
    - 不能原子判定的 backend（以及转发它的包装器）在两种设置下都拒绝启动 limiter；memory backend 在两种设置下都启动，配置的限额与代码里的 `GcraLimit` 判定一致。
    - Redis 5.0 且 `lua-replicate-commands no`：会写入的获取仍然成功（脚本先开启 effects replication），整段脚本在最低支持版本上跑通。
    - 测试结束时清理本轮的桶。
  - fake driver：
    - Redis 不可达时 `Local`（本地判定、`LocalFallback`、每次 warn 不含 key、计数）。
    - `Refuse`（`Unavailable`、不写本地桶、计数）。
    - 命令错误在两种策略下都是 `CommandFailed`。
    - `Local` 下本地桶给不出判定（时钟超出范围）时只记 `RedisUnavailable`，不记 `FallbackUsed`。
    - 故障、恢复（含 Redis 回答与同名字节调用）、再故障时延续本地桶。
    - 本地桶表满时拒绝并以 `LocalFallback` 为来源计数。
    - 超长 key 不访问 Redis。
- circuit epoch：打开前发出的请求成功不会关闭新打开的 circuit，也不报恢复；打开后发出的探测才能关闭它（含探测途中又被打开的情况）。
- 指标（#205）：一次故障只记一次 `RedisCircuitOpened`（多次失败、冷却后探测失败都不重复），恢复只记一次 `RedisCircuitClosed`（冷却期结束后的探测成功也算，回归测试）；超时以 `Timeout` 为原因；每个命令错误按操作名计数且 circuit 保持关闭；构造降级到 memory 经两个入口各计一次、`ReturnError` 不计；`CacheMetrics::disabled()` 不记；`aster_forge_metrics` 的 `CacheClientMetrics` 把每种事件映射到各自的指标和标签。
- `GcraLimitConfig`：100 年跨度上下两侧（构造与反序列化一致）、零值与未知字段拒绝、序列化形状；`redis_eviction` 默认 `require_no_eviction`，蛇形拼写。
- 产品关键缓存 key 的命名和失效策略。

真实 Redis 集成测试使用 `aster_forge_test` 的共享容器（`tests/redis_container.rs`），运行：

```bash
cargo test -p aster_forge_cache --features redis
```

共享容器在多次运行之间保留数据，测试 key 必须带进程唯一前缀，crate 内的 `unique_key(...)` helper 已处理。

primitive benchmark 位于 `crates/aster_forge_cache/benches/cache.rs`，覆盖 memory backend get/set/delete 和 group invalidation。只编译 benchmark：

```bash
cargo bench -p aster_forge_cache --features memory --no-run
```

## 参考项目

- AsterDrive：适合参考复杂服务如何集中创建 cache，并在健康检查里展示 backend 状态。
- AsterYggdrasil：适合参考轻量服务如何只依赖 `CacheBackend` trait，避免业务层绑定 Redis。

## Reservation 满载行为

本地 reservation 同时维护 key 与过期时间索引，在同一个短临界区完成检查和插入；容量上限为 65536。满载且没有过期项时立即拒绝，不再每次扫描整个 map。只访问最早到期项，过期、删除和 prefix invalidation 同步清除两个索引。每 key TTL、零 TTL、RAII 释放及一胜者语义保持不变。
