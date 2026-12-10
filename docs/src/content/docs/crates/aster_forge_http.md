---
title: "aster_forge_http"
---

> API 参考：[docs.rs/aster_forge_http](https://docs.rs/aster_forge_http)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_http` 提供产品无关的 outbound HTTP 传输辅助。它通过 `HttpClient::builder()` 统一装配 reqwest 连接池，并负责用 `reqwest`
严格限制响应体大小，以及把内存中的 `http::Request<Vec<u8>>` 执行为有界的
`http::Response<Vec<u8>>`。

## 所有权边界

Forge 负责：

- 同时检查声明的 `Content-Length` 和实际流式累计大小。
- 在没有长度头、chunked 传输或长度头不可信时继续执行实际大小限制。
- 保留 response status、version、headers 和有界 body。
- 提供不包含响应正文的 transport 错误。

产品或协议 crate 继续负责：

- endpoint、timeout、proxy、TLS 和 User-Agent 策略；factory 固定禁止自动 redirect。
- 各调用点使用的具体字节上限。
- 非 2xx 状态处理和产品错误映射。
- response body 的协议解析。

这个 crate 不提供全局 client、endpoint registry 或产品错误类型。

## Cargo features 与 TLS 后端

默认 feature 是 `rustls-aws-lc-rs`（推荐的后端）。基础能力包含 bytes body、请求签名入口、observer 和有界响应读取。
workspace 的 reqwest 关闭默认 features；下游 `default-features = false` 不会被 Forge 的依赖声明抵消。

| Feature | 能力 |
| --- | --- |
| `json` / `form` / `query` | 分别提供请求 builder 的 `.json()` / `.form()` / `.query()` |
| `multipart` | `.multipart()` 与 reqwest multipart 类型 |
| `stream` | reqwest streaming body/response API；有界读体自身无需此 feature |
| `blocking` | `build_blocking()` |
| `http2` / `charset` / `system-proxy` | HTTP/2、响应 charset 解码、系统代理发现 |
| `rustls-aws-lc-rs`（默认） | rustls + aws-lc-rs，平台信任验证；同时选定 `aster_forge_tls/aws-lc-rs` |
| `native-tls` / `native-tls-vendored` | 平台 native TLS；后者在使用 OpenSSL 的平台编译 vendored OpenSSL |

**TLS 后端在编译期选定（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)，#166）。** `rustls-aws-lc-rs`、`native-tls` 最多开一个，两个都开是这个 crate 的 `compile_error!`。Forge 不支持 ring（rustls 0.23.48 已弃用它的 ring provider，见 RFC 0003 修订记录）。没有运行时选择：没有 `tls_backend()`，也没有 `TlsBackend`；`build()` / `build_blocking()` 用编译进来的那个后端，并显式告诉 reqwest，reqwest 自己的默认不起作用。不开任何 TLS feature 也合法（只能用明文 HTTP；证书 API 只在编译了 TLS 时存在，关闭 TLS 不等于关闭证书验证）。

- rustls 的加密 provider 是全产品唯一的 aws-lc-rs，由 [`aster_forge_tls`](../aster_forge_tls/) 保证：任何依赖给 rustls 再开一个 provider 时编译失败。
- 运行时没有人安装 provider，产品启动时也不用调用任何东西（RFC 0003 规则 5）。`rustls-aws-lc-rs` 下 reqwest 直接用 aws-lc-rs，不需要进程默认。
- 不同驱动 crate 可以选不同后端，例如 http 用 rustls、mail 用 native-tls。
- **中间 crate 不做选择**：`aster_forge_external_auth`、`aster_forge_metrics` 等依赖本 crate 时一律 `default-features = false`，不开任何 TLS feature，由产品选择；`scripts/ci/check-db-tls-selection.py` 在 CI 里检查。
- `build()` / `build_blocking()` 的错误类型是 `HttpClientBuildError`（#389）：固定文本 "the HTTP client could not be configured"，reqwest 的错误只作为它的 `source()`（`&dyn Error`），不出现在公开类型里。
- 构造时就知道自己需要 TLS 的组件（例如 `https` 的 OTLP 端点）调用 `aster_forge_http::require_tls(what)`：编译了 TLS 后端时返回 `Ok(())`，否则返回共享错误 `aster_forge_tls::TlsNotCompiled`（写明这个 crate 和应开的 feature），组件用自己的一个变体包装它，让配置在启动时失败而不是每次请求失败。
- 接收产品 builder 的组件可以用 `settings()`（`HttpClientSettings`：超时、proxy 选择）说明并测试自己改了什么。

