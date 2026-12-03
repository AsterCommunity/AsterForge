---
title: "aster_forge_cache"
---

> API 参考：[docs.rs/aster_forge_cache](https://docs.rs/aster_forge_cache)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

Redis 连接默认通过 rustls (`redis` feature)。需要平台 TLS 时，关闭默认 features 并使用 `redis-native-tls`；内存 backend 不编译任何 TLS 后端。

`aster_forge_cache` 提供共享缓存抽象和内存/Redis 后端构造。公共 API 是 byte-oriented 的 object-safe trait，并通过扩展 trait 提供 JSON 便利方法。

## 适用场景

- 产品需要一个 `Arc<dyn CacheBackend>`。
- 本地开发或 Redis 不可用时回退到内存缓存。
- 多个服务复用同样的 Redis 健康检查和 fallback 逻辑。
- 需要原子 `take`、`set if absent` 或 prefix invalidation。
- 需要 Bloom filter 为 cache-aside 查询提供低成本的存在性预筛选。

不适合放在这里的内容：

- 产品缓存 key 命名规范。
- 缓存失效的业务策略。
- Session、token、验证码等产品语义。

## Cargo feature

默认 feature：

- `memory`

可选 feature：

- `bloom`：启用并发 Bloom filter 和原子流式重建 session。
- `redis`：启用 Redis backend。Redis backend 内部使用 memory fallback，所以会自动启用 `memory`。
- `runtime-component`：启用 `cache_health_component(...)` 等 runtime health 组件。

只使用内存缓存时：

```toml
aster_forge_cache = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["memory"] }
```

使用 Redis 和标准 health component 时：

```toml
aster_forge_cache = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["redis", "runtime-component"] }
```

同时使用 Bloom 和内存/Redis backend 时：

```toml
aster_forge_cache = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["bloom", "redis"] }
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
let cache = aster_forge_cache::create_cache_with_policy(
    &config,
    aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
    // 产品的 recorder；不计数时显式传 CacheMetrics::disabled()。
    aster_forge_cache::CacheMetrics::new(cache_metrics_recorder),
    // Redis 必须不淘汰 GCRA 桶，否则启动失败；见下文。
    aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
).await?;
```

每个构造入口（`create_cache_with_policy`、`create_cache`、`MemoryCache::new`、`RedisCache::new`、`RedisCache::from_credentials`）都必须传 `CacheMetrics`：`CacheMetrics::new(recorder)` 接入产品的 `CacheMetricsRecorder`，或者显式写 `CacheMetrics::disabled()` 表示不计数。没有默认值，所以"不计数"在调用处是可见的选择。backend 在发生降级的地方自己上报（见下文 `GcraEvent`），不依赖调用方记得去记。`aster_forge_metrics` 的实现（`cache` feature）会在后续 PR 中提供。

Redis backend 在连接时读取 `INFO server`。服务端低于 Redis 5.0 时构造失败，返回 `CacheError::RedisVersionUnsupported`，错误信息写明版本要求；`INFO server` 里读不到版本时返回 `CacheError::RedisVersionUnknown`；Redis 拒绝 `INFO`（比如 ACL 返回 `NOPERM`）时返回 `CacheError::RedisStartupCheckRefused { command, error }`，带上 Redis 自己的错误；只有不可达、超时等不可用错误才是 `CacheError::RedisConnection`（按 redis 错误的结构化类型区分，不看错误文本）。旧版本因此在启动时就被拒绝，而不是到运行时才以脚本错误的形式出现。

Redis 的构造入口（`RedisCache::new`、`RedisCache::from_credentials`、`create_cache_with_policy`、`create_cache`）还必须传 `GcraEvictionPolicy`，同样没有默认值：Redis 在内存压力下淘汰一个存活的 GCRA 桶，下一次获取就会把它当成满桶，最多多放行 `B` 次，而且 Redis 正常回答，`GcraFallback` 不会介入。这会悄悄削弱安全限流，所以要在启动时由产品显式选择：

- `RequireNoEviction`：连接时读取 `INFO memory`（不用 `CONFIG GET`，托管 Redis 常禁用 `CONFIG`，而 `INFO` 构造时本来就需要）。只接受 `maxmemory:0` 或 `maxmemory_policy:noeviction`。其他设置构造失败，返回 `CacheError::RedisEvictionUnsafe { maxmemory, policy }`，错误信息写明读到的值和改法；字段缺失或无法解析时返回 `CacheError::RedisEvictionUnknown { field }`。只在启动时检查一次：这个设置要写进部署的 Redis 配置里。
- `AcceptEvictionRisk`：用于同时充当通用缓存、需要淘汰的 Redis。总是构造成功；读到的设置会淘汰（或读不出）时，启动时记一次 warn，带上读到的 `maxmemory` 和 `maxmemory_policy`，并接受上面的最坏情况。设置不淘汰时不记日志。

保护凭据的限流应选 `RequireNoEviction`，必要时给它一个独立的、不淘汰的 Redis。`RequireNoEviction` 下 Redis 拒绝 `INFO memory`（比如 ACL 只允许 `INFO server`）时返回 `CacheError::RedisStartupCheckRefused`；`AcceptEvictionRisk` 下则记一次 warn 后照常构造。这些都是启动配置错误，`CacheBackendFailurePolicy::FallbackToMemory` 不会把它们降级到 memory（见下文）。

默认配置使用 `memory` backend、空 `endpoint` 和 3600 秒 TTL，和 Aster 产品配置文件里的历史默认值保持一致。

`CacheConfig::normalized_backend()` 是 backend 名称的统一解析入口，会去除首尾空白并折叠 ASCII 大小写。cache factory 和标准 health check 都复用这套语义，因此 `" ReDiS "` 不会在静态校验通过后又被 factory 当成 memory。

配置文件里应该使用 `endpoint`。为了不破坏已有部署，`CacheConfig` 反序列化时仍接受历史键 `redis_url` 作为 alias；Rust API 不保留 `redis_url` 字段。

`endpoint` 是 untagged `CacheEndpoint`：旧的完整 URL 字符串仍按原格式反序列化；需要传入
原始 Redis 凭据时使用结构化 inline table：

```toml
[cache]
backend = "redis"
endpoint = { base_url = "redis://cache.example:6379/0", username = "app", password = "RAW_PASSWORD" }
default_ttl = 3600
```

没有 ACL username 的 Redis 使用 `username = ""` 或在产品映射时构造
`CacheEndpoint::credentials(base_url, None, Some(password))`。base URL 已带 userinfo 会被拒绝；
完整 URL 与结构化模式不会互相覆盖或重复编码。`CacheEndpoint` 的 `Debug` 始终脱敏。
结构化 endpoint 可以反序列化原始 username/password；再次序列化配置时只保留非敏感的
`base_url`，不会把凭据写入 JSON、TOML、日志或运行时快照。

`create_cache_with_policy()` 让调用方显式决定 backend 构造失败时的行为，并返回 `Result<Arc<dyn CacheBackend>>`：

- `CacheBackendFailurePolicy::ReturnError`：保留 Redis 连接错误或未知 backend 配置错误，由产品启动层映射和处理。
- `CacheBackendFailurePolicy::FallbackToMemory`：记录 warn 并创建 memory backend（比如启动时 Redis 不可达）。

启动配置错误在两种 policy 下都让构造失败（fail-fast）：Redis 低于 5.0 或读不到版本（`RedisVersionUnsupported`、`RedisVersionUnknown`），以及 `RequireNoEviction` 下会淘汰或读不到淘汰设置的 Redis（`RedisEvictionUnsafe`、`RedisEvictionUnknown`），还有 Redis 拒绝启动检查命令（`RedisStartupCheckRefused`）。否则一个 `FallbackToMemory` 就能绕过这些启动检查。

`create_cache()` 等同于 `FallbackToMemory`，返回 `Result`：启动配置错误同样返回给调用方，其余构造错误降级到 memory；新的 runtime assembly 应优先调用显式 policy API。Forge 只提供机制，不替产品决定“启动失败”还是“降级运行”。

## CacheBackend 边界

核心 trait：

- `get_bytes`
- `take_bytes`
- `set_bytes`
- `set_bytes_if_absent`
- `increment`
- `gcra_acquire`
- `delete`
- `delete_many`
- `invalidate_prefix`
- `health_check`

`CacheExt` 提供 JSON 方法：

- `get<T>`
- `set<T>`
- `take<T>`

JSON 反序列化失败时返回 `None`，不会抛出产品错误。对关键业务状态不要只靠这个静默行为，产品侧应该有兜底或重建逻辑。

`increment(key, delta, ttl_secs) -> Option<u64>` 是原子计数器：

- key 不存在或已过期时创建为 `delta`；否则加上 `delta` 并返回新值。并发 increment 不会丢更新；`delta` 非零时每次调用看到的新值互不相同（`delta == 0` 的并发调用可能看到相同的值）。increment 与同一 key 上的 `set_bytes_if_absent` 也是原子的：两者竞争时结果总等价于某个先后顺序（memory backend 的条件写入与计数走同一个按 key 串行化的 compute）。值以规范十进制整数存储（与 Redis `INCRBY` 相同），`get_bytes` 在两种 backend 上读到的形式一致；`set_bytes` 写入的合法计数值也会被继续累加。
- TTL 只在**创建** key 的那次调用生效，之后的 increment 不刷新也不替换过期时间：计数窗口从第一次 increment 开始，不会被延长。找到存活计数器的调用忽略 TTL 参数，`Some(0)` 也一样（照常累加并保留原过期时间）。`None` 用 backend 默认 TTL；创建 key 的调用传 `Some(0)` 时返回新值但不保留任何东西（与 `set_bytes` 的零 TTL 语义一致）。已经存在且没有过期时间的 key 保持没有过期时间。
- 值域为 `0..=i64::MAX`（`MAX_COUNTER_VALUE`，Redis 整数是有符号 64 位）。`delta` 或结果超过上限、现有值不是规范的非负十进制整数（如 `abc`、`007`、`-5`、`1.5`）、或 Redis 上 key 是其他类型（WRONGTYPE）时返回 `None`，key 保持原样；不会回绕也不会饱和。`parse_counter` 按同一规则解析计数值。
- Redis 用一个 Lua 脚本原子完成（检查、`INCRBY`、仅创建时 `EXPIRE`），只用 `EVAL`，不提高 Redis 版本要求；新值以字符串返回，避免 Lua double 让超过 2^53 的值失真。memory 用 moka 的按 key 串行化 compute，过期时间沿用创建时的值。
- 失败约定与其他写操作一致：Redis 不可用或命令错误时在本地 fallback 计数（计数只在本实例内，恢复后 Redis 重新权威并清除本地影子）；值被拒绝（nil 回复）不是故障，不会转去本地计数，也不会打开 circuit。
- trait 方法没有默认实现：不能原子计数的 backend 返回 `None`，包装器必须转发，避免装饰器悄悄丢掉计数。

`gcra_acquire(key, limit, clock, fallback) -> Result<GcraOutcome, GcraError>` 是原子的 GCRA（"leaky bucket as a meter"，crates.io 发布限流和 `governor` 用的同一种算法）配额（#189）：

```rust
use aster_forge_cache::{GcraDecision, GcraError, GcraFallback, GcraLimit, GcraRefusal, SystemGcraClock};

// 突发 5 次，之后每 60 秒一次；产品启动时构造一次，非法配置在启动时失败。
let limit = GcraLimit::new(Duration::from_secs(60), NonZeroU32::new(5).unwrap())?;
match cache.gcra_acquire(&key, limit, &SystemGcraClock, GcraFallback::Local).await {
    Ok(outcome) => match outcome.decision() {
        GcraDecision::Allowed { remaining } => { /* 放行 */ }
        GcraDecision::Limited { retry_after } => { /* 429 + Retry-After */ }
        GcraDecision::Refused { reason: GcraRefusal::CapacityExhausted } => { /* 不放行，与限流区分 */ }
        // GcraRefusal 是 #[non_exhaustive]：以后新增的拒绝原因同样不放行。
        GcraDecision::Refused { .. } => { /* 不放行 */ }
    },
    Err(GcraError::InvalidKey { .. }) => { /* 调用方的 bug：key 超过 512 字节 */ }
    Err(_) => { /* 没有判定：保护凭据的配额按"不放行"处理 */ }
}
```

- **保证**：桶允许一次突发 `B`（`limit.burst()`），之后每个周期 `T`（`limit.period()`）再放行一次。**任意**长度为 `t` 的区间内至多放行 `B + t/T` 次，不存在窗口边界上的例外（固定窗口计数器在边界附近会放行两倍）。
- **独立的命名空间（结构保证）**：GCRA 桶不是字节 API 的 key。任何 `get_bytes`、`set_bytes`、`delete`、`take_bytes`、`invalidate_prefix` 调用都读不到、写不了、也重置不了桶，两种 backend 都一样。
  - Redis 上，桶的 key 以 `\xff\xfe` 开头，后面是保留前缀，再接调用方的 key。字节 API 的 key 是 `&str`，而合法 UTF-8 字符串不会以 `0xFF` 开头，所以从类型上就不可能撞上。`invalidate_prefix("")` 扫描到的非 UTF-8 key 也不会被删除。
  - memory 上，桶存在独立的表里，不在 moka 中。
  - 因此 #189 不提供重置：桶按每个周期一次自行回填。
- **原子**：读取、判定、写回对单个桶原子，`M` 个并发尝试打在满桶 `B` 上恰好放行 `min(M, B)`。被限流（`Limited`）或被拒绝（`Refused`）的尝试不写任何东西，不消耗配额；`retry_after` 不为零，向上取整到整微秒。
- **时间**：
  - Redis 在脚本里用服务端 `TIME` 判定，所有实例共用一个时钟，实例间的时钟偏差因此不存在。服务端时钟向前跳会让桶提前回填，最多提前跳变的量；向后跳只会限得更严。`gcra_acquire` 因此要求 Redis ≥ 5.0（脚本先读 `TIME` 再写入需要 effects replication），构造时已校验。
  - memory backend 和 Redis 的本地 fallback 拿到锁之后才读注入的 `GcraClock`，读到的时间不会过期。
  - 所有数值都保持在 2^53 以下，Redis Lua（double）与 Rust 的计算逐位一致：`GcraLimit::new` 要求周期至少 1 微秒且为整微秒、`burst × period` 不超过 `MAX_GCRA_SPAN`（100 年）；时钟早于 epoch 或晚于约 2112 年时返回 `GcraError::ClockOutOfRange`。
- **有界的状态**：
  - 桶在重新装满时失效：Redis key 用绝对时间 `PEXPIREAT ceil(TAT / 1000) + 1` 毫秒过期，与写入的执行时刻无关，不会早于 TAT，最多晚 2 毫秒（`SET` 同时带一个相对 `PX`，即使 `PEXPIREAT` 被拒绝，已写入的桶也会过期）；memory 上 `TAT ≤ now` 即视为空桶。
  - **Redis 淘汰**：Redis 必须把桶保留到过期为止，即 `maxmemory 0` 或 `maxmemory-policy noeviction`。任何淘汰策略（包括 `volatile-*`，桶都带 TTL）下，桶被提前淘汰后视为满桶，最多多放行 `B` 次。构造时的 `GcraEvictionPolicy` 决定是拒绝启动（`RequireNoEviction`）还是接受这个风险并记 warn（`AcceptEvictionRisk`），见上文。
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
- **指标**：backend 在发生的地方经 `CacheMetricsRecorder::record_gcra` 上报 `GcraEvent::{RedisUnavailable, FallbackUsed, CapacityExhausted { source }}`，不在锁内调用 recorder。
- **实现**：Redis 用一个 Lua 脚本原子完成（`TIME`、`GET`、计算、仅放行时 `SET ... PX`），只用 `EVAL`。memory 用一把锁保护整张桶表，锁内不 await。
- trait 方法没有默认实现：不能原子判定的 backend（如 noop）返回 `GcraError::Unsupported`，包装器必须转发；crate 外的 backend 用公开的 `GcraOutcome::new(decision, source)` 构造结果。

`invalidate_prefix(prefix)` 的前缀按**字面**语义处理。Redis backend 用 SCAN MATCH（glob 语法）实现，内部会先转义前缀里的 `\`、`*`、`?`、`[`、`]` 再拼通配符——产品侧可以安全地把含用户可控部分的 key 前缀传进来，不会因为 glob 元字符误删非预期 key 或漏删目标 key。

## TTL 契约

- `ttl_secs: None` 使用 backend 构造时的默认 TTL。
- `ttl_secs: Some(0)` 表示立即过期。`set_bytes` 等价于删除该 key（Redis 会拒绝 `SETEX 0`，backend 统一归一化为这个语义而不是发出非法命令）；`set_bytes_if_absent` 只报告 key 当前是否有存活值，无论结果如何都不会留下值。
- per-entry TTL 是精确的：memory backend 通过 moka 的 per-entry `Expiry` 以每个值的绝对过期时间判定，比默认 TTL 更长的条目不会被提前驱逐，`default_ttl = 0` 也不会让整个缓存变成只写不存——与 Redis SETEX 的语义一致。
- insert-if-absent 的本地 reservation 与被保护值同寿命：值过期后 key 立即可被重新 reserve 插入（零 TTL 值的 reservation 也随之立即失效，因为谁"赢得"一个立即过期的值本就不可观测）。reservation 由 RAII guard 持有：reserve 后输给并发插入的调用方在 drop 时自动释放 reservation，不会在值被 TTL 驱逐后假性阻塞后续插入。
- memory 和 Redis backend 对这些边界的行为一致，单元测试和真实 Redis 容器测试共同锁定契约。

## Redis fallback

Redis backend 有健康检查和 fallback circuit。fallback circuit 只对可用性故障打开：连接 IO 错误、cluster 连接缺失，以及 `LOADING`/`TRYAGAIN`/`CLUSTERDOWN`/`MASTERDOWN`/`READONLY` 等瞬时服务端错误。确定性命令错误（如 WRONGTYPE、非法参数）只会记录 warn 并对单次操作走 fallback，不会把整个 backend 切到降级状态。

故障期写入只落在本地影子副本里。任何**成功**的 Redis 操作（`get`/`set`/`take`/`set_if_absent`）都会清除该 key 的本地影子：Redis 恢复权威地位后，影子不是冗余就是陈旧，留着它会在下一次故障时复活从未持久化的数据。

产品侧应该决定：

- 是否使用 Forge 标准 health check 暴露 Redis fallback。
- fallback 期间是否允许登录、验证码、任务调度等功能继续运行。
- 是否把 fallback 状态暴露到 metrics 或 admin overview。

Forge 只负责后端机制，不负责产品可用性策略。

## Bloom filter

`bloom` feature 提供：

- `aster_forge_cache::bloom::BloomConfig`
- `aster_forge_cache::bloom::BloomFilter`
- `aster_forge_cache::bloom::BloomRebuild`
- `aster_forge_cache::bloom::BloomError`

产品直接组合这些 primitive，并保留自己的查询顺序、key 规范、TTL、持久化来源和 false-positive 处理：

```rust
use std::sync::Arc;

use aster_forge_cache::bloom::{BloomConfig, BloomFilter};

let filter = Arc::new(BloomFilter::new(BloomConfig::new(10_000, 0.001))?);
filter.insert("short-code");

if filter.contains("short-code") {
    // Continue with the product-owned negative/object/storage lookup chain.
}
```

大数据集重建使用 `start_rebuild()` 创建 session，逐批调用 `insert_many()`，数据源完整结束后再 `commit()`。commit 前读取端继续使用旧 filter；重建期间的并发 `insert()` 会被记录并合并到新 filter。数据源报错时直接丢弃 session，旧 filter 保持可用。

同一 filter 只允许一个 active rebuild。重建期间再次调用 `start_rebuild()` 或 `clear()` 会返回 `BloomError::RebuildInProgress`，避免清空并发写入 buffer。

## 健康检查

需要 Cargo feature：`runtime-component`。

如果产品使用 `aster_forge_runtime::RuntimeComponentRegistry`，可以直接注册标准 cache diagnostics：

```rust
registry.register_bundle(aster_forge_cache::cache_health_component(
    config.cache.clone(),
    cache.clone(),
));
```

这个检查注册在 `cache` component 下，只进入 diagnostics scope，并且是 optional health check。行为：

- 配置 backend 和 active backend 不一致时返回 degraded，例如 Redis 初始化失败后回退 memory。
- active backend `health_check()` 成功时返回 healthy。
- active backend `health_check()` 失败时返回 unhealthy。
- report detail 会包含 `active_backend`，fallback 时还会包含 `configured_backend`。

产品仍然决定这个 diagnostics 结果是否影响 readiness、admin overview 或告警策略。普通产品不应该再重复写 cache backend fallback/ping 的 report 拼装。

新产品接入时优先使用 `cache_health_component(...)`，这样 health 也保持 component 化。低层 registry 注册函数是 crate 内部实现细节，不作为子系统 API 暴露。

## 测试要求

- memory backend 的 TTL、take、set-if-absent。
- Redis backend 可用时的读写和 prefix invalidation。
- 原始保留字符密码的真实 Redis 连接和读写，以及错误/debug 脱敏。
- Redis 不可用时回退 memory。
- TTL 边界：`Some(0)` 立即过期、1 秒 TTL 在服务端真实过期。
- Redis 错误分类：WRONGTYPE 等命令错误不触发 fallback circuit。
- `increment` 契约（`tests/increment_contract`，memory 与真实 Redis 跑同一套）：创建与累加、零 delta、大值与 `i64::MAX` 溢出、非整数值、零 TTL、TTL 只在创建时设置且过期后重新计数、默认 TTL、8 任务 × 50 次并发无丢失且返回值唯一、与 delete/take/invalidate_prefix/delete_many 的交互、300 轮 set_if_absent 与 increment 竞争的线性一致性；Redis 专项：服务端 TTL 不被刷新、已存在无过期 key 保持无过期、WRONGTYPE 不降级；fake driver 单元测试覆盖 circuit 打开、IO 故障、命令错误回退、拒绝值不回退、超限 delta 不访问 Redis。
- `gcra_acquire`：
  - 契约（`tests/gcra_contract`，memory 与转发包装器，注入的手动时钟）：恰好放行 `B`、第 `B+1` 次被限流且 `retry_after` 恰为一个周期、恰好在 `T` 时放行而 `T − 1ns` 时不放行、被限流的尝试不消耗配额、`burst = 1`、时钟回拨不提前放行、最大跨度与 `u32::MAX` 突发、key 512/513 字节、时钟超出范围、首次获取与访问器、48 个并发尝试对 `B = 1/5/47` 恰好放行 `B`、字节 API 碰不到桶。
  - 桶表单元测试：恰好在 TAT 过期（TAT−1 仍存活、TAT 已空出）、恰好在容量时放行、容量 + 1 时拒绝（warn 不含 key，并计数）、按过期顺序只清理已过期的桶、表与索引大小一致、时钟在拿到锁之后读取、48 个线程恰好放行 `B`。
  - Redis：
    - 差分测试：用同一段算术脚本（时间换成固定参数），在真实 Redis 上跑 1800 个边界组合，与 Rust 的 `gcra::step` 逐一对比返回值和存储值（存储值在同一次脚本执行里读出，短 TTL 不会让它消失）。
    - 真实服务端时钟：突发与限流，且调用方时钟被忽略。
    - 4 个连接的并发恰好放行 `B`。
    - `PEXPIRETIME` 恰为 `ceil(TAT/1000) + 1` 毫秒、不早于 TAT（周期带亚毫秒余数），被限流的尝试不改变它；差分测试对每个放行的组合核对 `PEXPIREAT` 的参数。
    - 时间范围顶端（`now = 2^52`、最大跨度、`burst = 1`）连续两次：第二次是限流，不是损坏状态（Rust 与差分测试都覆盖）；`now < 0` 是时钟超出范围。
    - 脚本内的权限错误（ACL 禁止 `GET`）是 `CommandFailed` 而不是 `CorruptState`；ACL 禁止 `INFO` 时构造失败并带 Redis 的错误。
    - 保留 key 上的 WRONGTYPE 是 `CorruptState` 且不降级。
    - `invalidate_prefix("")` 删字节 key、不删桶（用独立的 Redis db，不碰其他测试的 key）。
    - 版本检查在 5.0 两侧（`INFO server` 解析）。
    - ACL 只允许 `INFO server`、禁止 `INFO memory`：`AcceptEvictionRisk` 构造成功并恰好一条 warn，`RequireNoEviction` 返回 `RedisStartupCheckRefused`；`INFO memory` 读取时的不可用错误仍是 `RedisConnection`。
    - ACL 禁止 `PEXPIREAT`：获取返回 `CommandFailed`，已写入的桶仍有过期时间。
    - 五种启动配置错误在 `FallbackToMemory` 与 `ReturnError` 下都让构造失败；Redis 不可达在 `FallbackToMemory` 下仍降级到 memory。
    - 淘汰策略：`RequireNoEviction` 接受 `noeviction`、`maxmemory 0`（任意策略），拒绝 `maxmemory > 0` 时的全部七种淘汰策略并写明读到的值，字段缺失或无法解析（空、`-1`、`64mb`）也拒绝；`AcceptEvictionRisk` 总是构造成功，会淘汰或读不出时恰好一条 warn（带读到的设置），不淘汰时没有日志。真实 Redis（`maxmemory 64mb`、`allkeys-lru`）上两种选择各跑一次；其余容器测试都用 `RequireNoEviction` 跑在没有 `maxmemory` 的 Redis 上。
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
- 产品关键缓存 key 的命名和失效策略。

真实 Redis 集成测试使用 `aster_forge_test` 的共享容器（`tests/redis_container.rs`），运行：

```bash
cargo test -p aster_forge_cache --features redis
```

共享容器在多次运行之间保留数据，测试 key 必须带进程唯一前缀，crate 内的 `unique_key(...)` helper 已处理。

primitive benchmark 位于 `crates/aster_forge_cache/benches/cache.rs`，覆盖 Bloom check/insert/bulk insert 和 memory backend get/set/delete。只编译 benchmark：

```bash
cargo bench -p aster_forge_cache --features bloom,memory --no-run
```

## 参考项目

- AsterDrive：适合参考复杂服务如何集中创建 cache，并在健康检查里展示 backend 状态。
- AsterYggdrasil：适合参考轻量服务如何只依赖 `CacheBackend` trait，避免业务层绑定 Redis。

## Reservation 满载行为

本地 reservation 同时维护 key 与过期时间索引，在同一个短临界区完成检查和插入；容量上限为 65536。满载且没有过期项时立即拒绝，不再每次扫描整个 map。只访问最早到期项，过期、删除和 prefix invalidation 同步清除两个索引。每 key TTL、零 TTL、RAII 释放及一胜者语义保持不变。
