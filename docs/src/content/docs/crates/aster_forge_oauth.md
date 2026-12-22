---
title: "aster_forge_oauth"
---

> API 参考：[docs.rs/aster_forge_oauth](https://docs.rs/aster_forge_oauth)。

`aster_forge_oauth` 是 Forge 自主拥有的 OAuth 2.0 / OpenID Connect Authorization Code 客户端机制。它负责请求构造、PKCE、客户端认证、Discovery、JWKS 缓存、JOSE 解析和 ID Token 验证；Provider Kind、固定端点、Profile、产品错误和账号关联仍由上层拥有。

## 边界

- 公开领域只有 `oauth2` 和 `oidc`；JOSE、JWK、Discovery 解析和缓存策略是私有模块。
- `oauth2` 支持 `client_secret_basic`、`client_secret_post` 和 Public Client，并要求调用方显式选择一种；不会根据失败响应猜测或重试另一种。
- `oidc` 的 `VerifiedIdToken` 没有公开构造函数。只有完整签名校验、时间、issuer、audience、azp、nonce、at_hash 等检查通过后才能从 `UnverifiedIdToken` 得到它。
- `VerifiedUserInfo` 同样没有公开构造函数或反序列化入口。`OidcClient::fetch_userinfo` 只接受 HTTP 200、JSON Content-Type、最多 1 MiB 的严格 JSON，并要求 `sub` 与已验签 ID Token 精确一致。内置 OIDC、Google 和 Microsoft Driver 仍只从 ID Token 生成 Profile，不会隐式请求 UserInfo。
- Discovery 只接受受信任的 issuer；通用客户端使用逐字节匹配。多租户 issuer 规则只能由 Provider 适配器实现 `IssuerPolicy`，不会放宽通用 OIDC。
- Microsoft 的 `tid`、`idp`、`acct` 和 `xms_edov` 只从 `VerifiedIdToken` 读取。邮箱是否可信仍由 Microsoft 适配器决定。

## 签名算法

静态允许列表是 RS256、PS256、ES256、ES384 和 EdDSA（仅 Ed25519）。`none`、HMAC、未知算法及其他曲线被拒绝。验签通过 `aster_forge_crypto::SignatureVerifier` 调用 aws-lc-rs；ECDSA 只接受 JOSE 定宽签名，PS256 固定参数，协议层不实现密码学算法。

## Discovery、JWKS 与时间

- Discovery 与 JWKS 通过 `aster_forge_http` 发出，有有限超时、响应体上限和严格 JSON/重复成员检查；不自动重试。Discovery 必须声明 `response_types_supported` 且包含 `code`，并声明受支持的 `subject_types_supported`。
- 非本地 configured issuer 的 Endpoint 不能指向 loopback、private、link-local、CGNAT、`0/8`、documentation、benchmark、reserved，以及 IPv4-compatible、mapped IPv6 或 NAT64 等本地/非公网地址；HTTP 仍只允许回环地址。DNS 解析后的地址固定属于注入 HTTP 出站层的职责，解析型 SSRF 仍是已知 Medium。
- JWKS 缓存属于 `OidcRuntime`，不是全局静态状态；cache key 包含 configured issuer、Discovery advertised issuer、client ID 和 `jwks_uri`。最多保留 64 个作用域，满容只逐出一个条目；全局最多 8 个在途抓取。同一作用域用异步锁合并并发刷新，取消的抓取不消耗冷却。
- 未声明 `Cache-Control` 时默认缓存 1 小时；`max-age` 被限制在 60 秒到 24 小时，`no-store`/`no-cache` 不跨请求复用。TTL 使用 `std::time::Instant`。未知 `kid` 最多触发一次有冷却的轮换刷新；过期或刷新失败时 fail closed。
- 无 `kid` 时只有唯一兼容候选才能使用；`use`、`key_ops`、`alg` 和密钥类型不匹配均拒绝。
- ID Token 墙钟来自注入的 `aster_forge_utils::time::TimeSource`。默认 skew 为 60 秒，`iat` 最大龄为 24 小时。JWKS TTL 与 HTTP 超时使用单调时间。

## Feature

默认 feature 为空。`oauth2` 只编译通用 OAuth2 与随机/SHA-256 能力；`oidc` 同时启用 OAuth2、SHA-384、验签和安全随机，只有该 feature 会引入 aws-lc-rs。

```toml
aster_forge_oauth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["oidc"] }
```

内置 OIDC Driver 保留原来的默认选择（有 Secret 用 Basic，无 Secret 用 Public Client）。只支持 `client_secret_post` 的 Provider 可通过 `OidcProviderDriver::with_client_authentication(ClientSecretPost)` 显式选择；请求失败后不会尝试另一认证方式。

`OAuth2ProviderDriver`、`OidcProviderDriver`、`GoogleProviderDriver` 和 `MicrosoftProviderDriver` 保持公开 unit struct 及 `new()`/`Default`。显式客户端认证分别由 `OAuth2ProviderDriver::with_client_authentication(..)` 与 `OidcProviderDriver::with_client_authentication(..)` 返回 `ConfiguredOAuth2ProviderDriver` / `ConfiguredOidcProviderDriver`；固定 Provider 行为、issuer 和错误分类不因此改变。测试和模糊解析入口统一由 `test-support` feature 控制。

## 产品职责

产品仍负责 state/nonce 的一次性保存与消费、浏览器绑定、callback 路由、本地账号关联、会话、审计、凭据加密和最终错误文本。本 crate 不实现 OAuth/OIDC Provider Server、Implicit/Hybrid Flow、加密 ID Token 或动态客户端注册。