ACME 类 JSON/bytes 消费方只需：

```toml
aster_forge_http = { git = "https://github.com/AsterCommunity/AsterForge", features = ["json"] }
# 换后端：default-features = false, features = ["json", "native-tls"]
```

外部认证和 metrics 的 OTLP exporter 使用产品在本 crate 上选的后端；产品可分别通过 `ExternalAuthProviderConfig::outbound_http_client` 和 `OtlpMetricsConfig::outbound_http` 注入自己的 client 或 builder。Mailpit 的本地 HTTP fixture 只请求 JSON。

## 读取有界响应体

```rust
let body = aster_forge_http::read_reqwest_body_limited(response, 1024 * 1024)
    .await
    .map_err(ProductError::upstream)?;
```

错误是类型化的 `ResponseBodyError`（#307）：`TooLarge { limit }` 表示声明或实际的正文超过上限，
`Read(HttpTransportError)` 表示读流中断。`Display` 是固定文本，
不包含响应正文；调用方按变体映射到自己的错误边界，不解析文本。

## 执行 buffered HTTP 请求

```rust
let response = aster_forge_http::execute_reqwest_buffered_limited(
    &client,
    request,
    1024 * 1024,
)
.await?;
```

该 helper 适合要求 `http::Request<Vec<u8>>` / `http::Response<Vec<u8>>` adapter 的协议库，
例如 `openidconnect::AsyncHttpClient`。调用方传入由 `HttpClient::builder()` 装配的
`HttpClient`：factory 禁止自动 redirect，timeout 等其余策略由产品显式配置。

失败是 `BufferedHttpError`：`Transport(HttpTransportError)`（请求无法转换或发送）、`ResponseTooLarge { limit }`（正文超过上限）、
`ResponseBody(HttpTransportError)`（读流中断）。超限和读流中断是两个变体，调用方据此区分
"响应不可用"和"请求没有完成"（#307）。响应由已类型化的状态、版本和头直接组装，不会失败，原来的 `ResponseBuild` 变体已删除（#389）。

## 错误类型（#389）

本 crate 包装 reqwest，所以请求和响应类型（`reqwest::Request`、`reqwest::Response`、`http::Request` / `Response`）就是 reqwest 和 `http` 的类型，这是有意的；`HttpClient::execute` / `HttpRequestBuilder::send` 仍返回 `reqwest::Error`（有意保留，见 #389）。**错误类型**是 Forge 自己的，reqwest 大版本升级不会因此变成 Forge 的 breaking change：

- `HttpTransportError`：`kind()` 返回 `HttpTransportKind`——`Timeout`（连接、读或总超时）、`Connect`（DNS、TCP、TLS 或 proxy 握手失败，请求未发出）、`Request`（请求无法由各部分构造，未发送）、`Exchange`（其余所有失败：连接后断开或在响应完成前关闭、响应正文流失败等）。分类只看 reqwest 的标志（超时优先于连接失败），是本 crate 唯一的分类：observer 看到的 `HttpOutcome` 是 `Response`、`Failed(HttpTransportKind)` 或 `Cancelled`，失败时带的就是同一个 kind。`execute` / `send` 返回的 `reqwest::Error` 用 `HttpTransportError::from(error)` 转换，同样去掉 URL、按同一个分类器分类，调用方据 `kind()` 分支，而不是调用 reqwest 的 `is_timeout()` 等。`Display` 按 kind 是固定文本，`Debug` 只显示 kind；reqwest 的错误去掉请求 URL（URL 可能带凭据）后只作为 `source()`。
- `HttpClientBuildError`：见上。

调用方按 `kind()` 或变体分支，不解析文本，也不对 `source()` 向下转型成 reqwest 的类型（那会把 reqwest 版本重新变成自己的依赖）。

## 测试要求

