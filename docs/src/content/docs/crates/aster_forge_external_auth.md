---
title: "aster_forge_external_auth"
---

> API 参考：[docs.rs/aster_forge_external_auth](https://docs.rs/aster_forge_external_auth)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_external_auth` 提供外部认证 provider 的共享驱动、注册表、配置解析和协议类型。它负责 OAuth2/OIDC 连接器机制，不负责产品内的账号绑定、用户创建或权限策略。

## 适用场景

- OIDC 通用 provider。
- OAuth2 通用 provider。
- GitHub、Google、Microsoft、QQ 等专用 provider。
- 统一 provider registry。
- 授权 URL 生成、callback 交换、profile 规范化。
- provider 配置测试。

不适合放在这里的内容：

- 本地用户如何创建。
- 外部账号如何绑定/解绑。
- 登录审计。
- session 写入。
- 管理员配置页面。

## Cargo feature

默认 feature：

- `oidc`
- `oauth2`

可选 feature：

- `github`
- `google`
- `microsoft`
- `qq`
- `openapi`
- `sea-orm`

示例：

```toml
aster_forge_external_auth = {
  git = "https://github.com/AsterCommunity/AsterForge",
  features = ["github", "google", "microsoft", "qq", "openapi", "sea-orm"]
}
```

专用 provider 被放在 feature 后面，目的是让产品按需启用，避免默认二进制带上不需要的连接器。

## 外部登录内核和它的表

外部登录内核（开始、回调、按 provider 建账号、邮件步骤、关联页）和它的表（外部身份、登录流程、待定流程，领域 `com.astercosm.forge.external_auth`）在 `aster_forge_auth` 的 `external` feature 里（`aster_forge_auth::external::{sign_in, store}`），见 [aster_forge_auth](../aster_forge_auth/) 的"外部登录"一节。本 crate 只做协议：provider driver、claims 到 `ExternalAuthProfile` 的映射，以及这些声明对地址担保到什么程度（`flow::Evidence`）。

## 核心类型

公开路径是各领域模块（RFC 0004）：`provider`（kind、协议、选项、driver trait、registry、`provider::normalize`，以及按 feature 编译的内置 driver 子模块 `provider::{oidc, oauth2, github, google, microsoft, qq}`）、`flow`（一次登录在产品和 driver 之间传递的值：`ExternalAuthAuthorizationStart`、`ExternalAuthCallback`、`ExternalAuthProfile`，以及声明对地址担保到什么程度：`Evidence`、`Authority`、`ExternalAuthProfile::evidence`）。根上只保留整个 crate 共用的错误类型。

驱动层：

- `ExternalAuthProviderDriver`
- `ExternalAuthProviderDescriptor`
- `ExternalAuthProviderConfig`
- `ExternalAuthAuthorizationStart`
- `ExternalAuthCallback`
- `ExternalAuthProfile`
- `ExternalAuthProviderTestCheck`
- `ExternalAuthProviderTestResult`

注册层：

- `ExternalAuthProviderRegistry`
- `default_registry()`

类型层：

- `ExternalAuthProviderKind`
- `ExternalAuthProtocol`
- `ExternalAuthProviderOptions`
- `MicrosoftExternalAuthProviderOptions`

规范化层：

- `normalize::normalize_provider_key(value)`
- `normalize::normalize_required_field(value, field, max_len)`
- `normalize::normalize_optional_claim(value, field)`
- `normalize::normalize_scopes_with_default(value, default_scopes, protocol)`
- `normalize::normalize_scopes(value, protocol)`
- `normalize::normalize_icon_url_input(value, max_len)`
- `normalize::normalize_issuer_url_input(value, requirement, max_len)`
- `normalize::normalize_manual_endpoint_input(value, field, requirement, max_len)`
- `normalize::normalize_allowed_domains(value)`
- `normalize::parse_allowed_domains(raw)`
- `normalize::email_domain_allowed(raw, email)`
- `state`、flow token 和浏览器绑定 proof 只存摘要：`aster_forge_crypto::TokenHash::of(..)`（#437；原来的 `normalize::{TokenHash, state_hash, token_hash}` 已删除，见下文「Secret 摘要」）
- `normalize::normalize_return_path(value, max_len)`（拒绝非 `/` 开头、`//` 开头、反斜杠和任何控制字符，防止 redirect/log 注入）
- `normalize::normalize_flow_token(value, max_len)`

`requirement` 是 `normalize::EndpointRequirement::{Required, Optional, Unsupported}`，直接取 `descriptor.requirement(ProviderEndpoint::Token)` 这类调用的结果：provider 描述符按自己的 `*_url_required` 和 `manual_endpoint_configuration_supported` 给出答案，产品不用自己组合这两个标志。issuer 永远不会是 `Unsupported`。

错误层（#307）：

- `ExternalAuthError`：变体按归属分类，`Display` 是固定文本，只含代码选定的字段名、provider kind、协议和 HTTP 状态码，不含提交的值、URL 或 provider 返回的文本。
- `ExternalAuthFieldProblem`：被拒绝的设置、提交值、存储值和 store 条目共用的问题枚举。
- `ProviderFailure`、`ProviderFailureClass`、`ProviderStep`、`ProviderProblem`、`OAuth2ErrorCode`、`ProviderReply`：与 provider 交互失败的脱敏包装。

## 最小接入流程

1. 产品从数据库或配置文件读取 provider 配置。
2. 转成 `ExternalAuthProviderConfig`。
3. 从 registry 取对应 driver。
4. 调 `start_authorization()` 生成跳转 URL 和 state/code verifier 等临时数据。
5. callback 时调 driver 完成 token exchange 和 profile 读取。
6. 产品 service 用 profile 查找或绑定本地用户。

Forge 到第 5 步结束。第 6 步必须留在产品仓库。

## 推荐的产品接入边界

产品侧应直接使用 Forge 的 runtime contract，不要再复制或包装一套同构 driver/registry：

- SeaORM entity、表结构、migration 和加密后的 credential 继续由产品持有。
- 产品数据库字段如果直接持久化 Forge 的 provider kind / protocol，启用 `sea-orm` feature 后直接使用 `ExternalAuthProviderKind` / `ExternalAuthProtocol`；不要复制同构 ActiveEnum 再双向转换。
- 在 service 的持久化边界把数据库 model 转成 `ExternalAuthProviderConfig`。
- 直接调用 `default_registry()`、`ExternalAuthProviderRegistry` 和 `driver_for_provider()`；不要建立只转发 `contains()`、`descriptors()`、`get_driver()` 的产品 registry。
- 直接使用 `ExternalAuthProfile`、`ExternalAuthCallback` 和 `ExternalAuthProviderTestResult`；除非产品 API schema 确实不同，不要复制同字段 DTO 再逐字段转换。
- 产品只需实现一次 `ExternalAuthError` 到产品错误类型的分类映射，让普通 `?` 保持调用点干净。

下面这种 model-to-runtime 转换是必要的持久化 adapter，不属于薄封装。
示例假定依赖启用了 `oauth2` 或 `oidc`（包括通过 github/google/microsoft/qq 间接启用）：

```rust
fn runtime_provider_config(
    provider: &external_auth_provider::Model,
) -> aster_forge_external_auth::provider::ExternalAuthProviderConfig {
    aster_forge_external_auth::provider::ExternalAuthProviderConfig {
        id: provider.id,
        key: provider.key.clone(),
        provider_kind: provider.provider_kind,
        protocol: provider.protocol,
        // ...产品持久化字段映射...
        outbound_http_user_agent: Some(PRODUCT_USER_AGENT.to_string()),
        outbound_http_client: None,
    }
}
```

如果依赖使用 `default-features = false` 且没有启用 `oauth2`/`oidc`，配置结构中没有
`outbound_http_client` 字段，删除示例中该行即可。不要在产品中复制 Forge 的
`#[cfg(feature = "oauth2")]`：Rust cfg 检查的是当前产品的 feature，只有产品显式声明并
转发了对应 feature 时才能这样条件编译。

`EXTERNAL_AUTH_TYPE_STORAGE_LEN` 固定共享 provider kind / protocol 的最小持久化列宽。新 migration 应引用这个契约或保持至少相同宽度；历史 migration 已发布后不要回改，只在后续 migration 中修正不足。

不要为 `start_authorization()`、`exchange_callback()` 或 `test_provider()` 分别增加产品侧纯转发函数。

## Profile 信任语义

`ExternalAuthProfile.email_verification`（`EmailVerification::{Verified, Unverified}`）的最终值由 provider driver 决定，不是 id token 原始声明的透传：

- **GitHub**：只有 emails API 返回的 verified primary email 才置 `Verified`。
- **QQ**：永远是 `Unverified`（QQ 不提供邮箱语义）。
- **Microsoft**：永远是 `Unverified`。多租户 Entra（`common`/`organizations`）下，任何租户管理员都能通过
  claims-mapping policy 控制自己租户签发的 `email`/`email_verified` 声明，该标志不代表邮箱所有权；
  driver 在提取 profile 后强制覆盖，即使 token 带着 `email_verified: true` 也不会穿透。
- **Google / 通用 OIDC**：验证位读 provider 的 `email_verified_claim`：未配置时读 id token 标准
  `email_verified` 声明（openidconnect 未开 `accept-string-booleans`，所以它必须是 JSON bool，
  字符串会被拒绝）；配置成其他声明名时，从已验签的 id token 读该声明（claim 名、点分路径或
  JSON pointer，接受 JSON bool 和字符串 `"true"`/`"false"`，与 OAuth2 驱动一致）。只有明确的
  `true` 才置 `Verified`（descriptor 的 `supports_email_verified_claim: true`），产品应自行评估
  所接 IdP 的声明可信度。

**担保程度**：`ExternalAuthProfile::evidence(Authority { kind, authoritative_domains, trusted_tenant }, email)` 给出 `Evidence::{Authoritative, Verified, None}`：权威域名里、provider 报告已核实（Microsoft、QQ 的标志不算），或受信任的 Microsoft 租户为自己的成员担保（`tenant()` 等于受信任的租户、`domain_owner_verified()`）时是 `Authoritative`；其他报告已核实的是 `Verified`；否则 `None`。外部登录内核（`aster_forge_auth` 的 `external`）按它判断，从不按地址关联账号。

**Microsoft 声明与 openidconnect 升级（A07-N2）**：`microsoft.rs` 用已验签 `id_token` 的 `Display`（openidconnect 4.1 `JsonWebToken::serialize` 的形状 `{signing_input}.{signature}`）取第二段 JSON，读 `tid`、`idp`、`acct`、`xms_edov`。这是对上游 `Display` 内部形状的依赖：升级 `openidconnect` 时（含小版本）先核对 `JsonWebToken` 的 `Display`/`serialize` 形状并跑 Microsoft 测试 `a_token_reports_the_tenant_that_issued_it`、`only_a_member_with_a_verified_domain_vouches`、`a_trusted_tenant_vouches_only_for_its_own_tokens`。形状若变，`verified_payload` 返回 `None`，`tenant` 与 `domain_owner_verified` 全部失效（fail closed：受信任租户不再为任何地址担保，登录照常），需更新 `verified_payload` 并在 CHANGELOG 记录这次 openidconnect 升级与核对结果。

## 规范化规则

模块：`aster_forge_external_auth::provider::normalize`

这个模块收纳 Drive / Yggdrasil 已经重复的 provider 配置规范化规则。它们属于外部认证协议或管理端表单的机械边界，不依赖产品数据库：

```rust
use aster_forge_external_auth::provider::{ExternalAuthProtocol, normalize};

let key = normalize::normalize_provider_key(" GitHub ")?;
let scopes = normalize::normalize_scopes(Some("email profile"), ExternalAuthProtocol::Oidc)?;
let icon_url = normalize::normalize_icon_url_input(Some("/assets/github.svg".to_string()), 2048)?;
let return_path = normalize::normalize_return_path(Some("/settings?tab=login"), 2048)?;

assert_eq!(key, "github");
assert_eq!(scopes, "openid email profile");
assert_eq!(icon_url.as_deref(), Some("/assets/github.svg"));
assert_eq!(return_path, "/settings?tab=login");
```

产品侧仍然负责：

- 把 `ExternalAuthError` 映射成产品错误码和 HTTP response。
- 决定 URL / issuer / return path 的最大长度。
- 构建 callback redirect URI，因为它需要读取产品 runtime config、当前 request host 和产品 API 错误码。
- 本地邮箱格式校验、账号绑定、自动创建用户、审计和 session 写入。
- 为 outbound provider request 注入产品自己的 User-Agent；不要把共享 crate 名称暴露给外部 provider。

OIDC driver 使用 `aster_forge_http` 上的 `reqwest 0.13` bounded adapter 执行 discovery、
JWKS 和 token 请求，并始终限制响应体。未注入 client 时，factory 禁止自动 redirect，
共享 driver 设置 15 秒 timeout；注入时采用产品 client 的 transport 策略，产品应通过
`HttpClient::builder()` 保持禁止重定向并选择适合自己的期限；
产品仍负责注入自己的 User-Agent。`openidconnect` 的默认 reqwest feature 不应重新启用，
否则会把另一代 HTTP transport 带回完整依赖图。

出站 provider endpoint（issuer、discovery、token、userinfo 等）由管理员配置，`validate_url` 只要求 `http`/`https`，**有意不拒绝私有/回环地址**：私有部署可能把 IdP 放在内网；信任边界是管理员配置面。默认 client 配合 redirect 全禁和 15 秒 timeout；注入 client 的 timeout 与 redirect 策略由产品负责。响应体上限始终生效。需要硬隔离时由部署侧网络出口策略负责，而不是拒绝私网地址。

不要在产品仓库保留只重复这些规则的实现。产品常量应直接传给带 `max_len` 等参数的 Forge helper；不要为了注入一个常量建立同名纯转发 helper。

### Secret 摘要（`TokenHash`）

外部认证 secret（OAuth/OIDC `state`、flow token、浏览器绑定 proof）只以 `aster_forge_crypto::TokenHash::of(..)` 的摘要保存和查询（SHA-256，64 位小写 hex，常量时间比较；用法见 [`aster_forge_crypto`](/crates/aster_forge_crypto/) 的「已存 secret 的摘要」一节）。#437 之前它在 `aster_forge_external_auth::normalize` 里，由 `state_hash`、`token_hash` 两个转发函数构造；这些路径已删除，没有 re-export，存储形式不变，不需要数据迁移。

## Registry 入口与测试替换

registry 的入口（#615）：`ExternalAuthProviderRegistry::new()`（本次构建编译进来的全部内置 driver）或进程级的 `default_registry()`；查找用 `get_driver`、`descriptor_for`、`descriptors`、`supported_kinds`、`contains`、`driver_for_provider`（先校验配置再取 driver；单独的 `validate_provider_config` 改为 crate 内部）。provider kind 是封闭的六个值，没有给新 kind 的扩展点，所以原来的 `empty()`、`with_external_registrations`、`add`/`add_arc`、`register_arc`、`ensure_provider_supported`、`oidc()` 和错误 `DriverAlreadyRegistered` 已删除。`register(driver)` 替换某个 kind 的 driver，是产品测试换成假 driver 的方式：

```rust
let mut registry = aster_forge_external_auth::provider::ExternalAuthProviderRegistry::new();
registry.register(fake_oidc_driver)?; // 描述符的 kind 必须与 driver 的 kind 一致
```

## 错误边界

`ExternalAuthError` 的每个变体说明失败归谁，产品按变体映射，不解析文本：

| 变体 | 含义 | 建议映射 |
| --- | --- | --- |
| `InvalidInput { field, problem }` | provider 设置或提交值（`return_path`、`flow_token`）被拒绝 | 提交值（`return_path`、`flow_token`）被拒绝是请求的校验错误，客户端改正后重新提交；provider 设置被拒绝时，管理端保存、测试中是校验错误，登录中说明已存的 provider 配置不可用，是配置错误 |
| `DriverNotRegistered`、`DriverDescriptorMismatch` | 产品的 registry 装配问题 | 配置错误 |
| `ProtocolMismatch` | provider 行的协议与 driver 不符 | 校验错误 |
| `Provider(ProviderFailure)` | provider 失败、拒绝或返回不可用的数据 | 按 `class()` 映射，见下表 |
| `InvalidStored { field, problem }` | 产品存的流程状态（`nonce`、`pkce_verifier`、`redirect_uri`）、provider `options` 或 `allowed_domains` 缺失或损坏 | 内部 / 存储错误 |
| `HttpClient`、`Tls` | fallback HTTP client 构建失败、构建缺 TLS 后端 | 内部 / 配置错误 |

`ProviderFailure::class()` 说明该由谁处理，是两个产品共用的唯一分类（#462）；HTTP 状态码和文案由产品决定：

| `ProviderFailureClass` | 何时 | 建议映射 |
| --- | --- | --- |
| `Unavailable` | 请求没有完成；provider 返回 `server_error`、`temporarily_unavailable`；HTTP 408、429、5xx 且没有能说明原因的已知错误码；或 driver 认出的限流（`ProviderProblem::RateLimited`，例如 GitHub 带 `x-ratelimit-remaining: 0` 或 `retry-after` 的 403） | `503`，稍后重试 |
| `Refused` | 本次登录被拒：`invalid_grant`、`access_denied`、`invalid_request`、`invalid_token`，其他状态下的未知错误码（`OAuth2ErrorCode::Other`，例如 GitHub 的 `bad_verification_code`），或返回的身份没有通过检查（ID token、claim、issuer、client_id） | `401`，重新登录 |
| `Invalid` | provider 的回复或配置有误，要管理员处理：其余 discovery、JWKS 失败，`invalid_client`、`unauthorized_client`、`unsupported_grant_type`、`invalid_scope`、`insufficient_scope`，provider 用自己的错误码说明配置有误（`ProviderProblem::Misconfigured`），其他没有错误码的 HTTP 状态，以及不是预期文档的回复 | 登录中也是 `503`，但用单独的错误码 `external_auth.provider_invalid`、文案和日志级别：重试没有用，要管理员处理（例如 client secret 配错）；管理端测试 provider 时是校验错误（`400`） |

错误码优先于 HTTP 状态：有的 provider 用 5xx 拒绝已用过的 code，GitHub 用 200 返回错误文档。没有能说明原因的已知错误码时，429 归 `Unavailable`：provider 是在对应用限流，没有对这次登录作出判断；带 `invalid_grant` 等已知错误码的 429 按错误码归类。OIDC 和 OAuth2 driver 对同一个失败的 token 回复给出同样的 `problem()` 和 `class()`；带 token 的回复 OIDC 更严格：只接受 HTTP 200、JSON 类型，并且 ID token 要通过校验。

产品只按 `class()` 映射，不要匹配 `ProviderProblem`：它用于日志、指标和管理员排查，加变体是破坏性变更（根目录 `AGENTS.md` R7），只读 `class()` 的产品不受影响。

`OAuth2ErrorCode` 只有 RFC 6749、RFC 6750 的错误码和 `Other`，`OAuth2ErrorCode::parse` 不认任何 provider 自己的错误码。provider 自己的错误码由各自的 driver 在构建失败的那一处读，失败构建后不再改写；通用 OAuth2、OIDC driver 只按 RFC 读。`ProviderProblem::Misconfigured { status, code }` 是 provider 用自己的错误码说明这个 client 的配置有误，`code` 来自 driver 匹配的固定集合，可以显示也可以写日志：

- GitHub：`incorrect_client_credentials`、`redirect_uri_mismatch`。GitHub Enterprise 走通用 OAuth2 driver，这两个码在那里只是 `Other`，归 `Refused`。
- Microsoft：`invalid_resource`（资源没有在租户里配置）。`consent_required` 不算：微软给的处理是把用户送回 `/authorize` 完成同意，所以仍是本次登录被拒。
- Google：provider 没有配置 client secret 时收到的 `invalid_request`（secret 仍是可选设置）。
- QQ：错误码按 [QQ 互联公共返回码](https://wiki.connect.qq.com/公共返回码说明)分类，driver 列出表里的每个码。只有文档明确说是用户授权、code 或 access token 失效的算 `Refused`，过载、限频和内部错误算 `Unavailable`，其余（以及表外的码，此时没有 `code`）都是 `Misconfigured`。

资源服务器在 `WWW-Authenticate` 质询里给的 RFC 6750 错误码（`invalid_request`、`invalid_token`、`insufficient_scope`）优先于回复正文的 `error`；质询里的其他值不算，仍按正文。所以只在头里带 `invalid_token` 的 401 和正文里带它一样是 `Refused`。

`ProviderFailure` 的 `Display`、`Debug` 只给出步骤、问题、HTTP 状态码、RFC 6749 / RFC 6750 错误码和 `Misconfigured` 的 provider 错误码，`source()` 为空。provider 的回复文本（`error`、`error_description`、`WWW-Authenticate`）在 `reply()` 里，底层 HTTP / JSON / OpenID Connect 错误在 `raw()` 里：两者都不要写日志（回复文本是 provider 的原话，可能引用请求；JSON 和 OpenID Connect 错误可能带回复正文和 claim 值），回复文本只给配置该 provider 的管理员看。请求失败时 `raw()` 里的传输错误已经去掉 URL（QQ 的 URL 里有 access token）。产品自己实现的 driver 用 `ProviderFailure::new(step, problem)`，可选 `with_reply`、`with_raw`，再 `.into()` 成 `ExternalAuthError`。

存储的 provider options 用 `parse_external_auth_provider_options` 解析：空值表示没有 options，其余无法解码的值返回 `InvalidStored { field: "options", problem: NotJson { line, column } }`，不再静默回落到默认值。

## 测试要求

- registry 能按 kind 找到启用 feature 下的 provider。
- 未启用 feature 的 provider 不应出现在默认 registry。
- OIDC/OAuth2 配置缺字段时返回可诊断错误。
- callback state/code verifier 的产品侧存取要有集成测试。
- `TokenHash` 的测试随类型移到 `aster_forge_crypto`（固定向量、持久化形式与已存列比较，以及原始 token、别的摘要、大写、截断、加长、空列都不相等）；本 crate 的 store 测试检查 `state` 和 flow token 按 `TokenHash::of` 存储。
- 专用 provider 的 option 解析要覆盖默认值和非法值。

## 参考项目

- AsterDrive：外部认证配置页、provider 测试、专用连接器接入。
- AsterYggdrasil：较轻的外部认证登录链路，适合看 Forge driver 到产品用户绑定的边界。

## 固定专用 provider 与日志边界

Google 固定 `https://accounts.google.com` issuer；GitHub 和 QQ 固定各自官方 authorization/token/userinfo 地址。生产 driver 忽略这些目的地址覆盖，loopback 也不例外。GitHub Enterprise 或其他兼容服务使用通用 OIDC/OAuth2 driver。mock HTTP 测试在通用 driver 或私有低层协议函数中显式注入测试配置，不通过生产 preset 放开目标。

scope 与 allowed-domain 列表用集合去重，保留第一次出现的顺序与既有规范化语义。无效 provider-options JSON 的日志仅记录错误分类、行号和列号，不写入原始文档或可能包含输入值的解析错误文本。

内置 driver 的每个 provider 步骤（OIDC discovery、token exchange、userinfo、GitHub emails、QQ openid）记一条 `DEBUG` 事件 `external auth provider step finished`：`provider_kind`、`step`（`ProviderStep::as_str`）、`outcome`，失败时再加 `error_kind`（`ProviderProblem::as_str`，非 provider 错误为错误变体名）、`status`（HTTP 状态码）、`oauth2_error`（RFC 6749 / RFC 6750 错误码）和 `provider_code`（`Misconfigured` 的 provider 错误码）。这些字段只来自 `ProviderFailure::step()` / `problem()`，从不读取 `raw()` 或 `reply()`。store 的决策同样只记 `DEBUG`：flow 步骤记 `operation`、`provider_id`、`outcome`（`started`、`consumed`、`offered`、`locked`、`closed`），关联、登录和解除关联记 `provider_id`（解除关联为 `identity_id`）、`account_id` 和 `outcome`，过期清理记 `deleted` 与 `limit`。

`ExternalAuthAuthorizationStart`、`ExternalAuthCallback`、`ExternalAuthProfile`、`ExternalIdentity` 与 `IdentitySubject` 的 `Debug` 隐藏 state、nonce、PKCE verifier、code、redirect URI、authorization URL、subject、email 与显示名，只显示这些值是否存在；client secret 的标记统一为 `<redacted>`。


## 产品 HTTP transport 注入

启用 `oauth2` 或 `oidc` 时，`ExternalAuthProviderConfig` 新增
`outbound_http_client: Option<aster_forge_http::HttpClient>`，消费者的 config literal 要补上该字段。
产品应注入一个按自身策略装配并可复用的 client；其 UA、redirect、timeout、proxy/TLS 和
observer 优先于 fallback UA。OAuth2 token/userinfo、GitHub/QQ 扩展请求以及 OIDC
发现/JWKS/token/Microsoft discovery 都使用该 client，不再自行组装另一个 pool。
未注入时使用 Forge factory 的安全默认值和原有协议总期限。不要将可信 client 注入接口
当成 plugin capability API；权限授权、凭据存储、审计仍归产品。

## HTTP 编译能力与 TLS 后端

alpha.1 之后，连接器显式请求 HTTP 的 `json` 和 crypto 的 `sha256`（`aster_forge_crypto` 只由 `oauth2` 和 `store` 启用，只用 `oidc` 的构建不依赖它），不再引入 Argon2 或 secret-envelope 算法。默认 feature 是 `oidc`、`oauth2`。

这个 crate 是中间 crate，不选 TLS（RFC 0003，#166）：没有 TLS feature，依赖 `aster_forge_http` 时 `default-features = false`。连接器（以及没有注入 `outbound_http_client` 时的 fallback client）使用产品在 `aster_forge_http` 上编译期选定的后端，例如产品直接依赖 `aster_forge_http`（默认 `rustls-aws-lc-rs`），或 `default-features = false, features = ["native-tls"]`。没有运行时选择，也没有「两个后端都编译」的配置错误。`aster_forge_http` 没有 TLS 后端时，配置了 `https` 端点（issuer、authorization、token、userinfo）的 provider 在 `validate_provider_config`（以及 `driver_for_provider`）就以 `ExternalAuthError::Tls` 失败，`source()` 是写明应开哪个 feature 的 `TlsNotCompiled`，不会等到第一次请求。`reqwest` 的 `default-features = false` 是刻意的。
