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
).await?;
```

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
- `CacheBackendFailurePolicy::FallbackToMemory`：记录 warn 并创建 memory backend。

`create_cache()` 继续保留历史的 memory fallback 行为，避免现有产品和测试夹具被一次性破坏；新的 runtime assembly 应优先调用显式 policy API。Forge 只提供机制，不替产品决定“启动失败”还是“降级运行”。

## CacheBackend 边界

核心 trait：

- `get_bytes`
- `take_bytes`
- `set_bytes`
- `set_bytes_if_absent`
- `increment`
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
