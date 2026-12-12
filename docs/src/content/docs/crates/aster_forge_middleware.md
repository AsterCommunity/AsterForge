---
title: "aster_forge_middleware"
---

> API 参考：[docs.rs/aster_forge_middleware](https://docs.rs/aster_forge_middleware)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

指标采用 [Aster Metrics v1](/guide/metrics-profile/)。Actix/Axum 以响应体 EOF/error/drop 结束 HTTP duration/active；空响应立即结束。未知 route 省略，未知 method 为 `_OTHER`。固定 probe/scrape 路径排除，其他未知 404 仍计量。scheme 取 transport TLS/URI，不信任任意 forwarded header；反代 HTTPS 的可信规范化属于部署入口。

`aster_forge_middleware` 收纳共享 HTTP 中间件，并通过 `actix` / `axum` feature 提供框架适配。

## 适用场景

- 给每个请求生成并在服务内部传播 request id。
- 注入基础安全响应头。
- 提供 CSRF token 和 request source 校验 helper。
- 为 Actix 和 Axum 提供同一套动态 CORS 校验与响应头机制。
- 提供可信代理真实 IP 提取和通用 keyed rate limiter：内存 cache 上按进程限流（governor），Redis cache 上用 cache 的 GCRA 做全部署共享限流（#190）。
- 可选记录 Actix/Axum HTTP 请求指标。
- 用固定共享凭据保护 Prometheus 抓取端点（Actix，`metrics-auth` feature）。
- 让 Drive、Yggdrasil、Gate 等产品复用 HTTP 基础机制，产品自行选择路由与策略。

不适合放在这里的内容：

- 账户认证、权限、管理员校验（抓取端点的静态 Basic 凭据是唯一例外，见 [Metrics Basic Auth](#metrics-basic-auth)）。
- 产品审计上下文。
- 依赖产品配置表或用户实体的 middleware。

## Cargo 接入

```toml
[dependencies]
aster_forge_middleware = { git = "https://github.com/AsterCommunity/AsterForge" }
```

默认启用 `actix`，不启用 `metrics`。Axum 产品必须关闭默认 feature，避免引入 Actix。各关注点模块根上的框架无关核心不要求任何 transport feature。

如果产品要使用 `aster_forge_middleware::metrics::actix::MetricsMiddleware`，需要显式开启：

```toml
aster_forge_middleware = { git = "https://github.com/AsterCommunity/AsterForge", features = ["metrics"] }
```

## 能力与模块边界

每个关注点是一个模块：框架无关的核心在模块根上，Actix 与 Axum 适配是它的 `actix`、`axum` 子模块，分别由同名 feature 开启。每个公开项只有一个路径，crate 根不做 re-export，适配模块也不再转出核心项。

| 能力 | 核心（模块根） | Actix 适配 | Axum 适配 |
| --- | --- | --- | --- |
| CSRF | `csrf`：token、常量时间比较、来源校验、错误分类 | `csrf::actix`：request/cookie helpers | `csrf::axum`：helpers、`CsrfConfig` + `csrf` |
| Runtime CORS | `cors`：policy、错误类型、同一份校验/响应头引擎 | `cors::actix`：`RuntimeCors` + `RuntimeCorsConfig` | `cors::axum`：`RuntimeCorsConfig` + `runtime_cors` |
| Client IP | `client_ip`（解析规则在 `aster_forge_utils::net`：IP/CIDR 与 forwarded 解析） | `client_ip::actix` | `client_ip::axum`：HTTP headers、ConnectInfo |
| Rate limit | `rate_limit`：限流档位（`RateLimitTier`）、按 cache 选模式、governor quota、normalized string keys、retry metadata、决策指标 | `rate_limit::actix`：rate-limit config/extractor/middleware | `rate_limit::axum`：IP/string middleware |
| Request ID | 两端统一生成新的 UUID v4 | `request_id::actix::RequestIdMiddleware` | `request_id::axum::request_id` |
| Security headers | `security_headers`：默认值 | `security_headers::actix::default_headers()` | `security_headers::axum::security_headers` |
| HTTP metrics | `aster_forge_metrics`：recorder | `metrics::actix::MetricsMiddleware` | `metrics::axum::metrics` |
| 抓取端点 Basic auth | `aster_forge_metrics::MetricsBasicAuthConfig` + `aster_forge_auth::credentials::PasswordHashRuntime` | `metrics_auth::actix::{MetricsBasicAuth, MetricsBasicAuthMiddleware}` | 无 |

CSRF 校验、CORS policy 和 keyed limiter 在各模块根上，两种适配共用。Actix 的 `CsrfTokenNames` 只适配 HTTP 0.2 header 类型，保留 `header_name()` 的原有返回类型；共享核心与 Axum 使用 HTTP 1 header 类型。两种 adapter 共用同一份名称校验规则。

## Axum 接入

```toml
aster_forge_middleware = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["axum"] }
# 需要 HTTP metrics 时再加入 "metrics"；Axum-only 依赖树不包含 actix-web。
```

最小接入：

```rust
use axum::{Router, middleware, routing::get};
use aster_forge_middleware::request_id::axum::request_id;
use aster_forge_middleware::security_headers::axum::security_headers;

let app: Router = Router::new()
    .route("/health", get(|| async { "ok" }))
    .layer(middleware::from_fn(security_headers))
    .layer(middleware::from_fn(request_id));
```

完整、可编译的 [Axum 中间件示例](https://github.com/AsterCommunity/AsterForge/blob/master/crates/aster_forge_middleware/examples/axum_middleware.rs) 同时安装 CSRF、动态 CORS、IP 限流、安全头和 request ID：

```bash
cargo run -p aster_forge_middleware --example axum_middleware --no-default-features --features axum
# 可选 recorder 安装顺序也包含在示例中：
cargo check -p aster_forge_middleware --example axum_middleware --no-default-features --features axum,metrics
```

示例中的 origin 和 quota 是产品示例配置，不是 Forge 默认策略。真实产品通过捕获的 `Arc<AppState>` 或每次请求的 extension 读取运行时配置，不要把 `AppState`、登录态或业务错误码塞进 Forge。

安装与错误边界：

- `from_fn_with_state(config, handler)` 的 `State` 是该中间件的配置，独立于产品 Router 的 `State<AppState>`。resolver 可以捕获 `Arc<AppState>`，按请求读取最新 snapshot。
- Axum 最后添加的 `.layer(...)` 最先处理请求。示例的外到内顺序是：可选 `Extension(recorder)` → metrics → client address → request ID → security headers → CORS → IP limit → 选定路由的 CSRF → handler。CORS preflight 在 CSRF 之前处理；短路响应仍经过外层 request ID、安全头和 metrics。
- 需要从 extensions 读取产品状态或 recorder 时，把 `Extension(...)` 放在相应 middleware 外层。metrics 从 `SharedMetricsRecorder` extension 读取 recorder；缺失或 disabled 时透传。使用 `Router::layer` 可以同时统计 fallback 请求；matched pattern 优先，未知路径使用低基数标签。
- `CsrfConfig::new(names, protect, source, map_error)` 的 predicate 表达产品的 cookie-authenticated 路由范围；安全方法总是跳过。source resolver 返回 `RequestSourcePolicy { own_origin, public_site_origins, mode }`（见下文 CSRF 一节的 `OwnOrigin`）。校验先检查来源，再做 double-submit。
- `RuntimeCorsConfig::new(policy, exempt_path, map_error)` 对每个带 `Origin` header 且不在 exempt path 上的请求调用一次 `policy`，取当前的 `Arc<RuntimeCorsPolicy>`；没有 `Origin` 的请求不调用。policy 应当已经解析好：用 `aster_forge_config::system::DerivedConfig` 保存，配置变更后才重新解析，非法值也只在变更后记一次 WARN（#449）。`enabled = false` 或 `CorsAllowedOrigins::None` 在解析 Origin 前透传；`List([])` 是显式空白名单，拒绝跨源请求。`Any` + credentials 会反射具体 origin，不发送 `*`。
- `RuntimeCorsConfig::request_origin(...)` 默认返回 `None`，关闭 same-origin bypass。产品返回自己的 origin 后才启用 bypass：配置了公开地址时返回它；还没配置时（新装、管理员还没在设置里填公开地址）返回请求到达时的 `Host`，见下面的写法。`Forwarded`、`X-Forwarded-*` 从不读。Actix 与 Axum 相同（#615 后续）：Actix 不再读 `connection_info()`。
- CSRF source、CORS policy/request-origin 和 keyed-limit key resolver 失败时返回 `Err(product_response)`（不装箱），该响应原样保留。CSRF/CORS 校验错误分别交给 `map_error`；CORS 策略拒绝交给 `rejection_response`，默认与 Actix 一样返回空 403。`InvalidRequest` / `InvalidResponse` 分别供产品映射到 4xx / 5xx。
- `client_ip::axum::client_address` 从 `ConnectInfo<SocketAddr>` 读 direct peer，服务要使用 `into_make_service_with_connect_info::<SocketAddr>()`。IP 限流按它存下的 `ClientAddress` 计数（见下文 Client address），没装这个中间件时 IP 限流回 500。
- `IpRateLimitConfig::new(enforcement: RateLimitEnforcement, &gcra_limiter, tier: RateLimitTier, rejection)` 和 `KeyedRateLimitConfig::new(limiter, key, rejection)` 由产品提供 rejection response；限流模式由 cache 决定（见下文 Rate Limit）。使用 `RateLimitRejection::retry_after_seconds()` 写入 429 和 Retry-After；所有不足整秒的等待向上取整。配置克隆共享限流状态，disabled 时也不读地址或 key。
- 进程内模式下 keyed/IP limiter 在请求路径上自动清理过期 key（见下文 Rate Limit 的“过期 bucket 自动清理”），产品不需要维护任务；`retain_recent()` 仍可显式调用。Forge 不创建隐藏后台任务。`IpRateLimitConfig::with_clock(...)`、`NormalizedStringRateLimiter::with_clock(...)` 给进程内模式注入 governor 时钟用于确定性测试；共享模式的本地兜底读传给 `GcraLimiter::new` 的时间来源。
- `/metrics` 路由仍属于 `aster_forge_observability::axum`，不由本 crate 注册。

### CORS 策略拒绝响应

两种 transport 的 `RuntimeCorsConfig::rejection_response(factory)` 接收同一个
`cors::CorsRejection`：`OriginNotAllowed`、
`MethodNotAllowed`、`HeadersNotAllowed` 分别表示来源、preflight 方法或请求头未获允许。
factory 同步返回框架响应：Axum 为 `Response`，Actix 为 `HttpResponse`。产品可捕获自身状态，
注入错误码、状态和 JSON envelope；Forge 不要求或依赖任何产品响应类型。

例如，Axum 产品可以在 `RuntimeCorsConfig::new(...)` 后连接：

```rust
.rejection_response(|reason| {
    let code = match reason {
        CorsRejection::OriginNotAllowed => "cors.origin_denied",
        CorsRejection::MethodNotAllowed => "cors.method_denied",
        CorsRejection::HeadersNotAllowed => "cors.headers_denied",
    };
    (StatusCode::FORBIDDEN, axum::Json(serde_json::json!({"code": code}))).into_response()
})
```

Actix 产品在同一位置使用 `.rejection_response(|_| HttpResponse::Forbidden().json(...))`。
两份完整编译示例都演示了产品 JSON 拒绝响应。未配置 factory 时保持原有空 403 和必要的 `Vary`。

只有共享引擎明确拒绝时才调用 factory，且不调用业务 handler。允许请求、same-origin bypass、
exempt/inactive、无 Origin 请求和 handler 自己返回的空 403 都不会触发它。解析失败仍交给
`map_error` 的 `InvalidRequest`；构造 preflight/actual 响应或处理 factory 响应头失败仍是
`InvalidResponse`，不会混成策略拒绝。

Forge 保留 factory 的状态、body、非 CORS 响应头和重复 `Set-Cookie`；合并 `Vary` 中的 Origin、
Access-Control-Request-Method、Access-Control-Request-Headers，保留已有值与 `Vary: *`。
拒绝响应中的 Access-Control-Allow-Origin/Credentials/Methods/Headers、Expose-Headers 和 Max-Age
会被移除，避免产品复用响应时遗留的 CORS 头重新放行请求。产品无需根据 403 或 body 大小猜测拒绝来源。
这项回调只处理 CORS 策略拒绝，外层 rate limit 等其他中间件的拒绝响应仍需由产品正确组装层顺序。

## Actix 接入示例

[完整 Actix 示例](https://github.com/AsterCommunity/AsterForge/blob/master/crates/aster_forge_middleware/examples/actix_middleware.rs) 参考 AD 的 `runtime/components.rs`、CORS resolver 和 rate-limit response adapter：通过 `web::Data<AppState>` 按请求读取 policy，产品映射校验错误与 429，选定 API scope 保护 unsafe 写操作。

```bash
cargo run -p aster_forge_middleware --example actix_middleware
cargo check -p aster_forge_middleware --example actix_middleware --features metrics
```

Actix 最后安装的 `.wrap(...)` 最先处理请求。示例从外到内为客户端地址（`ClientAddressMiddleware`，可信代理只在这里解析）→ 可选 metrics → request ID → security headers → CORS → Rate Limit → API scope CSRF → handler。两份示例都监听 `127.0.0.1:3000`，分别运行；示例 `/api/demo` 的 POST 使用 `example_csrf` cookie 与 `X-Example-CSRF` header，`/health` 不安装 CSRF。

代理头只由最外层的 `ClientAddressMiddleware` 按 `TrustedProxies` 读一次：它解析客户端地址（`ClientAddress`）和请求的源站（`RequestOrigin`，连接的 scheme 和 `Host`，可信代理的 `X-Forwarded-Proto` / `X-Forwarded-Host`；#737，`aster_forge_auth` 的邮件链接按它选已配置的公开源站），其他中间件不读；CORS 的 `request_origin`、CSRF 的 `RequestSourcePolicy` 的请求源来自产品，所以示例不需要清理代理头。产品保留自己的 cookie/bearer 认证边界。AD 的业务错误码、认证、权限和 runtime component 继续归 AD；示例只展示 middleware 组合。

## Rate Limit

模块：`rate_limit`（框架无关的档位、模式选择、governor quota 与指标）与 `rate_limit::actix`（Actix 适配）；Axum 见上文。

主要类型和函数：

- `RateLimitTier::new(id: ReverseDns, limit: GcraLimitConfig, fallback: GcraFallback, metrics: RateLimitMetrics)`：一个限流档位
- `RateLimitKey`：限流 key 的跨实例身份（`identity()` 字节），已为 `IpAddr` 和 `String` 实现
- `ClientAddressKeyExtractor`：按请求的 `ClientAddress` 计数；没有时是 500
- `NormalizedStringRateLimiter::new(enforcement: RateLimitEnforcement::{Enforced, Disabled}, &gcra_limiter, tier)`，`check(key).await`
- `RateLimitRejection`（`retry_after_seconds()`、`reason()` → `RateLimitRejectionReason`）
- `RateLimitKeyExtractor`：key 提取与 `429` 响应的中性契约（`Key: RateLimitKey`）
- `RateLimiterConfig::new(&gcra_limiter, tier, extractor)`：跨 worker（共享 cache 上跨实例）共享的限流配置
- `RateLimiterConfig::retain_recent()`：立即清理已过期的进程内 key bucket；请求路径已自动清理，产品无需调用，仅用于显式控制；共享 cache 上什么也不做
- `sweep_interval(quota)` / `MIN_SWEEP_INTERVAL`：自动清理间隔
- `RateLimit::new(&config)`：Actix middleware（`.wrap(...)` / `Condition` 内使用，支持下游 body-transforming middleware）
- `aster_forge_cache::GcraLimitConfig`：限额参数 `{ seconds_per_request, burst_size }`。从 `aster_forge_cache` 导入，middleware 不重导出（RFC 0004，#615）
- `rate_limit_quota(limit)`
- `build_ip_rate_limit_config(&gcra_limiter, tier)`
- `build_ip_rate_limit_config_with_rejection_response(...)`
- `retry_after_seconds(not_until)`
- `RateLimitMetrics` / `RateLimitMetricsRecorder` / `RateLimitEvent`（`RateLimitOutcome`、`RateLimitSource`）：每个档位的决策指标钩子；`RateLimitClientMetrics`（feature `metrics`）

### 模式由构造出的 cache 决定

每个限流配置都由产品启动时建好的那一个 `aster_forge_cache::GcraLimiter`（`GcraLimiter::new(cache, cfg.rate_limit.redis_eviction, time_source.clone()).await?`，与 MFA 预算等 GCRA 用户共用）和一个 `RateLimitTier` 构造。模式取自 `GcraLimiter::scope()`，也就是**实际构造出的** cache 的 `CacheBackend::scope()`，从不看配置字符串，也不比较 `backend_name()`：

| cache | `CacheScope` | 限流器 | 范围 |
| --- | --- | --- | --- |
| 内存 cache | `Process` | `governor` 进程内 keyed limiter，与以前完全一样 | 每个实例各自限流，N 个实例最多 N 倍 |
| Redis，包括启动时 Redis 不可达、按 `CacheBackendFailurePolicy::FallbackToMemory` 在本地 fallback 上启动的 Redis cache（#614） | `Shared` | 每个请求恰好一次 cache GCRA acquire（`GcraLimiter::acquire`），没有本地预检；Redis 回来并通过 GCRA 检查之前，每次 acquire 按档位的 `fallback` 决定，和运行中断连一样 | 全部署一个限额 |

两种模式是同一个算法（"leaky bucket as a meter"），用同一个 `GcraLimitConfig`，所以一个档位在两处含义相同（有并排测试）。每个档位构造时记一条 INFO `rate limit tier ready`，字段 `rate_limit_tier`、`backend`、`scope`（`process` / `shared`）、`fallback`。

启动快速失败：`GcraLimiter::new` 在 Redis 上检查版本（5.0+）和淘汰策略（`RedisEvictionPolicy`），失败即拒绝启动；档位本身的构造不会失败。

### 档位

- `id`：反向域名（`com.example.product.rate-limit.auth`）。它是共享 cache 上档位 bucket 的命名空间：同 id 的档位在所有实例间共享 bucket，所以每个档位用自己的 id；同时它也是指标的 `tier` 标签和日志的 `rate_limit_tier` 字段。
- `limit`：产品 `[rate_limit]` 里该档位的 `{ seconds_per_request, burst_size }`。
- `fallback`：只在共享 cache 上、Redis 不可用时生效。Forge 没有默认值，由产品构造每个档位时显式选择：
  - `GcraFallback::Local` 保可用：Redis 不可用时每个实例用自己的本地 bucket 决定，N 个实例一次最多放行 `N × burst`；
  - `GcraFallback::Refuse` 严格：Redis 回来之前每个请求都得到 429。
  - Redis 宕机是极端情况。可用性优先的产品（Drive、Ygg）的限流和尝试计数档位都传 `Local`。
  - Redis 回答了命令错误（权限、脚本错误等，不是宕机）时，两种档位都拒绝，不会在 Redis 看似健康时悄悄退化成按实例限流。
- `metrics`：`RateLimitMetrics::new(recorder)` 或显式的 `RateLimitMetrics::disabled()`。

### 共享模式的行为

- **响应契约不变**：`Retry-After` 加产品渲染的 429。限流时等待取 GCRA 的提示（不超过一个周期）向上取整到秒；没有配额决定的拒绝（`Refuse` 档位遇到宕机、命令错误、本地兜底 bucket map 已满）用一个周期作为 `Retry-After`。`RateLimitRejection::reason()` 区分两者（`RateLimitRejectionReason::QuotaExhausted` / `NoDecision`），Axum rejection mapper 和 `NormalizedStringRateLimiter::check` 的调用方可以把 `NoDecision` 映射成自己的 5xx；Actix 的 response factory 仍只收到等待秒数，渲染 429。
- **key 只以哈希形式进入 cache**：bucket 名是 `{tier id}/{SHA-256(key.identity()) 的十六进制}`（`aster_forge_crypto::sha256_hex`），Redis 中不存明文 IP 或产品标识。注意 IPv4 地址空间很小，SHA-256 可以被穷举还原，所以这只保证不落明文，不是保密手段。`IpAddr` 的身份是族标签加 octets，IPv4 和它的 IPv4-mapped IPv6 形式仍是不同 key，与进程内模式的 `Eq` 一致。
- **降级日志按档位边沿触发（P3）**：共享存储第一次没能为某档位做决定时记一条 WARN（`Local`：`shared rate limit store unavailable; the tier decides with this instance's local bucket`；`Refuse` 或命令错误：`shared rate limit store gave no decision; the tier refuses requests`，带 `error`），之后重复记 DEBUG，共享存储重新决定的第一次记一条 INFO `rate limit tier decides on the shared store again`。cache 自己仍按它的规则记熔断开合与 `GcraEvent`。
- **指标**：每个决定上报一个 `RateLimitEvent { tier, outcome, source }`。`outcome` 是 `admitted` / `limited` / `refused`，`source` 是 `process` / `shared` / `local_fallback`（后者即 fallback-used）。`RateLimitClientMetrics::new(&provider)?`（feature `metrics`）把它们计入 `aster.http.rate_limit.decisions{tier, outcome, source}`，每个 provider 注册一次，clone 共享。
- 共享 cache 的 bucket 一旦重新满就过期，状态有界；`retain_recent()` 只管进程内模式。

Forge 负责产品无关的 rate-limit 机械行为：

- 使用 `aster_forge_utils::net::TrustedProxies`（可信代理 CIDR / 单 IP 列表）。列表在产品加载配置时校验，非法条目拒绝启动；中间件构造函数只接收校验过的列表，不再接收原始字符串。
- 仅当 direct peer 是可信代理时，从右向左检查 `X-Forwarded-For`，跳过可信代理并取首个不可信地址作为客户端 IP；不能越过不可信跳点采用更左侧的可伪造值。遇到非法跳点、缺失头或全可信链时回退 direct peer。
- 无 peer 地址的部署（Unix domain socket）所有客户端回落共享 `127.0.0.1` 这一个限流桶，一人突发全员被拒；UDS 形态的产品应禁用 IP 限流或改用 `NormalizedStringRateLimiter` 业务 key 限流。
- 基于与 Actix 解耦的 `RateLimitKeyExtractor` 契约提供可复用 IP key extractor 与 `.wrap(...)` middleware。
- 从 `GcraLimitConfig` 构造 rate-limit quota。`GcraLimitConfig` 构造即有效，反序列化时就拒绝非法值，所以构造 quota 不会失败。
- 允许产品注入自己的 `429` response factory，同时继续复用可信代理和 client IP 提取。
- 提供按字符串 key 限流的 `NormalizedStringRateLimiter`，默认 trim 并 lowercase key。
- 把限流 rejection 转成可复用的 `retry_after_seconds`；所有不足整秒的等待向上取整，最小为 1 秒，避免 `Retry-After: 0` 诱导客户端立即重试。
- 进程内模式自动清理过期 key bucket，产品不需要维护任务（见下文）。

过期 bucket 自动清理：

- 所有 keyed limiter（Actix `RateLimiterConfig`、Axum `IpRateLimitConfig` / `KeyedRateLimitConfig`、`NormalizedStringRateLimiter`）在 check 路径上做摊销清理：上次清理时间保存在 atomic 中，距上次清理至少一个间隔时，并发请求通过 compare-exchange 竞争，只有胜出者执行一次 `retain_recent()`，其余请求不等待。不依赖 runtime、线程或后台任务，被拒绝的请求同样推进清理。
- 间隔为 quota 的补充周期（每个 cell 的周期，`Quota::replenish_interval()`），最低 1 秒（`MIN_SWEEP_INTERVAL`），防止亚秒级 quota 在每个请求上扫描整个 map。governor 在 bucket 空闲到“理论到达时间 + 一个周期”后才认为它与全新状态无差别：只用过一次的 key 在请求后两个周期可回收，用满 burst 的 key 在最后一次请求后 `burst + 1` 个周期可回收。因此 bucket 最多保留到“可回收时间 + 一个清理间隔”：quota 周期不短于 1 秒时，持续轮换的单次 key 只会保留最近两到三个周期内出现的 key；亚秒级 quota 由 1 秒下限主导，保留约最近 1 秒内出现的 key；每次清理遍历全部 key 一次，稳态下摊到每个请求只有常数个条目。
- 仍在限流窗口内的 bucket 及其剩余配额跨清理保留，清理不会把被限流的 key 重置为满 burst。
- 不设 tracked key 硬上限：governor 的 `DashMap` 存储没有容量或淘汰 API，每个请求统计 key 数需要获取所有 shard 锁；超限后放行新 key 不计数会让轮换 key 的攻击者绕过限流，拒绝新 key 又会把合法新客户端挡在外面，这是产品可用性决策。自动清理已把 map 限制在几个 quota 周期内出现的不同 key 数量，与服务器实际接受的请求速率成正比；更大规模的地址轮换属于网络层 DDoS 防护范围。
- `retain_recent()` 保持公开，用于显式控制（例如已知的一次性 key 突发之后立即回收内存）；产品不再需要定期调用它。

产品侧仍然负责：

- 配置结构（各档位用 `GcraLimitConfig`，加 `redis_eviction`）、默认值、热更新策略。
- 每个档位的 id 和 `GcraFallback`（保可用选 `Local`，严格选 `Refuse`）。
- `429 Too Many Requests` 的 response body、错误码和本地化文案。
- 决定哪些路由使用 IP 限流，哪些协议端点使用 username/email/provider id 等业务 key 限流。
- 审计和安全事件记录；指标 recorder 的选择（`RateLimitClientMetrics` 或自己的实现）。

典型 Actix API 接入：

```rust
use aster_forge_cache::{GcraFallback, GcraLimiter};
use aster_forge_middleware::rate_limit::actix::{
    RateLimit, build_ip_rate_limit_config_with_rejection_response,
};
use aster_forge_cache::GcraLimitConfig;
use aster_forge_middleware::rate_limit::{RateLimitMetrics, RateLimitTier};
use aster_forge_utils::reverse_dns::ReverseDns;

const API_TIER: ReverseDns = ReverseDns::new("com.example.product.rate-limit.api");

fn build_config(
    // 启动时建好的那一个 GcraLimiter：`GcraLimiter::new(cache, cfg.rate_limit.redis_eviction, time_source.clone()).await?`。
    limiter: &GcraLimiter,
    // 产品 `[rate_limit]` 里的一个档位，例如 `api = { seconds_per_request = 1, burst_size = 20 }`。
    limit: GcraLimitConfig,
    metrics: RateLimitMetrics,
) -> aster_forge_middleware::rate_limit::actix::RateLimiterConfig<
    aster_forge_middleware::rate_limit::actix::ClientAddressKeyExtractor,
> {
    build_ip_rate_limit_config_with_rejection_response(
        limiter,
        // 防滥用档位：Redis 不可用时退回本实例的 bucket。
        RateLimitTier::new(API_TIER, limit, GcraFallback::Local, metrics),
        // 与 Axum 的 mapper 一样拿到 `RateLimitRejection`：等待秒数和原因（配额用完 / 无法判定）。
        // builder 已带 429 和 `Retry-After`。
        |rejection, mut response| {
            response.json(serde_json::json!({
                "code": "rate_limited",
                "retry_after": rejection.retry_after_seconds(),
            }))
        },
    )
}
```

不要为修改 `429` body 再复制一份 `RateLimitKeyExtractor`。产品只注入 response factory；trusted proxy、
`X-Forwarded-For` 和 quota 的机械逻辑继续由 Forge 持有。middleware 的安装形状是
`.wrap(RateLimit::new(&config))`；clone 出的 `RateLimiterConfig` 在所有 worker 间共享同一份配额状态，共享 cache 上所有实例共享同一份。
若限流拒绝响应也必须经过 CORS、安全头或 request-id middleware，应让这些 middleware 位于
RateLimit 外层（Actix 中后添加的 `.wrap(...)` 先执行）；放在 RateLimit 内层的 middleware
不会看到它短路生成的 429。

典型协议端点接入：

```rust
use aster_forge_cache::{GcraFallback, GcraLimitConfig};
use aster_forge_middleware::rate_limit::{
    NormalizedStringRateLimiter, RateLimitEnforcement, RateLimitMetrics, RateLimitTier,
};
use aster_forge_utils::reverse_dns::ReverseDns;

let limit: GcraLimitConfig = config.rate_limit.auth; // { seconds_per_request = 60, burst_size = 1 }
// 产品选择 Redis 不可用时的行为；可用性优先选 Local（严格时选 Refuse）。
let tier = RateLimitTier::new(
    ReverseDns::new("com.example.product.rate-limit.authenticate"),
    limit,
    GcraFallback::Local,
    RateLimitMetrics::disabled(),
);
let limiter = NormalizedStringRateLimiter::new(RateLimitEnforcement::Enforced, &gcra_limiter, tier);

if let Some(rejection) = limiter.check("User@Example.com").await {
    let retry_after = rejection.retry_after_seconds();
    // Product code maps this into its own protocol error body.
}
```

不要把产品 `ApiResponse`、Yggdrasil 协议错误体、Drive 错误码或 config key 放进 Forge。Forge 的职责是共享限流机械件，产品侧负责面向客户端的语义。

## Client address

模块：`aster_forge_middleware::client_ip`（#735）

每个请求只解析一次客户端地址：中间件按启动时的可信代理（`TrustedProxies`）把 `aster_forge_utils::net::ClientAddress` 存进请求的 extensions。登录退避、IP 限流、会话附加信息和审计只用它；唯一的构造入口是 `TrustedProxies::client_address`，其中的 `peer` 必须是连接的对端。

- Actix：`client_ip::actix::ClientAddressMiddleware::new(trusted_proxies)`，放在最外层（Actix 最后 `.wrap` 的最先执行）。
- Axum：`axum::middleware::from_fn_with_state(ClientAddressConfig::new(trusted_proxies, Scheme::Http), client_ip::axum::client_address)`，放在最外层（Axum 最后 `.layer` 的最先执行）。`Scheme` 是监听器说的协议：服务自己终止 TLS 时传 `Scheme::Https`，在终止 TLS 的代理后面传 `Scheme::Http`（客户端的协议由可信代理的 `X-Forwarded-Proto` 给出）。Axum 不告诉 handler 连接是不是 TLS（origin-form 的 HTTP/1.1 请求 URI 里没有 scheme），所以产品在这里说一次；Actix 从 app config 的 `secure()` 读，不用传（#737）。
- handler 用框架自带的 extension 提取器：Actix `web::ReqData<ClientAddress>`，Axum `Extension<ClientAddress>`。没装中间件时提取失败（500），不会悄悄退回 peer。不经提取器、直接读 `request.extensions().get::<ClientAddress>()` 的代码把 `None` 当作内部错误（中间件没装），不要退回别的地址。
- `ClientAddress::ip()` 给出地址；审计行写 `ip().to_string()`；`Debug` 不显示地址，日志里的 `?` 字段不会记下它。

解析规则（`TrustedProxies::client_address`）：

- peer 不是可信代理时，peer 就是客户端，header 一律不读。
- peer 和每一跳都先规范化：IPv4 映射的 IPv6 地址（双栈监听上的 `::ffff:10.0.0.5`）按 IPv4 比较、按 IPv4 返回（#748）。
- peer 是可信代理时，从右向左读 `X-Forwarded-For`（多行按顺序拼成一条链），跳过可信代理，第一个不可信的一跳是客户端；支持裸 IPv4/IPv6 和 `IPv4:port`、`[IPv6]:port`。任一行不是可见 ASCII 或为空白、链里有非法值、或整条链都是可信代理时，回退到 peer。`Forwarded` 从不读。
- 没有连接对端（Unix socket；Axum 没用 `into_make_service_with_connect_info`）时中间件回 500 并记 ERROR：没有可计数、可审计的客户端，一个共用的兜底地址会让所有客户端进同一个限流桶和同一个退避来源。

```rust
use aster_forge_middleware::client_ip::actix::ClientAddressMiddleware;
use aster_forge_utils::net::ClientAddress;

App::new()
    .wrap(RateLimit::new(&ip_limit))
    // 最外层：内层的一切都读请求的 ClientAddress。
    .wrap(ClientAddressMiddleware::new(config.network_trust.trusted_proxies.clone()))

async fn handler(client: web::ReqData<ClientAddress>) -> HttpResponse {
    let source = client.ip();
    // ...
}
```

产品侧仍然负责从配置里读取可信代理列表（字段类型为 `TrustedProxies`，非法条目在加载配置时拒绝启动），并把中间件装在最外层。

## Metrics

模块：`aster_forge_middleware::metrics::actix`

主要类型：

- `MetricsMiddleware`
- `MetricsService`

接入方式：

```rust
use aster_forge_middleware::metrics::actix::MetricsMiddleware;
use aster_forge_metrics::SharedMetricsRecorder;

app.app_data(web::Data::new(metrics as SharedMetricsRecorder))
    .wrap(MetricsMiddleware)
```

中间件会从 Actix app data 读取 `SharedMetricsRecorder`。没有注册 recorder 时使用 `NoopMetrics`；recorder disabled 时直接跳过记录。启用后记录 method、scheme、route label 和 status code，并在响应体 EOF、error 或 drop 时结束 duration 与 active 计量。HEAD 没有传输 body，在响应可用时完成计量；正常 HEAD 不记为取消。

route label 使用 Actix matched pattern。未匹配 route 为空字符串，导出时省略该属性；不生成 `unmatched_*` 标签，也不使用原始路径。固定 probe 与 scrape 路径不计量，其他业务 404 仍记录。

真实 recorder 和 backend 由 `aster_forge_metrics` 负责；Actix `/metrics` endpoint 由
`aster_forge_observability` 负责。产品侧只需要把 shared recorder 放进 app data，并保持业务
label 低基数。

## Metrics Basic Auth

模块：`aster_forge_middleware::metrics_auth::actix`（`metrics-auth` feature，隐含 `actix`）

主要类型：

- `MetricsBasicAuth`：进程级检查器，以 `web::Data<MetricsBasicAuth>` 注册到 app data。
- `MetricsBasicAuthMiddleware`：挂到抓取 resource 上的 Actix `Transform`，与 `MetricsMiddleware` 读 recorder、`prometheus_resource` 读 provider 一样从 app data 取检查器。
- `MetricsBasicAuth::authorize(&request)`：中间件内部用的同一次检查，返回 `#[must_use]` 的 `ScrapeAccess::{Allowed, Refused}`。产品自己拼抓取 handler 时才直接调用；挂中间件时不用。
- realm 是 [Basic credentials](#basic-credentials) 的 `BasicRealm`；凭据的解析与上限也在那里（`BasicCredentials::parse`），challenge 是 `basic_challenge(realm)`。

`metrics-auth` 只启用 `aster_forge_auth` 的 `password` feature。产品按自身会话需求启用 `tokens` 或 `accounts`。

```toml
aster_forge_middleware = { git = "https://github.com/AsterCommunity/AsterForge", features = ["metrics-auth"] }
aster_forge_metrics = { git = "https://github.com/AsterCommunity/AsterForge", features = ["basic-auth"] }
```

接入方式：

```rust
use aster_forge_middleware::basic_auth::actix::BasicRealm;
use aster_forge_middleware::metrics_auth::actix::{MetricsBasicAuth, MetricsBasicAuthMiddleware};

// 编译期校验。
const METRICS_REALM: BasicRealm = BasicRealm::new("AsterDrive metrics");

// 每进程一次，放在 HttpServer::new 工厂之外；产品决定配置来源与 realm。构造不会失败。
let scrape_auth = web::Data::new(MetricsBasicAuth::new(
    observability.prometheus.basic_auth.clone().unwrap_or_default(),
    METRICS_REALM,
));
HttpServer::new(move || {
    App::new().app_data(scrape_auth.clone()).service(
        web::scope("/health").service(
            aster_forge_observability::actix::prometheus_resource("/metrics")
                .wrap(MetricsBasicAuthMiddleware),
        ),
    )
})
```

契约：

- **进程级预算**：每个 worker clone 的是同一个 `web::Data`，共享一个 `PasswordHashRuntime::default()`（两个并发 Argon2 job）与凭据快照。在 worker 工厂里构造会让预算乘以 worker 数。凭据轮换需要构造新实例。
- **注入方式**：检查器走 app data 而不是 `wrap(instance)`，产品可以在 server 工厂里按 feature 条件注册，route builder 不需要多一个随 feature 变化的参数。没有注册检查器时 fail-closed：返回同样的空 401（realm 为 `metrics`）。这是固定的配置错误，每个 worker 只记一次 `WARN`，之后的请求记 `DEBUG`。
- **与登录隔离**：运行时归检查器私有，抓取流量与登录流量互不耗尽对方预算。
- **Busy fail-closed**：使用 `try_verify_password`，预算饱和立即返回 401 并记 `DEBUG`（`reason = "password_budget_saturated"`；登录风暴期间抓取端间歇 401 是容量问题，不是故障，也不是凭据失效），不排队；permit 归 blocking job 所有，HTTP future 被丢弃也不会提前释放。其他验证错误（例如损坏的 hash）同样 401 并记 `WARN`。
- **先验密码再比用户名**：用户名错误与密码错误付出同样的 Argon2 成本，用户名用常量时间比较。
- **解析**：`BasicCredentials::parse`（见 [Basic credentials](#basic-credentials)）。所有拒绝都发生在密码工作之前。
- **响应**：缺失头、格式错误、用户名错误、密码错误、预算饱和都返回同一个空 body 的 401，带 `WWW-Authenticate: Basic realm="<realm>", charset="UTF-8"` 与 `Cache-Control: no-store`，请求不会到达导出 handler。放行的响应保留下游 status、body 与 content-type，`Cache-Control` 强制为 `no-store`。
- **未配置即直通**：`enabled = false`（含 `MetricsBasicAuthConfig::default()`）时不解析任何头，直接放行并仍设置 `no-store`，产品可以无条件挂载。

产品保留：配置 schema（通常是 `observability.prometheus.basic_auth`，由 `ObservabilityConfig` 校验）、realm 命名、挂载路径，以及何时挂载抓取 resource。产品侧原有的 `MetricsAuth` 与手写中间件在接入时删除，不保留转发层。

## Basic credentials

模块：`aster_forge_middleware::basic_auth::actix`（`actix` feature，#738）

HTTP Basic（RFC 7617）的解析和 challenge，抓取端点（上一节）和产品的 WebDAV 都用这一份：

- `BasicCredentials::parse(headers) -> Option<BasicCredentials>`：恰好一个 `Authorization` 头（缺失或重复都是 `None`），scheme 大小写不敏感（RFC 9110 §11.1），与凭据之间是一个或多个空格（`1*SP`，制表符等其他空白拒绝），规范 Base64（带 padding），UTF-8，第一个 `:` 分隔用户名与密码（后续 `:` 属于密码）。值超过 `MAX_AUTHORIZATION_HEADER_LEN`（8192）、用户名超过 `MAX_USERNAME_LEN`（256）、密码超过 `MAX_PASSWORD_LEN`（4096，均按字节，等于上限时接受）或任一字段含控制字符时是 `None`。`username()` / `password()` 原样返回；`Debug` 不显示两者。
- `basic_challenge(realm) -> HeaderValue`：`Basic realm="<realm>", charset="UTF-8"`（RFC 7617 §2.1：客户端按 UTF-8 编码非 ASCII 凭据，正是 `parse` 期望的）。
- `BasicRealm`：challenge 里的 realm。`BasicRealm::new` 是 `const fn`，只接受非空、可打印 ASCII 且不含 `"` 和 `\` 的字面量（能不经转义放进 HTTP quoted-string）；写在 `const` 里时非法 realm 编译失败。realm 总是产品字面量。

`parse` 返回 `None` 时，按凭据错误同样回 401 和 `basic_challenge`，不区分原因。用户名和密码交给产品的 `CredentialVerifier`（WebDAV 账号用 `ExactIdentifier`）。

```rust
use aster_forge_middleware::basic_auth::actix::{BasicCredentials, BasicRealm, basic_challenge};

const WEBDAV_REALM: BasicRealm = BasicRealm::new("AsterDrive WebDAV");

let Some(credentials) = BasicCredentials::parse(request.headers()) else {
    return HttpResponse::Unauthorized()
        .insert_header((header::WWW_AUTHENTICATE, basic_challenge(WEBDAV_REALM)))
        .finish();
};
let identifier = ExactIdentifier::new(WEBDAV_NAMESPACE, credentials.username())?;
// verifier.verify(CredentialAttempt { identifier, password: credentials.password(), source }, ..)
```

## Runtime CORS

模块：`aster_forge_middleware::cors::actix`

主要类型：

- `RuntimeCors`
- `RuntimeCorsConfig`
- `RuntimeCorsPolicy`
- `CorsAllowedOrigins`
- `CorsMiddlewareError`
- `CorsMiddlewareErrorKind`

Forge 负责产品无关的 Actix CORS 机械行为：

- 读取 `Origin`。
- 策略未启用或没有有效允许来源时，在解析 `Origin` 前原样透传请求。
- 判断 same-origin、preflight 和普通跨源请求。
- 校验 `Access-Control-Request-Method` 与 `Access-Control-Request-Headers`；header 名匹配不区分大小写（配置里的 `Content-Type` 能匹配 preflight 请求的 `content-type`）。
- 应用 `Access-Control-Allow-Origin`、`Access-Control-Allow-Credentials`、`Access-Control-Allow-Methods`、`Access-Control-Allow-Headers`、`Access-Control-Max-Age`、`Access-Control-Expose-Headers`。
- 维护 `Vary`。
- 对不允许的跨源请求返回 `403`。

产品侧通过 `RuntimeCorsConfig` 注入：

- runtime policy resolver，返回当前的 `Arc<RuntimeCorsPolicy>`，例如从 `AppState` 的 `RuntimeConfig` 取 `DerivedConfig` 的值。
- exempt path predicate，例如静态前端资源、favicon、service worker。
- allowed methods、allowed request headers、exposed response headers。
- 可选的额外 origin scheme 解析规则；这只扩展语法，最终仍需精确 origin 白名单匹配。
- `CorsMiddlewareError` 到产品错误类型的映射。

`CorsMiddlewareErrorKind` 区分两类边界：

- `InvalidRequest`：客户端传入了非法 `Origin` 或 preflight header，通常映射为产品的 `400` validation error。
- `InvalidResponse`：下游响应或 middleware 生成的 header 无法序列化，通常映射为产品的 `500` internal error。

这样产品可以保留稳定错误码，而不需要根据错误字符串猜测来源。

典型接入：

```rust
use actix_web::{Error, dev::ServiceRequest, http::header, web};
use aster_forge_middleware::cors::actix::{RuntimeCors, RuntimeCorsConfig};
use aster_forge_middleware::cors::{CorsMiddlewareError, CorsMiddlewareErrorKind};

fn runtime_cors() -> RuntimeCors {
    RuntimeCors::new(
        RuntimeCorsConfig::new(
            |req: &ServiceRequest| {
                let state = req
                    .app_data::<web::Data<AppState>>()
                    .ok_or_else(|| AsterError::internal_error("AppState not found"))?;
                // `DerivedConfig<RuntimeCorsPolicy>`：配置变更后才重新解析。
                Ok(state.runtime_config().cors_policy())
            },
            |path| path == "/" || path.starts_with("/assets/"),
            |error: CorsMiddlewareError| -> Error {
                match error.kind() {
                    CorsMiddlewareErrorKind::InvalidRequest => {
                        AsterError::validation_error(error.message()).into()
                    }
                    CorsMiddlewareErrorKind::InvalidResponse => {
                        AsterError::internal_error(error.message()).into()
                    }
                }
            },
        )
        // 服务自己的 origin：配置了公开地址就用它；还没配置（新装）时，取与请求到达时的
        // `Host` 相同 host 的 `Origin`（http 或 https）。从不读 Forwarded / X-Forwarded-*（#615 后续）。
        .request_origin(|req: &ServiceRequest| {
            let state = req
                .app_data::<web::Data<AppState>>()
                .ok_or_else(|| AsterError::internal_error("AppState not found"))?;
            if let Some(origin) = state.runtime_config().public_origin() {
                return Ok(Some(origin));
            }
            let header = |name| req.headers().get(name).and_then(|value| value.to_str().ok());
            Ok(header(header::ORIGIN).filter(|origin| {
                header(header::HOST).is_some_and(|host| {
                    origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://"))
                        == Some(host)
                })
            }).map(str::to_owned))
        })
        .allowed_methods(["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"])
        .allowed_headers(["authorization", "content-type", "x-csrf-token", "x-request-id"])
        .exposed_headers(["content-length", "etag", "x-request-id"])
        .additional_origin_schemes(["chrome-extension"]),
    )
}
```

`additional_origin_schemes` 不按 scheme 放行请求。即使配置了 `chrome-extension`，策略中仍然
必须列出完整的 `chrome-extension://<extension-id>`，其他扩展 ID 会继续被拒绝。通用
HTTP(S) origin、public site URL 和 CSRF 来源解析不受这个 CORS 专用扩展点影响。

不要把产品 auth、admin 权限、用户实体、config key 或错误码写进 Forge。不同产品可以用同一套 CORS 机械层，但通过不同的 policy resolver 和 header 列表表达自己的业务需求。

## CSRF

模块：`csrf`（框架无关）与 `csrf::actix`（Actix request adapter）；Axum 见上文。

主要 API：

- `build_csrf_token()`
- `CsrfTokenNames::new(cookie_name, header_name)`、`CsrfTokenNames::default()`（`aster_csrf` / `X-CSRF-Token`）
- `is_unsafe_method(method)`：接受任何 `AsRef<str>` 的方法类型，Actix（`http` 0.2）和 Axum（`http` 1）直接传 `req.method()`
- `csrf::actix::ensure_double_submit_token(&HttpRequest, &CsrfTokenNames)`
- `csrf::actix::ensure_request_source_allowed(&HttpRequest, &RequestSourcePolicy)`
- `RequestSourcePolicy { own_origin, public_site_origins, mode }`：两端共用的来源检查。`own_origin: OwnOrigin` 是服务自己的 origin：
  - `OwnOrigin::Configured { scheme, host }`：产品配置的公开地址（TLS 终止在代理时 scheme 写 `https`）。有了就用它，这时请求的 `Host` 不被信任。
  - `OwnOrigin::RequestHost`：请求到达时的 `Host` 头（HTTP/2 下是 URI authority），从不读 `Forwarded`、`X-Forwarded-*`。用在产品还没有公开地址的时候（新装后、管理员在设置页填公开地址之前）：`Origin`/`Referer` 的 host 和端口与它相同即为本站（`http`、`https` 都算）。这对 CSRF 是安全的：跨站页面设不了 `Host`，它能写的转发头不会被读；代理改写 `Host` 时只会误拒，不会放过外站。信任 `Host` 的危险在于拿它生成 URL（Drive#870），不在于这个比较。没有 `Host` 时只信任 `public_site_origins`。
  - 两个 adapter 的实现相同，parity 测试覆盖两种模式。Actix 原来经 `connection_info()` 读转发头，已改掉（#615 后续）。
- `csrf::axum::ensure_double_submit_token(&HeaderMap, &CsrfTokenNames)`、`csrf::axum::ensure_request_source_allowed(&Request<B>, &RequestSourcePolicy)`（要整个请求：`RequestHost` 读 `Host` 和 URI authority）

每个操作只有一个入口（#615）：`ServiceRequest` 的调用方传 `req.request()`；默认名传 `&CsrfTokenNames::default()`。原来的 `_with_names` / `ensure_service_*` 变体、`default_csrf_token_names()`、`csrf::actix::CsrfTokenNames` 和 `csrf::actix::is_unsafe_method` 已删除，`CsrfTokenNames` 只有核心一份。核心里的 `ensure_token_values`、`ensure_headers_allowed`、`request_origin` 改为 crate 内部：产品只经 adapter 入口调用。

主要类型：

- `CsrfTokenNames`
- `RequestSourceMode`
- `CsrfError`
- `CsrfErrorKind`

Forge 只做产品无关的 CSRF 机制：

- URL-safe 32-byte random token。
- cookie 与 header 的 double-submit 校验（常量时间比较，避免 token 值的时序侧信道）。默认名是 `aster_csrf` 和 `X-CSRF-Token`（`CsrfTokenNames::default()`），产品可以传入 `CsrfTokenNames` 使用自己的 cookie/header 名。
- `Origin` / `Referer` / `Sec-Fetch-Site` 来源校验。
- 请求 source header 长度上限和 origin 规范化。

产品侧负责把 `CsrfErrorKind` 映射到自己的错误码、HTTP response 和审计字段。`CsrfError::message()` 和 `CorsMiddlewareError::message()` 返回固定的 `&'static str`，不含 header 值、token 或配置的名字；超长的 source header 另由 `CsrfError::max_bytes()` 给出上限（#307）。例如 Drive 可以映射到 `ApiErrorCode::AuthCsrfCookieMissing`，Yggdrasil 可以映射到自己的 `AsterError::auth_csrf_missing()`。

推荐接入方式：

```rust
use std::sync::OnceLock;

use actix_web::HttpRequest;
use aster_forge_middleware::csrf::actix::ensure_double_submit_token;
use aster_forge_middleware::csrf::{CsrfError, CsrfTokenNames};

static CSRF_NAMES: OnceLock<CsrfTokenNames> = OnceLock::new();

fn init_csrf_names() -> Result<(), CsrfError> {
    let names = CsrfTokenNames::new("aster_yggdrasil_csrf", "X-Aster-Yggdrasil-CSRF")?;
    let _ = CSRF_NAMES.set(names);
    Ok(())
}

fn csrf_names() -> &'static CsrfTokenNames {
    CSRF_NAMES.get_or_init(CsrfTokenNames::default)
}

fn ensure_token(req: &HttpRequest) -> Result<(), CsrfError> {
    ensure_double_submit_token(req, csrf_names())
}

fn csrf_header_for_cors() -> &'static str {
    csrf_names().header_name_str()
}
```

接入注意点：

- `public_site_origins` 由产品 runtime config 提供。
- CSRF helper 不知道产品登录态；middleware 应该只在 cookie-authenticated unsafe method 上调用。
- `RequestSourceMode::Required` 适合强制要求可信 `Origin`/`Referer` 的写操作。
- `OptionalWhenPresent` 适合兼容旧客户端，但仍会拒绝明确不可信的来源。
- 同一个浏览器 origin 上部署多个 Aster 服务时，不要共享默认 CSRF cookie/header 名；每个产品应该在启动时初始化自己的 `CsrfTokenNames`。
- CSRF token names 不适合运行时热切。改名会让浏览器已有 cookie、前端发送的 header 和后端校验出现短时间不一致，应该通过静态配置或环境变量设置，并在重启后生效。
- 自定义 header 名必须同步加入产品的 CORS preflight allow-list。Forge 提供 `CsrfTokenNames::header_name_str()`，就是为了让产品在构造 `Access-Control-Allow-Headers` 时复用同一份名字。

## Request ID

模块：`aster_forge_middleware::request_id::actix`

主要类型：

- `RequestIdMiddleware`
- `request_id::RequestId`：两端共用的一个类型（`as_str()`，字段私有），由中间件放进 request extensions

接入方式：

```rust
use aster_forge_middleware::request_id::actix::RequestIdMiddleware;

app.wrap(RequestIdMiddleware)
```

两端中间件都为每个请求生成新的 UUID v4，不接受客户端传入的 `X-Request-ID`。这个边界避免把未经信任、未限制格式的请求值当成服务内部标识。handler 从 request extensions 中读取 `RequestId`，响应的 `X-Request-ID` 返回同一值（覆盖下游同名头），用于日志与错误链路。

接入注意点：

- 产品侧决定是否把 request id 暴露给前端。
- 中间件为每个请求开一个 INFO 级 `request` span，字段为 `request_id`、`method`、`route`（匹配到的路由模式，没有匹配时为 `"unmatched"`，从不记录原始路径）和待填的 `account_id`。产品认证请求之后用 `aster_forge_logging::record!(Span::current(), account_id = ..)` 填入内部账号 id（以前叫 `user_id`）。span 未启用时 method 与 route 不会被计算，也不分配内存。
- 产品侧决定自己的其他日志字段名，例如 `trace_id`。
- 不要在业务 service 里重新生成 request id，否则请求链路会断。

## 决策日志

请求路径上的决策只记 `DEBUG`（客户端地址来源记 `TRACE`；没有连接对端、或 IP 限流外层没装客户端地址中间件这两种配置错误记 `ERROR`），字段都是代码选定的静态分类，从不记录 key、IP、Origin、token 或请求头的值：

| 事件 | 级别 | 字段 |
| --- | --- | --- |
| `rate limit refused the request` | DEBUG | `reason`（`quota_exhausted` 带 `retry_after_ms`；`no_decision` 表示共享存储没给出配额决定，带一个周期的 `retry_after_ms`；`key_unavailable` 表示产品取 key 失败） |
| `rate limit tier ready` | INFO | 每个档位构造时一次：`rate_limit_tier`、`backend`、`scope`（`process` / `shared`）、`fallback`（`local` / `refuse`） |
| `shared rate limit store unavailable; the tier decides with this instance's local bucket` | WARN，重复 DEBUG | `rate_limit_tier`、`fallback = "local"`；每次故障每个档位一条 WARN（`FailureEdge`） |
| `shared rate limit store gave no decision; the tier refuses requests` | WARN，重复 DEBUG | `rate_limit_tier`、`fallback`、`error`；`Refuse` 档位遇到宕机或任一档位遇到命令错误 |
| `rate limit tier decides on the shared store again` | INFO | `rate_limit_tier`；故障后共享存储第一次重新决定 |
| `CORS refused the request` | DEBUG | `reason`（`CorsRejection::as_str`：`origin_not_allowed`、`method_not_allowed`、`headers_not_allowed`） |
| `CSRF refused the request` | DEBUG | `reason`（`CsrfErrorKind::as_str`），由两端 adapter 背后的同一份核心检查记录 |
| `client address resolved` | TRACE | `source`：`peer`（直连对端不是可信代理）、`forwarded_for`（可信代理的 `X-Forwarded-For` 给出客户端）、`peer_fallback`（可信代理没有给出可用链） |
| `no connection peer: use TCP; on axum use into_make_service_with_connect_info` | ERROR | 无；请求回 500（`client_ip` 中间件） |
| `the IP rate limit has no client address: …` | ERROR | 无；请求回 500（IP 限流外层没装 `client_ip` 中间件） |

## Security headers

模块：`aster_forge_middleware::security_headers::actix`

主要 API：

- `default_headers()`
- `X_FRAME_OPTIONS_VALUE`
- `REFERRER_POLICY_VALUE`
- `X_CONTENT_TYPE_OPTIONS_VALUE`

接入方式：

```rust
use aster_forge_middleware::security_headers::actix::default_headers;

app.wrap(default_headers())
```

两端都只补缺失的响应头，保留产品已设置的 `no-referrer`、`DENY` 等策略。默认头用于普通后端管理界面和 API 服务：

- `X-Frame-Options: SAMEORIGIN`
- `Referrer-Policy: strict-origin-when-cross-origin`
- `X-Content-Type-Options: nosniff`

如果产品有 WOPI、iframe preview 或跨站嵌入需求，不要硬改 Forge 默认值。应该在产品侧选择是否使用默认 middleware，或者在产品侧单独实现更具体的 header 策略。

## 测试要求

接入产品仓库后至少覆盖：

- 无 request id 请求会生成 request id。
- 客户端传入的 request id 会被新的 UUID v4 替换，extension 与响应头一致。
- CORS preflight allow/deny、普通跨源 allow/deny、same-origin bypass、`Vary` 头；默认和自定义拒绝 factory、三种拒绝原因、解析/构造错误分类、产品响应保留与遗留 CORS 允许头清理。
- CSRF safe/unsafe 方法、cookie/header 缺失/空/不匹配、自定义名称、来源 header 优先级和长度边界。
- metrics enabled 时成功和错误响应都会记录。
- metrics disabled 或缺失 recorder 时不影响请求。
- 抓取端点 Basic auth：产品接线下错误凭据 401、正确凭据 200 且 content-type 不变、未配置时直通；Forge 已覆盖解析边界、Busy fail-closed 与 no-store，产品只需证明自己的配置与挂载。
- 默认安全头出现在成功和失败响应里，保留产品已设置的更严格策略。
- 特殊路由如果不能使用默认安全头，需要有单独测试说明原因。

模块测试使用 lib unit tests（各模块 `#[cfg(test)] mod tests`）；公开拒绝 factory 的回归在
`tests/cors_rejection_contract.rs`，通过真实 Actix Service/Axum Router 验证响应和回调边界。
Axum 测试使用 `tower::ServiceExt::oneshot`。双 transport feature 还会运行跨框架
request ID/security/CORS 契约测试，包括拒绝响应的一致性。限流并发验证共享 burst，额度恢复使用
governor fake clock，不依赖 sleep。共享模式在 `rate_limit::tier` 的单元测试里用确定性的共享存储替身
（`ManualClock`）覆盖模式选择、启动回落、两个实例共享一个 burst、`Local` 降级与恢复的日志边沿、`Refuse`
拒绝、命令错误、key 哈希和指标；`shared-rate-limit-redis` 测试集（`tests/shared_rate_limit_redis.rs`，需要
Docker）在真实 Redis 上验证两个实例的并发 burst 恰好放行 `burst`、Redis 中没有明文 IP、停掉并重启 Redis
时各档位的 fallback 与恢复。

```bash
bash scripts/test-middleware-features.sh
cargo clippy -p aster_forge_middleware --all-targets --all-features -- -D warnings
```

本地脚本覆盖无默认 feature、Actix、Axum、双 transport、各自带 metrics 的矩阵，以及 `metrics-auth`，并检查 Axum-only 正常依赖树无 Actix。示例也纳入编译；远端在 middleware 或其 workspace 依赖变化时运行该 crate 的默认、无默认、each-feature 和 all-features 测试，完整 workspace feature matrix 保留在每周或手动全量验证中。

## 参考项目

- AsterYggdrasil：Actix app 初始化和 request id 日志链路。
- AsterDrive：WebDAV、WOPI、预览等路由如果需要特殊 header，优先在产品侧覆盖，不反推 Forge 默认值。

## 重复代理字段与 CORS 凭据

Actix/Axum adapter 按线缆顺序合并所有 `X-Forwarded-For` 字段，再从右向左寻找可信代理确认的第一个非可信地址。读到非法字段值或空字段时回退 direct peer；direct peer 不可信时不会采用代理字段。代理仍应清理或正确追加客户端传入的头。

启用的 CORS policy 明确禁止 credentials 时，移除下游遗留的所有 `Access-Control-Allow-Credentials` 值，避免与本层新增的 allow-origin 组合后越过策略。未启用或 exempt 的请求继续透传。