- body 恰好等于限制时成功，超过一个字节时失败。
- `Content-Length` 超限在读取前失败。
- chunked 或缺失长度头的实际 body 超限时失败。
- buffered adapter 保留 status、version、headers 和 body。
- 错误的 `Display` / `Debug` 不包含响应正文。


## 统一装配与执行

```rust
let client = aster_forge_http::HttpClient::builder()
    .user_agent("ExampleProduct/1.0")
    .connect_timeout(std::time::Duration::from_secs(5))
    .timeout(std::time::Duration::from_secs(15))
    .build()?;
let request = client.get("https://api.example.com/resource").build()?;
// 协议签名可修改 request；execute 不重写 URL、header 或 body。
let response = client.execute(request).await?;
```

默认禁止自动重定向和自动重试，设置非空通用 UA、5 秒连接、30 秒读取/总超时，
90 秒 idle pool、每 host 8 个 idle connection。产品必须注入自己的 UA；启用 `system-proxy` 时代理默认继承系统，
可显式禁用或配置。TLS 保留证书和 hostname 验证，可添加信任根，不提供 insecure bypass。
DNS 地址固定强制禁用代理，不受 builder 调用顺序影响。
流式协议可显式取消总期限/读取期限，但必须自己提供取消、进度和确认响应边界。
`HttpClient` clone 共享连接池；没有 raw client accessor 或 Deref。

## 调用方持有的共享生命周期

`HttpClient::clone()` 只克隆共享句柄：底层 reqwest client、TCP 连接池、传输配置和 observer 都是同一份，
**不会复制连接池，也不会新建连接**。每次 `HttpClient::builder().build()` 才会创建独立池。
产品把 clone 注入 service/session 一次即可，无需额外 `Arc<HttpClient>`，后续请求不必逐层传递池参数。
连接池允许并发请求，但不保证所有请求只使用一条 TCP 连接；HTTP/1 并发通常需要多条连接。
完整消费响应体有利于 keep-alive 复用；有界读取超限或取消时不要为了复用而无界读完响应。

### 池策略与请求策略

| 作用域 | 策略 | 接入方式 |
| --- | --- | --- |
| 池 | TLS backend、根证书、proxy、DNS pinning、connect timeout、idle timeout/数量、observer | 在 builder 中配置；不兼容的信任或代理边界分别 build |
| 池上的请求默认值 | 通用 User-Agent、whole-request timeout、idle-read timeout | builder 设置；不是会话状态 |
| 单次请求 | 账户/会话 User-Agent、Authorization、whole-request timeout | `.header(USER_AGENT, ...)`、`.bearer_auth(...)` / `.basic_auth(...)`、`.timeout(...)` |

请求级 total timeout 覆盖 builder 的 total timeout，既可缩短也可延长，并涵盖响应体消费；
它不覆盖 connect timeout 或 idle-read timeout。需要长请求时必须同时考虑这两个独立限制。
请求 override 不会修改共享默认值，也不会污染下一账户；不要把首个账户的 UA、凭据或 deadline 放进池初始化闭包。
`HttpClient` 只能由 builder 构造（#615）：没有 `From<reqwest::Client>`，也没有接收外部 reqwest client 的 `observed`，
所以每个 client 都带着 builder 的保证（不跟随重定向、不自动重试），本契约对所有 `HttpClient` 成立。

### 批量 CLI 与惰性服务

无需新增 `HttpPool` 同义包装，直接在调用方的 command/service state 中保存
`Arc<tokio::sync::OnceCell<HttpClient>>`；调用方开启 Tokio `sync` feature。Forge 不新增运行时依赖或全局单例。

```rust
use aster_forge_http::HttpClient;
use std::sync::Arc;
use tokio::sync::OnceCell;

// 创建一次，覆盖整条批量命令或嵌入服务生命周期。
let http = Arc::new(OnceCell::<HttpClient>::new());
// 本地 list/show 等路径直接返回，不调用 get_or_try_init。
let client = http.get_or_try_init(|| async {
    HttpClient::builder().user_agent("ExampleProduct/1.0").build()
}).await?;
// 产品 service/session 保存 client.clone()；惰性 session 也可保存 http.clone()。
```

