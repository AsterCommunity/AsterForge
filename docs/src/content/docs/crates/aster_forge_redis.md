---
title: "aster_forge_redis"
---

> API 参考：[docs.rs/aster_forge_redis](https://docs.rs/aster_forge_redis)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_redis` 是 L0 crate，负责构造 Redis 客户端，并且是**唯一选择 Redis TLS 后端的地方**，就像 `aster_forge_db` 选择数据库 TLS 一样（RFC 0001，#166）。`aster_forge_cache`、`aster_forge_events` 和 `aster_forge_config` 都经它连接 Redis，自己不选 TLS。

## 为什么只能有一个地方选

Cargo 会把所有 crate 对 `redis` 的 feature 合并到同一个 `redis` crate 上。如果 cache 选 native-tls、events 选 rustls，合并后两套都编译进来，redis-rs 会静默使用 rustls，没人选过这个结果；而每个 crate 各自的检查看不到跨 crate 的混用。所以 TLS 选择收到这一个 crate 上：产品只能在这里选，混用也就无从发生。

## TLS 后端

**TLS 规则（#166）：rustls 是默认；native-tls 只能由产品显式选择；两个后端同时编译进来时必须显式选择。**

| Feature | 含义 |
| --- | --- |
| `rustls`（默认） | Redis TLS 使用 rustls |
| `native-tls` | Redis TLS 使用平台 native TLS；需 `default-features = false` |
| 两者都开 | 编译错误：redis-rs 无法按连接选择后端，两者都在时会静默用 rustls。错误信息给出用 `cargo tree -e features -i aster_forge_redis` 找到另一条依赖边的方法 |
| 两者都不开 | 允许。`redis://` 照常可用；`rediss://`、`valkeys://` 在构造时返回 `RedisClientError::TlsBackendNotCompiled { scheme }`，信息写明要开启的 feature |

产品在自己的依赖里选一次：

```toml
# rustls（默认）
aster_forge_redis = { git = "https://github.com/AsterCommunity/AsterForge" }
# 或平台 TLS
aster_forge_redis = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["native-tls"] }
```

Forge 内部 crate 依赖它时一律 `default-features = false`，不带 TLS feature；`scripts/ci/check-db-tls-selection.py` 检查只有 `aster_forge_redis` 选 Redis TLS（cache、events、config 以及其他 crate 不能开启 `redis` 的 TLS feature，也不能用 `aster_forge_redis` 的默认 feature）。`tls_backend()` 返回本次构建编进来的后端。

## API

- `RedisEndpoint`：完整 URL（`Url`），或不含 userinfo 的 base URL 加原始用户名、密码（`Credentials`，没有用户名只有密码就是无 ACL 用户的部署形式）。`Debug` 不输出 URL 和凭据。
- `client(&endpoint) -> Result<redis::Client, RedisClientError>`：只构造客户端，不连接。
- `connection_manager(client, RedisConnectionPolicy) -> Result<ConnectionManager, RedisClientError>`：按显式的响应超时、连接超时和重连延迟、次数上限建立 `ConnectionManager`。没有默认值，每个组件写明自己能容忍的延迟。
- `RedisClientError`：`InvalidEndpoint`（base URL 与凭据无法组合）、`InvalidUrl`（redis-rs 拒绝 URL，原始错误是 source）、`TlsBackendNotCompiled { scheme }`、`Connect`（首次连接失败或超时）。`Display` 从不包含 URL 或凭据。
- `pub use redis`：使用方经这里引用与构造时同一版本的 `redis` 类型。

## 测试

- `tls-both-rejected`：两个后端同时开启必须编译失败。
- `tls-native`、`tls-none`：各自的单元测试，包括无 TLS 时 `rediss://` 的类型化错误。
- `tls-selection`：`scripts/test-redis-tls-selection.py` 在 workspace 外建一个消费方，同时开启 cache、events、config 的全部 Redis feature，检查 `redis` 最终只解析到 `aster_forge_redis` 上选的那一个后端（或一个都没有），并确认两者都开时编译失败。
