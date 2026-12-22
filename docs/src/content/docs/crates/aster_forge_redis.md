---
title: "aster_forge_redis"
---

> API 参考：[docs.rs/aster_forge_redis](https://docs.rs/aster_forge_redis)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_redis` 是 L0 crate，负责构造 Redis 客户端，**Redis TLS 后端的两个 feature 只在这里**，就像 `aster_forge_db` 选择数据库 TLS 一样（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)，#166）。`aster_forge_cache`、`aster_forge_events` 和 `aster_forge_config` 都经它连接 Redis；它们唯一的例外是默认 feature `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]`（#386，RFC 0003 2026-12-08 修订），所以保留它们默认 feature 的产品不需要在这里写依赖就有 rustls。

## 为什么只能有一个地方选

Cargo 会把所有 crate 对 `redis` 的 feature 合并到同一个 `redis` crate 上。如果 cache 选 native-tls、events 选 rustls，合并后两套都编译进来，redis-rs 会静默使用 rustls，没人选过这个结果；而每个 crate 各自的检查看不到跨 crate 的混用。所以 TLS 选择收到这一个 crate 上：产品只能在这里选，混用也就无从发生。

## TLS 后端

**TLS 规则（RFC 0003，#166）：编译期最多选一个，默认 `rustls-aws-lc-rs`；运行时不做任何选择。**

| Feature | 含义 |
| --- | --- |
| `rustls-aws-lc-rs`（默认，推荐） | Redis TLS 使用 rustls，加密 provider 是 aws-lc-rs（同时开启 `aster_forge_tls/aws-lc-rs`） |
| `native-tls` | 平台 native TLS；需 `default-features = false` |
| 两个同时开 | 编译错误：redis-rs 无法按连接选择后端，两者都在时会静默用 rustls。错误信息给出用 `cargo tree -e features -i aster_forge_redis` 找到另一条依赖边的方法 |
| 都不开 | 允许。`redis://` 照常可用；`rediss://`、`valkeys://` 在构造时返回 `RedisClientError::Tls`，source 是共享的 `aster_forge_tls::TlsNotCompiled`，写明要开启的 feature |

产品在自己的依赖里选一次。保留 cache、events、config 默认 feature 的产品已经选了 rustls，不需要这一行；要 native-tls 或不要 TLS 时，先在这三个 crate 上写 `default-features = false`：

```toml
# rustls + aws-lc-rs（默认）
aster_forge_redis = { git = "https://github.com/AsterCommunity/AsterForge" }
# 或平台 TLS
aster_forge_redis = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["native-tls"] }
```

Forge 内部 crate 依赖它时一律 `default-features = false`，不带 TLS feature；`scripts/ci/check-db-tls-selection.py` 检查只有 `aster_forge_redis` 选 Redis TLS（cache、events、config 以及其他 crate 不能开启 `redis` 的 TLS feature，也不能用 `aster_forge_redis` 的默认 feature），cache、events、config 只能经 `redis-rustls` 这一个 forward 选，其他 crate（以及这三个互相之间）依赖它们时一律 `default-features = false`，也不能开 `redis-rustls`。

**不安装 provider。** redis-rs 用 `rustls::ClientConfig::builder()` 构造 TLS 配置，读的是 rustls 的进程默认 provider；`aster_forge_tls` 保证 rustls 里恰好只有一个 provider，rustls 便按 feature 自己推出默认。产品启动时什么都不用调用。这依赖 redis-rs 不接受调用方构造的 rustls 配置（[redis-rs#2601](https://github.com/redis-rs/redis-rs/issues/2601)，#249 跟踪），`Cargo.toml` 里的 `FIXME(TLS)` 写明了移除条件。

## API

- `client(&endpoint, field) -> Result<redis::Client, RedisClientError>`：只构造客户端，不连接。`endpoint` 是 `aster_forge_utils::url::CredentialedUrl`：完整 URL，或不含 userinfo 的 base URL 加原始用户名、密码（没有用户名只有密码就是无 ACL 用户的部署形式）；`field` 是它的配置键（如 `"cache.endpoint"`），空白 endpoint 返回写出这个键的 `InvalidEndpoint`。原来的 `RedisEndpoint` 已删除（#626）。
- `validate_client_tls(&redis::Client) -> Result<(), RedisClientError>`：给在别处手工构造的 `redis::Client` 补做 `client()` 的 TLS fail-fast；没有 Redis TLS 后端而地址是 `TcpTls` 时返回 `RedisClientError::Tls`。`aster_forge_events::RedisEventBus::from_client()` 用它。
- `connection_manager(client, RedisConnectionPolicy) -> Result<ConnectionManager, RedisClientError>`：按显式的响应超时、连接超时和重连延迟、次数上限建立 `ConnectionManager`。没有默认值，每个组件写明自己能容忍的延迟。它不连接（同步、惰性）：第一条命令才建立连接，连接失败后下一条命令自己重连，所以进程启动时 Redis 宕机、之后恢复也能用上，不用重建 manager（#614）。启动时需要确认 Redis 能应答的调用方自己发一条命令（cache 发 `PING`），这条命令的错误就是首次连接的错误。须在 Tokio runtime 内调用。
- `RedisClientError`：`InvalidEndpoint`（endpoint 为空，或 base URL 与凭据无法组合，source 是写明配置键和规则的 `UtilsError`）、`InvalidUrl`（redis-rs 拒绝 URL，source 是 `RedisDriverError`）、`Tls`（TLS endpoint 但没编译 TLS 后端，source 是 `TlsNotCompiled`）、`Connect`（首次连接失败或超时，source 是 `RedisDriverError`）。`Display`、`Debug` 和整条 source 链都不包含 URL 或凭据。
- `RedisDriverError`：包住 `redis::RedisError` 的 newtype（#307）。redis-rs 的 `Display`/`Debug` 会带上被拒绝的 URL 参数值、服务端回复原文（可能引用命令参数）或底层 I/O、TLS 错误，所以这个类型只打印 `kind` 和服务端错误码（如 `WRONGTYPE`、`NOPERM`，只接受全大写的代码词），没有 `source()`。方法：
  - `kind()`：redis-rs 的 `ErrorKind`。
  - `is_unavailable()`：Forge 唯一的 Redis 不可用判断。I/O 错误、cluster 连接缺失，以及 `LOADING`、`TRYAGAIN`、`CLUSTERDOWN`、`MASTERDOWN`、`READONLY` 返回 `true`；命令、数据、认证和配置错误返回 `false`。TLS 握手被拒绝也返回 `false`：rustls 下 redis-rs 把证书不受信任或不匹配、`rediss://` 指向明文端口、主机名不是 DNS 名都报成 I/O 错误，这里按类型化的 source（`rustls::Error`、`InvalidDnsNameError`）识别出来，和 native-tls 报成 client 错误的结果一致（#388）。`rustls-aws-lc-rs` 因此直接依赖 `rustls`，只为这个类型，不选加密实现。它只陈述事实，降级、重试还是放弃由调用方决定。cache 的 fallback circuit、GCRA 启动检查，以及 events、config 的 Redis 错误都用它。
  - `redis_error()`：原始错误，**绝不能写进日志或响应**，只用来读这个类型没暴露的结构化字段。
- `pub use redis`：使用方经这里引用与构造时同一版本的 `redis` 类型。

## 测试

- 单元测试：`RedisDriverError::is_unavailable` 对每种 kind 的判定；带密码和查询参数的 URL 被拒绝时，redis-rs 的原文含该值，而 `RedisDriverError` 和 `RedisClientError` 的 `Display`、`Debug` 不含；服务端回复只显示代码词；每个 `RedisClientError` 的 `source()` 能 downcast 到原类型；连不上的端口是 `Connect` 且 `is_unavailable()`；rustls 的握手失败和非 DNS 主机名不算不可用。`tests/tls_rejection.rs`（rustls）：不受信任的证书、`rediss://` 指向明文服务都是 `Connect` 且不是 `is_unavailable()`，被拒绝的端口是。

- `tls-two-rejected`：两个后端同时开启必须编译失败。
- 默认（`rustls-aws-lc-rs`）、`tls-native`、`tls-none`：各自的单元测试，包括无 TLS 时 `rediss://` 的共享错误。rustls 组合还跑 `tests/rediss_handshake.rs`：本地 rustls 服务端（显式指定 provider，不安装默认）与 `rediss://` 客户端完成握手和 `PING`，断言握手前没有进程默认 provider、握手后有，即全程没人安装。
- `tls-selection`：`scripts/test-redis-tls-selection.py` 在 workspace 外建一个消费方，同时开启 cache、events、config 的全部 Redis feature，检查 `redis` 最终只解析到 `aster_forge_redis` 上选的那一个后端（或一个都没有）、rustls 只带对应的 provider，并确认两个都开时编译失败。
- `feature-consumers`：`scripts/test-http-crypto-features.py` 检查默认构建的普通依赖树里没有 ring。