`get_or_try_init` 将并发初始化串行化，仅保存成功结果；失败或初始化 future 被取消后可以重试。
这是初始化重试，不是业务 HTTP 请求自动重放。失败不会永久缓存，也不会自动退避；反复配置错误的报告和退避由产品决定。
初始化只包含共同的传输配置，不能采用“首个账户的配置胜出”。信任/代理策略变化需要创建并注入新的独立 state/client，不能修改现有池。

可运行的 [shared_client.rs](https://github.com/AsterCommunity/AsterForge/blob/master/crates/aster_forge_http/examples/shared_client.rs)
展示批量 CLI 和惰性 session：共享 state 只注入一次，无参数运行是完全离线的本地路径。
嵌入服务可让所有 job 共享同一 AppState，并发调用 session；drop 调用方 state 不会撤销仍被 session/request 持有的句柄。
客户端寿命随最后一个持有者结束；产品仍负责停止新任务、取消或排空在途请求。

### 嵌入服务的提前初始化

如果服务需要启动时报告配置错误，直接 build 并注入 `HttpClient` clone，连 OnceCell 都不需要：

```rust
use aster_forge_http::HttpClient;
use std::time::Duration;

struct RemoteService {
    http: HttpClient,
}
impl RemoteService {
    async fn fetch(&self, url: &str) -> Result<reqwest::Response, reqwest::Error> {
        self.http.get(url)
            .header(reqwest::header::USER_AGENT, "ExampleProduct/session-a")
            .timeout(Duration::from_secs(15))
            .send().await
    }
}
let http = HttpClient::builder().user_agent("ExampleProduct/1.0").build()?;
let first = RemoteService { http: http.clone() };
let second = RemoteService { http: http.clone() };
// first 和 second 共享同一池；产品负责 status、读体上限和协议解析。
```

ACME directory、nonce、账户 JWS、CA 重试和协议响应上限继续属于 ACME，不随连接池共享迁入 Forge。

验证本契约：`cargo test -p aster_forge_http --test client` 证明 clone 跨会话复用同一条 loopback TCP 连接，
请求 UA/凭据不泄漏，短/长请求 deadline 相互独立；`cargo test -p aster_forge_http --example shared_client`
验证本地路径不初始化、并发仅初始化一次、失败和取消后可重试。

## 观测与检查

`HttpObserver` 只接收 method、status、outcome（`HttpOutcome::{Response, Failed(HttpTransportKind), Cancelled}`）、duration，不接收 URL、header、响应正文。
观测边界是开始执行到响应头，不是响应体 EOF；future 被 drop 记录 Cancelled。
文件传输的完整生命周期指标仍由产品负责，observer 不把短期响应头成功冒充传输完成。
`HttpRequestBuilder::build` 保留签名入口，`send` 和 `execute` 都经过同一观测边界。

`blocking` feature 为同步 SDK 提供 `build_blocking()`，必须在 async runtime 外构造/销毁。
blocking transport 与 async 共用 UA/redirect/proxy/TLS/pool 装配规则，但 SDK 自己拥有
同步 I/O、读体限制和观测；不安装 async observer 或 async idle-read timer。
当前消费者是 OTLP HTTP/protobuf exporter，认证 provider 使用可注入的 async HttpClient。
测试 fixture 和 Mailpit 支持也使用 factory。

运行 `uv run scripts/ci/check-http-construction.py` 检查新增构造旁路。
底层 raw reqwest builder 只允许存在于 `aster_forge_http/src/builder.rs` 的 async/blocking 两处。

独立消费检查：`uv run scripts/test-http-crypto-features.py`。fixture 在 workspace 外解析，检查最小依赖、单 feature、每个 TLS 后端加全部其他 feature、两个后端编译失败、默认构建没有 ring、禁用 API、AWS-LC/native TLS 隔离；crate 测试验证 TLS trust/hostname、请求保持、取消与有界读取。

依赖数量参考（2026-11-11，reqwest 0.13.5，`aarch64-apple-darwin`）：相同 rustls + JSON 消费配置，从 alpha.1 的 115 个普通依赖包降至 91 个。用 workspace 外 fixture 的 `cargo tree --target aarch64-apple-darwin --edges normal --prefix none --format '{p}'` 去重；不计 consumer、dev/build 依赖，不用整个 lockfile 的跨平台条目数冒充实际依赖面。数字受平台和依赖版本影响，不是二进制体积或吞吐量保证。
