# #465 OAuth 2.0 / OpenID Connect 客户端架构决策

| 字段 | 值 |
| --- | --- |
| 状态 | 设计已按用户实施授权签收；实现与仓库门禁持续更新，外部互操作与独立安全审查证据见 PR |
| 日期 | 2026-12-22 |
| Forge 基线 | `8bcb0e958cf8535ca7f4e5a8a2dc1e00335100eb` |
| 范围 | 自主实现 OAuth 2.0 / OpenID Connect Authorization Code Flow 客户端，移除 `openidconnect`、其 `oauth2` 依赖和 `rsa 0.9` 链 |
| 非范围 | Provider Server、Implicit / Hybrid Flow、加密 ID Token、动态客户端注册、产品账号和会话 |

本文中的“已确认”指当前基线代码、Cargo 元数据或指定 remote snapshot 能直接证明的事实；“建议”和“需决定”不作为既成实现。

## 1. 结论

采用方案 B：新建 L1 crate `aster_forge_oauth`，按领域公开 `oauth2` 和 `oidc`。Discovery、JWKS、JWS/JOSE compact 解析和验证细节是私有模块，只通过受约束的客户端接口暴露，避免调用方拿低层零件绕过完整验证。

依赖方向是：

```text
产品
  ├─ aster_forge_auth::external（流程、一次性 state、账号关联）
  └─ aster_forge_external_auth（Provider Driver、Descriptor、Profile、错误映射）
          │
          └─ aster_forge_oauth（OAuth 2.0 / OIDC 客户端机制）
                 ├─ aster_forge_crypto ──> aws-lc-rs
                 ├─ aster_forge_http（有界出站传输）
                 ├─ aster_forge_utils（时间源等基础能力）
                 └─ logging / serde 等无产品语义依赖
```

`aster_forge_oauth` 不依赖 `aster_forge_external_auth`、`aster_forge_auth`、数据库或产品类型。`aster_forge_external_auth` 继续拥有 Provider 种类、固定端点、配置到 Profile 的映射、邮箱信任语义和产品可见错误。`aster_forge_crypto` 拥有算法、公钥校验和签名验证；协议 crate 不直接依赖 AWS-LC、`rsa`、`p256`、`p384`、`ecdsa` 或 `ed25519-dalek`。

核心安全边界是：

1. 先验证 JWS 签名，再解析和验证受保护 Claims。
2. 只有完整验证流程能构造 `VerifiedIdToken`，它没有公开构造器、`From<JSON>` 或反序列化入口。
3. Provider Profile 只能从 `VerifiedIdToken` 或已验证的 UserInfo 响应提取；Microsoft 的 `tid`、租户和 domain proof 不再从重新解码的 Token 文本提取。
4. 通用 OIDC 的精确 issuer 规则保持不变，Microsoft 的多租户规则是 Microsoft adapter 提供的显式策略，不进入通用校验器。
5. 签名验证不因 Token 来自受 TLS 保护的 Token Endpoint 而省略；这比 OIDC Core 允许的一种优化更严格。

## 2. 已确认的当前实现

### 2.1 Forge 代码映射

| 当前位置 | 已确认职责 | #465 中的处置 |
| --- | --- | --- |
| `crates/aster_forge_external_auth/src/provider/oauth2.rs` | Forge 已有的 Authorization Code、PKCE S256、表单 Token Exchange、UserInfo、JSON/Claim 提取；有 secret 时只走 `client_secret_post`，无 secret 时为 Public Client | 不重写第二套实现。把通用请求构造、认证方式、Token/UserInfo 传输和响应类型提取到 `aster_forge_oauth::oauth2`，补齐 Basic 与显式认证方式选择；Provider 描述、Profile 和错误分类留在 external_auth |
| `crates/aster_forge_external_auth/src/provider/oidc.rs` | Discovery、OIDC Client、PKCE/nonce、Token Exchange 和 ID Token 验证都由 `openidconnect` 执行；Claim 到 Profile 的映射是 Forge 代码；签名、issuer、aud、exp、nonce 等失败目前汇入 `IdTokenRejected` | 用新 OIDC 客户端替换上游流程；通用 Profile 映射移到 external_auth，接收 `VerifiedIdToken`；保留当前 Adapter 对端点和令牌回复的入口 |
| `crates/aster_forge_external_auth/src/provider/microsoft.rs` | 拥有租户别名、Issuer 模板、可信租户、domain-owner proof 和 Microsoft 邮箱恒为 `Unverified` 的语义。当前 `verified_payload` 再从已验签 Token 的序列化文本解码 `tid`、`idp`、`acct`、`xms_edov` | 保留全部 Microsoft 政策；改为只读取 `VerifiedIdToken` 暴露的已验签 Claims。删除“依赖上游 Token `Display` 再解码”的路径 |
| `crates/aster_forge_external_auth/src/provider/google.rs` | Google Driver 通过 `exchange_profile` 复用通用 OIDC 流程，自身处理固定 issuer 和 Google 回复分类 | 继续复用同一个 OIDC 客户端，不新增 Google 专属验签器 |
| `crates/aster_forge_external_auth/src/provider/github.rs`、`qq.rs` | OAuth2 派生 Provider。GitHub 增加 emails；QQ 有 `openid`、`get_user_info` 和旧式查询参数协议 | 共享 OAuth2 的 state/PKCE、授权请求和普通 Token/UserInfo 传输；特殊端点和回复规则留在 Provider。QQ 将 Client Secret 放入查询串与 #465 的通用禁令冲突，见 §12 |
| `provider/endpoint.rs`、`error/provider.rs`、`token_reply_tests.rs` | #462 的状态码、`WWW-Authenticate`、RFC 错误码、内容类型、响应大小和 Provider 特例分类 | 先保留并扩充为迁移前的特征测试。协议层只返回结构化协议失败；external_auth 继续决定 `ProviderFailureClass`，不得把 5xx、429 或传输失败降成凭据拒绝 |
| `provider/driver.rs`、`kind.rs`、`registry.rs`、`flow.rs` | 产品使用的稳定 Driver、Descriptor、Kind/Protocol、Registry、授权开始、Callback、Profile 和错误边界 | 保留这些产品接缝。Kind/Protocol wire 和存储字符串不变；Registry 需要新增显式时钟接线，见 §9 |
| `crates/aster_forge_crypto` | 已有 SHA-256、HMAC、常量时间比较和稳定 `CryptoError`；没有非对称验签公开 API | 新增独立签名 facade 和 `SignatureError`；补 SHA-384 摘要供 `at_hash`；不扩展含 feature 条件变体的 `CryptoError` |
| `crates/aster_forge_http` | 统一出站客户端，构造时禁止自动重定向和重试，提供有界读取 | OAuth/OIDC 全部请求继续使用它；协议 crate 不另建 `reqwest` 客户端 |
| `aster_forge_utils::time::TimeSource`、`ManualClock` | 可注入墙钟和确定性测试源 | OIDC 验证接收这一来源；不依赖 `aster_forge_db::Clock`。具体读取点和 #404 规则见 §9 |
| `aster_forge_validation` | 邮箱、字段和规范化 | Claim 协议校验放协议层；Profile 邮箱和展示字段规范化仍在 external_auth |

现有 OAuth2 Driver 的通用部分确实可以复用，但它现在同时包含 Provider 调用和 Profile 语义。新 crate 的作用是抽走“协议机制”，不是把这段代码复制到另一个地方。

### 2.2 产品调用点

本机没有两个产品的只读工作副本。下面是 2026-12-22 通过 GitHub 只读接口取得的 `master` snapshot；没有运行产品测试，也不能把它们当作已经与 Forge 当前 HEAD 编译通过。

| 产品 snapshot | 调用点和已确认契约 | 对 #465 的约束 |
| --- | --- | --- |
| AsterDrive `f00c511836842570ffe6fd8eeb4c9e707a64d86e`，依赖已发布 `aster_forge_external_auth 0.1.0-alpha.5` | `src/services/auth/external/providers.rs` 构造 `ExternalAuthProviderConfig` 和 options；`developer-docs/zh-CN/design/external-auth.md` 定义 Provider/Profile 行为；`tests/auth/oidc.rs` 覆盖 state 一次性、PKCE/nonce、issuer、audience、subject、固定 Google；`tests/auth/oauth2.rs` 覆盖 post/public 和 redirect URI | Provider Kind/Protocol、默认 scope、固定端点、Google 不允许测试覆盖 issuer、Microsoft 邮箱缺省未验证均不能漂移。Drive 的错误模型落后于当前 Forge，不能证明 #462 当前分类 |
| AsterYggdrasil `5862e94e6ca68b4f282811af69dfd0cf58b49db5`，依赖 Forge git `55805d2eeb0b9b34b5e7c5e1c51f1f4660262847` | `provider_config.rs` 构造配置并设置 `trusted_tenant`；`providers.rs` 列出启用的 Kind；`sign_in.rs` 只消费 `ExternalAuthProfile`；OIDC/Public Provider 测试覆盖 PKCE/nonce、原 redirect URI、失败不建立身份、跨 Provider 不串身份、issuer + subject 稳定 | 产品不接收原始 ID Token，也不需要解析 JWS。协议错误必须在 external_auth 转成当前 `ProviderFailureClass`；Basic 选择不能靠失败重试 |

两个产品都直接写 `ExternalAuthProviderConfig` 字面量，Drive 还构造 `ExternalAuthProviderOptions`。给这些公开结构增加字段是源码破坏，不会因字段可选而自动兼容。本轮不修改两个产品；实施后的产品编译和测试是另行安排的下游验收。

| 产品与路径 | 已确认的调用/断言 | 迁移约束 |
| --- | --- | --- |
| Drive `src/services/auth/external/providers.rs` | 构造 Provider 配置和 Microsoft options；用 `default_registry().contains(...)` 过滤公开 Provider | 保留配置字面量字段、Registry 可见性和 Kind |
| Drive `src/services/auth/external/login.rs` | 只消费 `ExternalAuthProfile`，以 namespace + subject 查/绑账号；GitHub 缺已验证主邮箱按策略拒绝 | 不向产品暴露 Token/JWK；邮箱信任不升级 |
| Drive `developer-docs/zh-CN/design/external-auth.md` | 记录 Kind/Protocol、默认 scope、issuer + subject、Microsoft 租户、OAuth2 code 不可用 Basic 失败后重试 post | 这是产品文档契约；有意收紧必须同步说明 |
| Drive `tests/auth/oidc.rs`、`tests/auth/oauth2.rs` | 覆盖 state 一次性/PKCE/nonce、redirect URI、issuer/aud/subject、固定 Google、post/public、replay | 候选 Forge 上重跑；它们证明既有边界，不是当前 Forge 编译证明 |
| Drive `src/errors.rs` | 仍匹配 alpha.5 的旧错误变体 | 不能用来验证当前 #462；升级 drive 后另做错误映射回归 |
| Ygg `src/services/auth/external/provider_config.rs` | 构造完整配置并设置 `trusted_tenant` | 新时钟/认证策略不能要求向该结构加字段而不迁移 |
| Ygg `src/services/auth/external/providers.rs` | 用 Registry 过滤并在登录入口选 Driver | Provider Kind/Feature 可见性保持 |
| Ygg `src/services/auth/external/sign_in.rs` | Driver 只返回 Profile，交给 Forge 外部登录 kernel | 不取得账号、会话或 state 存储所有权 |
| Ygg `src/errors/convert.rs` | 将 `InvalidInput`、`Provider`、配置/TLS 错误映射到产品错误 | 新协议错误必须在 external_auth 汇入现有结构化 class |
| Ygg `tests/external_auth/{oidc_sign_in,oauth2_sign_in,public_providers,provider_admin_oidc}.rs` | 覆盖 subject 而非邮箱、PKCE/nonce/redirect、失败不登录、跨 Provider 隔离、Public Provider 列表和 `trusted_tenant` | 候选 Forge 上重跑；Product master 当前尚未依赖 Forge HEAD |

### 2.3 Provider 与身份语义

已确认必须保持：

- 身份键仍是原始 `issuer` + `subject`，不以邮箱、显示名或大小写规范化后的值代替；缺失 Claim 不产生默认身份。
- Google 继续使用统一 OIDC 验签和固定生产 issuer。
- Generic OIDC 的 issuer 精确匹配不能因为 Microsoft 放宽。
- Microsoft `common`、`organizations`、`consumers` 和具体租户的接受集合保持独立；`trusted_tenant` 只允许具体租户 ID。`tid`、B2B guest 信息（`idp`、`acct`）和 `xms_edov` 只在全部 ID Token 校验完成后的 Claims 上读取。
- Microsoft 的 `email_verification` 永远为 `Unverified`；Google/Generic OIDC 继续只有在受信 Claim 明确为 `true` 时才为 `Verified`。
- Generic OAuth2、GitHub、QQ 不新增 ID Token 要求。GitHub 已验证主邮箱和 QQ 的两步 openid 规则不变。

## 3. 方案比较与决策

| 方案 | 优点 | 主要问题 | 结论 |
| --- | --- | --- | --- |
| A：继续写在 `aster_forge_external_auth` 私有模块 | 迁移文件少，不改 crate 图 | 协议核心、Provider 配置、Profile、#462 分类和 OIDC 时钟继续耦合；安全审查者必须面对完整 Provider crate；难独立约束公开面；`openidconnect` 类型容易继续泄漏到 Adapter | 不采用 |
| B：一个 `aster_forge_oauth` 协议 crate，下面按领域分模块 | 协议所有权完整；协议引擎不反向依赖 Provider；OAuth2 与 OIDC 共享唯一机制；可独立做规范、模糊和客户端认证测试 | 需要新增 L1 同层依赖、RFC 0001/0002 和 crate 文档；需要一个明确的时钟入口 | **采用** |
| C：拆成 `oauth2` 与 `oidc` 两个协议 crate | 各自依赖面更窄 | OIDC Authorization Code Flow 直接复用了 OAuth2 的授权请求、客户端认证、表单编码、Token Endpoint 和 UserInfo；拆开会再造共享 crate 或复制这些机制。目前没有第三方只稳定复用其中一半的证据 | 不采用 |

`aster_forge_oauth` 是 L1，因为它包含网络协议、Discovery 快照和并发 JWKS 缓存等运行时机制，不是无状态的 L0 密码或编码原语。它没有表，也没有已登记的同层下游依赖。`aster_forge_external_auth → aster_forge_oauth` 是一条新增 L1 同层依赖，必须写入 RFC 0001 和两个 crate 的 Cargo metadata，不能在检查脚本中加例外。

## 4. Crate 所有权与公开面

### 4.1 模块

| Crate/module | 拥有的东西 | 不拥有的东西 |
| --- | --- | --- |
| `aster_forge_oauth::oauth2` | 授权请求、state/nonce 生成、PKCE S256、Basic/Post/Public 认证的请求编码、Authorization Code Exchange、Bearer UserInfo 传输、标准 Token/UserInfo 响应的类型化解析 | Provider Kind、固定端点、品牌名、默认 scope、Profile 字段、产品错误文案 |
| `aster_forge_oauth::oidc` | Discovery 约束、OIDC Client、OIDC Token 响应、ID Token 验证、at_hash、UserInfo subject 约束、不透明 Access/ID Token 和 `VerifiedIdToken` | Microsoft 租户政策、邮箱信任、本地用户、会话、展示字段规范化 |
| `aster_forge_oauth` 私有模块 | JOSE compact 解析、JWS Header/Claim 解析、JWK/JWKS、缓存、并发刷新、有界 HTTP 交换和协议错误 | 公共原始 JWS “只验签”捷径、可绕过的 Verified 构造器 |
| `aster_forge_crypto` 私有签名模块 | 算法白名单、密钥形状、公钥解析、AWS-LC 调用、签名编码和稳定错误 | JOSE Header、OIDC Claims、网络、缓存、时钟 |
| `aster_forge_external_auth` | Provider Driver/Registry、固定 Google/Microsoft 语义、Microsoft issuer 策略、OAuth2 特例、Claim 到 Profile、#462 分类、日志 | OAuth/OIDC 协议状态机、JWKS/Cache、验签 |

只有 `oauth2` 和 `oidc` 是协议 crate 的公开领域模块。Discovery、JWK、JWS 和刷新协调保持私有，先不制造可单独调用却容易漏掉 issuer、key-use 或 Claim 校验的 API。如果后续确有第二个复用方，再以具体调用点设计公开 API。

按 RFC 0004，默认 feature 为空；`oauth2` 只启用通用 OAuth2 能力，`oidc` 启用 OIDC 及其私有共享 OAuth2 机制，两者同时开启不产生第二套实现。只有 OIDC 启用 crypto 的签名和 AWS-LC 依赖，OAuth2-only 不承担这项构建与二进制成本。

### 4.2 建议的类型边界

名称在实现审查时可调整，约束不能弱化：

- `UnverifiedIdToken` 只代表结构正确的 compact JWS。它不提供可直接使用的 Claims；最多提供受长度限制的诊断 Header。它不能转成 Profile。
- `VerifiedIdToken` 只能由同一 crate 完成“受信 issuer 元数据 → JWK 选择 → 签名验证 → 全部必需 Claim 和时间/at_hash 校验”后创建。字段私有；没有 `From<Value>`、反序列化、公开结构字面量或 setter。
- `VerifiedIdToken` 的 `issuer`、`subject` 返回原文；不 trim、不 Unicode 归一化、不转小写、不从邮箱推导。扩展 Claim 通过只读访问器交给 external_auth，Microsoft 不再持有或重新解析 Token 文本。
- Token 响应中的 Access Token 是不透明值，`Debug`/错误不显示内容。`at_hash` 需要同一次 Token 响应中的 Access Token，验证调用不能只看一个孤立 ID Token 就跳过它。
- UserInfo 响应不是第二个身份来源。OIDC 只有在 ID Token 已完成验证后，才允许把 UserInfo 作为 Profile 补充；返回的 `sub` 必须存在且与已验证的 subject 精确相等。

## 5. 验证管线

ID Token 按以下固定顺序处理，失败立即返回结构化错误：

1. 限制整个 Token、Header、Payload 和签名字节的长度；要求恰好三个 ASCII Base64URL 段，拒绝 padding 和非法字符。
2. 只解码 Header，使用有深度和成员限制的 JSON 解析，拒绝重复关键成员。检查 `alg`、`kid`、`typ` 和不允许的 `crit`/JOSE 扩展。
3. 取静态算法白名单、受信 Discovery 声明和 Provider 策略的交集。Discovery 只能缩小集合，不能启用白名单外的算法。
4. 只从这次受信 Discovery 的 `jwks_uri` 选择候选密钥；JOSE Header 的 `jku`、`x5u`、内嵌 `jwk` 不能改密钥来源。
5. 校验 JWK 类型、曲线、长度、`use`、`key_ops`、`alg` 和 `kid`，得到唯一候选。缓存命中或执行受控刷新后，仍必须唯一。
6. 在 `aster_forge_crypto` 构造与“算法 + 公钥”绑定的验证器，对原始 ASCII `header.payload` 字节验证签名。失败时不解码、不信任 Payload。
7. 验签通过后才解码 Payload，严格解析 JSON 和数值日期，再检查 issuer、audience/azp、exp、iat/nbf、nonce 和 Provider issuer 策略。
8. Token 响应提供 Access Token 时，若 `at_hash` 存在就按 JWS `alg` 的固定哈希映射验证，比较解码后的摘要字节；不允许“不支持映射所以跳过”。
9. 全部通过才生成 `VerifiedIdToken`。随后 external_auth 才能读取 Claims、调用 UserInfo 并比较 `sub`、映射 Profile。

错误保留协议层原因，例如不支持算法、算法与密钥不匹配、非法签名编码、签名无效、无唯一 JWK、issuer/audience/nonce/time/at_hash 不匹配、刷新受限。对外 `ExternalAuthError` 仍按现有 `ProviderFailureClass` 汇总；原因可进安全日志字段，不能进 Token/密钥/底层 crypto source。

## 6. 必须执行的协议规则

### 6.1 OAuth 2.0

| 规则 | 规范依据 | 本实现策略 |
| --- | --- | --- |
| Authorization Code | RFC 6749 §4.1 | 只生成 `response_type=code` 请求；一次授权对应一次 callback |
| state 与浏览器/流程绑定 | RFC 6749 §4.1.1、§10.12 | 协议层生成至少 256 bit 随机 state；产品现有流程负责保存、比较和一次性消费，失败发生在调用 Driver 之前 |
| PKCE | RFC 7636 §4.1–4.6 | 固定 S256；32 随机字节生成合法 verifier；只把 challenge 放授权 URL，把 verifier 放 Token 请求；使用 RFC 7636 Appendix B 向量 |
| redirect URI | RFC 6749 §4.1.1、§4.1.3 | Token Exchange 使用启动授权时的同一个值；不由协议层从当前请求重建 |
| 客户端认证 | RFC 6749 §2.3、§2.3.1 | `ClientAuthentication` 显式三态：Basic、Post、Public。一次请求只选一种，不尝试、不回退、不按失败重试 |
| Basic 编码 | RFC 6749 §2.3.1、Appendix B | 先对 UTF-8 的 client ID/secret 做表单编码，再用冒号连接并 Base64；覆盖空格、`+`、`%`、`&`、`=`、`:`、非 ASCII 和空 secret 规则 |
| Secret 位置 | RFC 6749 §2.3.1 | 标准 OAuth2 引擎绝不把 secret 放 URL、错误或 `Debug`；QQ 的既有查询串行为是单独待决兼容项 |
| Token 请求 | RFC 6749 §4.1.3、§5.1 | `grant_type`、code、原 redirect URI、PKCE verifier；成功响应是 HTTP 200 JSON，`access_token` 和 `token_type` 的类型/语义明确检查。为兼容现有 Provider 的 Adapter 可制定更严格或兼容策略，但不得改变 #462 分类 |
| UserInfo | RFC 6750 §2.1、OIDC Core §5.3 | Bearer 只发给受信 UserInfo URL；响应有界；不把 access token 写日志 |

### 6.2 Discovery 与 OIDC

| 规则 | 规范依据 | 本实现策略 |
| --- | --- | --- |
| Discovery 来源 | OIDC Discovery §4.1；RFC 8414 §3、§5 | OIDC Provider 只请求 OIDC Discovery 指定的 `/.well-known/openid-configuration` URL；有 path 的 issuer 按 OIDC Discovery 拼路径。共享 RFC 8414 的元数据类型、issuer 精确比较和验证语义，但不在失败时改试 RFC 8414 的 OAuth Authorization Server Metadata。Generic OAuth2 当前没有 discovery 配置，本 Issue 不暗中增加它 |
| Discovery 必需字段 | OIDC Discovery §4.2 | Code Flow 要求 `issuer`、`authorization_endpoint`、`token_endpoint`、`jwks_uri`、`response_types_supported`、`subject_types_supported`、`id_token_signing_alg_values_supported`；`userinfo_endpoint` 可缺省 |
| Issuer 精确性 | OIDC Discovery §4.3、§5；Core §3.1.3.7 | 通用 OIDC 逐 Unicode code point 精确比较，不去尾斜线、不做 URL 规范化。Microsoft 策略另行处理模板 |
| HTTPS | OIDC Discovery §3、§7.1 | Discovery 的 issuer、授权/Token/UserInfo/JWKS URL 必须符合 HTTPS 要求。测试不能通过生产配置关闭；真实本地测试使用受控 HTTPS，或只经 `test-support` 的显式测试入口 |
| 禁止重定向 | 客户端安全策略，严于一般 HTTP 行为 | 复用 `aster_forge_http` 的“不跟随重定向”不变量；3xx 是失败，不是抓取下一地址 |
| 请求和体限制 | 资源边界 | 沿用当前有界读取；初始建议 Discovery、JWKS、Token、UserInfo 各 1 MiB，JWT 16 KiB、Header 4 KiB。最终常量由安全审查确定并以“恰好等于/多一字节”测试 |
| ID Token 签名 | OIDC Core §3.1.3.7 | 始终验签。即使 Token 来自直连 Token Endpoint，也不采用“只靠 TLS 代替签名”的规范允许项 |
| 静态算法白名单 | OIDC Core §3.1.3.7；JWA | 初始只允许 RS256、PS256、ES256、ES384、EdDSA(Ed25519)。Discovery 声明、JWK `alg` 与 Provider 策略只能继续缩小；永不接受 `none`、HMAC 或未知算法 |
| Header 类型与扩展 | JWS RFC 7515 §4；OIDC Core §3.1.3.7 | `typ` 可缺省；存在时只接受明确等价的 JWT 类型，不接受与 ID Token 冲突的类型。任何未支持的 `crit` 扩展、`b64=false`、`jku`、`x5u` 或内嵌 `jwk` 都拒绝；密钥只能来自受信 `jwks_uri` |
| `iss` | OIDC Core §3.1.3.7 | 与建立 `jwks_uri` 和端点时的受信 issuer 匹配。Token 不能自选 issuer、key set 或端点 |
| `sub` | OIDC Core §2、§3.1.3.7 | 必需字符串，非空、无控制字符、受长度限制，原样保留；不能从 email 派生 |
| `aud`、`azp` | OIDC Core §3.1.3.7 | `aud` 是字符串或字符串数组且包含当前 client ID；额外 audience 默认不授予信任。出现多 audience 时要求 `azp == client_id`；`azp` 存在时总要求等于 client ID，这是比规范的 SHOULD 更严格的本客户端策略 |
| `exp` | OIDC Core §3.1.3.7 | 必需；只在明确的有限 clock skew 内接受，边界相等按拒绝 |
| `iat`、可选 `nbf` | OIDC Core §3.1.3.7；JWT RFC 7519 §4.1.6 | `iat` 必需且不能在未来；同时限制过旧 Token，建议默认最多 24 小时。`nbf` 存在时一并校验。策略按 Provider 只能收紧 |
| `nonce` | OIDC Core §3.1.3.7 | 授权请求发了 nonce，Token 必须带完全相同的字符串；缺失或不匹配都拒绝 |
| `at_hash` | OIDC Core §3.1.3.6、§3.1.3.8 | Code Flow 不要求发 `at_hash`，缺省可接受；存在就必须验证。RS256/PS256/ES256 用 SHA-256，ES384 用 SHA-384；取摘要左半部并用常量时间比较解码字节。EdDSA 目前没有本设计接受的 at_hash 映射，出现即拒绝 |
| UserInfo `sub` | OIDC Core §5.3.2 | 使用 UserInfo 时必须存在且与已验证 ID Token 的 subject 精确一致；不能覆盖身份 |
| 加密与响应类型 | OIDC Core §1、§3 | 只接受 JWS compact 的 ID Token 和 `code` 流程；拒绝 JWE、Implicit、Hybrid 及未知响应类型 |

时间校验采用精确整数或有小数 NumericDate 的有界十进制转换，不用浮点估算。Clock Skew 推荐默认 60 秒，只作为命名配置值出现；不同 Provider 可以收紧，不能无界放宽。

## 7. Discovery、JWKS 与轮换

每次授权开始、callback 和 Provider 测试都从显式注入的 HTTP client 获取并约束 Discovery；不把跨流程的 Discovery 长期缓存作为默认行为。OIDC 的 well-known 路径按 OIDC Discovery 生成，RFC 8414 的路径插入规则用于共享元数据校验的理解，不拿来做隐式 fallback。Generic OAuth2 的 Discovery 是独立能力，不在 #465 中增加。

JWKS 可在同一 Provider runtime 内跨 callback 缓存，但 cache key 至少包含 provider 标识、受信 issuer、`jwks_uri` 和 client 配置作用域。Discovery 的 `jwks_uri` 改变时旧条目不能继续服务新 URI。

Discovery 和普通 JWKS 获取失败直接返回分类错误，不递归发现、不自动重试其他地址。唯一的额外获取是本节对未知 `kid` 定义的一次受控 JWKS 刷新。

JWKS 规则：

- 解析整个有限文档，根对象、`keys`、成员类型和资源上限明确；重复关键成员、过大 RSA 分量、非法 Base64URL、对称 `oct`/`k`、私钥分量或不在曲线上的点都拒绝。
- `kty` 必须与算法匹配。RSA 只接受受支持位数范围，初始建议 2048–8192 bit；P-256/P-384 的 `x`/`y` 长度固定；Ed25519 只接受 `crv=Ed25519`，不接受 Ed448。
- `use` 存在时必须是 `sig`。`key_ops` 存在时必须明确支持 `verify`，建议只接受唯一的验证用途，不能同时描述签名或加密用途。二者同时出现时必须一致。
- JWK `alg` 存在时必须与 Token Header 的算法完全相等；缺省时只能由 `kty` 和曲线映射到唯一兼容算法。RSA 相同公钥可以分别构造 RS256/PS256 verifier，不能因一个匹配就尝试另一个。
- 有 `kid` 时要求精确匹配。无 `kid` 时，在所有 `use`/`key_ops`/`alg`/`kty`/曲线筛选后必须只剩一把候选；多把即拒绝，不取第一把。
- 未知 `kid` 最多触发一次刷新。并发请求按同一 cache key 合并等待这一次刷新；刷新后重新选择，仍无唯一密钥就拒绝。
- 使用每个 key 的刷新间隔限制未知 `kid` 引发的刷新风暴。建议缓存默认 1 小时，响应 `max-age` 只能在 60 秒到 24 小时之间缩短或延长，`no-store`/`no-cache` 不缓存；建议强制刷新冷却 30 秒。数值需人工签收。
- 缓存过期且刷新失败时，不把旧密钥当新密钥继续接受；没有 stale-if-error。未过期的已知密钥不需要刷新。刷新失败、限流或并发生成都不能退化为盲目重试。
- Cache 有最大条目和总字节数；它是 Provider runtime 的所有权，不是全局静态注册表。刷新用带有代际号的并发协调，旧刷新结果不能覆盖更新代际。

JWKS 正文、密钥数和单密钥字段都设有上限，防止解析器或 RSA 验证成为无界 CPU/内存入口。

## 8. 密码学边界

`aster_forge_crypto` 新增私有 `signature` 模块和独立 `SignatureError`。建议公开：

- `SignatureAlgorithm`：`RS256`、`PS256`、`ES256`、`ES384`、`EdDSA`；解析只接受规范 JOSE 名称。
- 受校验的公钥输入：RSA `n`/`e`、P-256/P-384 定宽 `x`/`y`、Ed25519 32 字节公钥。
- `SignatureVerifier`：构造时绑定算法和公钥，之后接受原始签名输入和签名字节并返回成功或固定错误。内部可持有 AWS-LC 已解析公钥，但 AWS-LC 类型不进入公开签名。
- 错误至少区分 `UnsupportedAlgorithm`、`AlgorithmKeyMismatch`、`InvalidPublicKey`、`InvalidSignatureEncoding`、`InvalidSignature`。底层 AWS-LC 错误不实现为对外 `source()`，也不出现在日志或 Display。

AWS-LC 1.20 已存在于当前锁文件中，可行的原语映射为：

| JOSE | AWS-LC 原语 | 固定参数 |
| --- | --- | --- |
| RS256 | `RSA_PKCS1_2048_8192_SHA256` | RFC 8017 PKCS#1 v1.5 |
| PS256 | `RSA_PSS_2048_8192_SHA256` | MGF1-SHA-256、32 字节盐；不开放任意 PSS 参数 |
| ES256 | `ECDSA_P256_SHA256_FIXED` | P-256、32 字节 r 加 32 字节 s 的 JOSE 定宽签名，不接受 DER |
| ES384 | `ECDSA_P384_SHA384_FIXED` | P-384、48 字节 r 加 48 字节 s 的 JOSE 定宽签名 |
| EdDSA | `ED25519` | 只接受 Ed25519，不接受 Ed448/Ed25519ph |

这只证明当前锁文件中的公开 API 可以实现该 facade，尚未实施或做运行时互操作验证。最终算法集合和 RSA 下限由安全审查签收。

`aster_forge_crypto` 是唯一可依赖 AWS-LC 的 Forge crate；这项依赖不是 rustls provider 选择。即使产品把 HTTP/db 配成 `native-tls`，OIDC 验签仍使用 AWS-LC；`aster_forge_tls` 不新增验签 API，crypto 也不依赖 `aster_forge_tls`。这会要求能构建 AWS-LC 的原生工具链并增加二进制体积，OAuth2-only、GitHub、QQ 不启用该 feature。

PKCE、`at_hash` 和比较仍走 crypto：已有 SHA-256 可提供原始摘要，需要补 SHA-384；Access Token 摘要与期望值比较的是解码后的字节，使用 crypto 的常量时间比较。协议 crate 不依赖 `sha2`、`hmac`、`subtle` 或 AWS-LC。

state、nonce 和 PKCE verifier 的随机性也应有单一 crypto 入口，建议新增只返回系统 CSPRNG 字节的窄 API，由协议层做 Base64URL 编码。新 crate 不直接依赖 `rand`。测试用的动态签名密钥只能放在 crypto 明确的 `test-support` API 后，生产验证 API 不提供签名能力；优先冻结跨实现产生的固定向量，减少测试对私钥工具的依赖。

## 9. 时钟与确定性

Claims 使用可注入墙钟。协议验证器在唯一构造函数接收产品启动时创建的 `Arc<dyn aster_forge_utils::time::TimeSource>`，与 `aster_forge_db::clock::Clock` 共用同一个来源；`ManualClock` 用于过期、未来签发、边界相等、偏差、回拨和重启测试。

协议 crate 不依赖 `aster_forge_db`，也不自行创建 `SystemClock`。为了不把 `TimeSource::now()` 散落到每个校验规则，只设一个私有读取点：读取并验证一次墙钟，再把显式 Unix 时间传给纯 Claim 校验函数。这需要把该点登记为 #404 的第六处受审查读取；理由与现有允许项相同：验证前没有数据库锁，协议 crate 不应为了一个时钟依赖整个数据库 crate。实施前必须更新根 `AGENTS.md`、#404 的记录和相关文档。

JWKS 缓存 TTL 是耗时测量，使用单调计时器而不是墙钟；测试用暂停的 Tokio 时间。墙钟回拨不能延长 TTL，Token 校验则按注入墙钟的当前值执行，并受有限偏差约束。

当前 `ExternalAuthProviderDriver` 与 `ExternalAuthProviderRegistry::new()` 没有时钟输入。推荐新增带 `TimeSource` 的 registry/runtime 构造路径，让内置 OIDC Driver 持有同一个共享时钟；产品在启动处接线一次。旧的默认路径不能让 OIDC 暗中创建系统时钟；它可以保留给不依赖时间的 Provider，或对 OIDC 返回结构化 `ClockRequired`。哪种源码兼容取舍需人工决定，见 §12。

## 10. Client Authentication 与错误边界

协议引擎接收显式的 `ClientAuthentication`，不在请求失败后猜测或重试另一种。已有 Generic OAuth2 Driver 的已确认行为是“有秘密用 post，无秘密是 public”；迁移前后的特征测试必须固定这一行为。OIDC 当前由 `openidconnect` 执行的认证选择也要先用真实发出的请求测试固定，再决定兼容默认；不能从产品没有配置字段推断其当前请求方式。

为了让 Generic OAuth2 / OIDC 能显式选择 Basic，同时不向两个产品直接构造的 `ExternalAuthProviderConfig` 加字段，建议在新 runtime 或独立请求策略类型中传入认证方式。它包装现有配置，不改变现有 Driver/Profile 值类型。未显式配置时沿用各 Provider 的已特征化默认；Discovery 只能在明确策略允许时选择 advertised method，不能失败回退。

协议错误先形成结构化类别，再由 external_auth 映射到当前 `ProviderFailure`：

- 传输未完成、超时、明确 5xx、429（没有已知拒绝码）仍是 `Unavailable`。
- Provider 明确拒绝、无效 ID Token 仍按既有语义映射，不能显示成用户密码错误。
- Discovery/JWKS/配置/不支持的算法等是 `Invalid` 或 `Misconfigured`，保留安全诊断类别。
- `ExternalAuthError` 的现有变体、`ProviderFailureClass` 和产品只按 `class()` 映射的契约不变。协议细节不替代这一个公共分类。

## 11. Provider 迁移

### Generic OIDC 与 Google

通用 OIDC 改用新客户端；授权 URL、默认 scope、issuer/endpoints 约束和测试结果字段保持。Google 继续传固定 issuer 和 Google 回复规则给同一个客户端。任何 Google 专属验签函数都是错误设计。

### Microsoft

Microsoft Adapter 向通用 Discovery 和 Token 验证传入一个受信的 issuer policy，负责：

- 构造并验证 `common`、`organizations`、`consumers` 和具体租户的 Discovery URL；
- 接受 Discovery 文档中的 Microsoft 模板，但对具体租户 Token 执行对应集合的精确检查；
- 从 `VerifiedIdToken` 的 issuer/tid 推导租户，只从已验签扩展 Claim 读取 `idp`、`acct`、`xms_edov`；
- 强制 Microsoft 邮箱未验证、实现 `trusted_tenant` 和现有错误分类。

通用 OIDC 校验器只调用“精确匹配”策略。Microsoft 策略不能通过一个全局布尔值、Discovery 任意 issuer 或未验证 Payload 扩展通用规则。

### GitHub 与 QQ

GitHub/QQ 继续作为 OAuth2 派生 Driver。GitHub 的 emails 和 QQ 的 openid/UserInfo 是 Provider 语义。QQ 当前把 `client_secret` 加到 Token URL 查询串；#465 又要求标准客户端 Secret 绝不出现在 URL。这两个要求冲突，必须由维护者决定是迁移到 Provider 支持的请求形式并在真实 QQ 环境验证，还是记录一个不允许进入通用引擎的 Provider 例外。计划不得默默保留通用引擎中的 URL secret 路径，也不得未经互操作验证就改变 QQ 登录。

## 12. 需要人工决定的事项

| 事项 | 建议默认 | 为什么不能由实现者默默决定 |
| --- | --- | --- |
| 方案 B 与 L1 同层依赖 | 接受 `external_auth → aster_forge_oauth` | 改变 RFC 0001、依赖图和发布 crate 数 |
| 算法集合与密钥下限 | 五种算法；RSA 2048–8192；EdDSA 仅 Ed25519 | 决定互操作面和密码学审查范围 |
| 时钟接线 | 新 runtime 注入共享 `TimeSource`；为 OIDC 增加 #404 的单一读取点 | 会新增公开构造路径并修订“恰好五处”规则；无时钟 OIDC 不能安全运行 |
| 审计失败时的兼容入口 | 旧 OIDC 入口 fail closed，产品迁移到带时钟入口 | “保留 API”无法同时保证源码不变、确定性验证和不偷建系统时钟 |
| Client Authentication 选择 | 新请求策略显式选择；旧默认先特征化再保持 | 两个产品当前没有该字段，新增配置字段会破坏字面量；失败重试被规范和安全策略禁止 |
| 严格 audience 策略 | 多 audience 缺少或错误 `azp` 即拒绝 | 比 OIDC 的 SHOULD 检查更严格，可能拒绝少数现有 Provider |
| HTTPS 与测试例外 | 生产只接受 HTTPS；HTTP 只给测试入口 | 会改变本地明文 Keycloak 配置，但规范要求 Discovery/JWKS 使用 HTTPS |
| 时间与缓存数值 | skew 60 秒、iat 最大龄 24 小时、JWKS 1 小时、强制刷新冷却 30 秒、各类体上限 | 是安全与可用性的产品边界，应作为审查过的常量 |
| QQ 查询串 Secret | 优先验证并迁移到不含 URL Secret 的官方形式；否则明确单列例外 | 当前行为与 #465 的无条件禁令冲突 |
| EdDSA + `at_hash` | 出现即拒绝，直到规范映射有定论 | 不能把内部 SHA-512 直接当作 OIDC 的哈希算法映射 |
| OIDF 范围与账号 | Code Flow/Basic RP；精确 suite 版本在 Gate A 结束前钉住 | 规范测试计划、注册方式和外部可用性决定证据范围 |
| 独立安全审查人 | 合并前指定非实现者 | 这是不可由自动化或实现者自审替代的签收条件 |

## 13. 基线证据

### 13.1 依赖数量

基线为 `8bcb0e958cf8535ca7f4e5a8a2dc1e00335100eb`，目标为其 Windows 主机 `x86_64-pc-windows-msvc`，MSRV 是根 `Cargo.toml` 的 Rust 1.95.0。统计包含根包，使用：

```powershell
$lines = & cargo tree -p aster_forge_external_auth `
  --no-default-features --features $feature -e normal `
  --prefix none --format '{p}'
$ids = $lines |
  ForEach-Object { ($_ -replace ' \(\*\)$', '' -replace ' \(proc-macro\)$', '') } |
  Sort-Object -Unique
$ids.Count
```

这是按完整 package identity 去重的唯一包数，不是终端行数。

| `--no-default-features --features` | 唯一 normal 包 |
| --- | ---: |
| 无 | 89 |
| `oauth2` | 121 |
| `oidc` | 188 |
| `oauth2,oidc` | 189 |
| `default` | 189 |
| `google` | 188 |
| `microsoft` | 188 |
| `github` | 121 |
| `qq` | 121 |

Issue #465 创建时的 123/192 是旧基线；当前 HEAD 应使用上表。

### 13.2 反向依赖和版本

下列边均出现在目标 normal feature 图中，不是 build 依赖，也不是 dev 依赖：

```text
aster_forge_external_auth (--features oidc)
└─ openidconnect 4.1.0
   ├─ oauth2 5.0.0
   ├─ rsa 0.9.10
   │  └─ num-bigint-dig 0.8.6
   ├─ p256 0.14.0 ──> ecdsa 0.17.1
   ├─ p384 0.14.0 ──> ecdsa 0.17.1
   └─ ed25519-dalek 3.0.0

rand 0.8.8
├─ oauth2 5.0.0
├─ openidconnect 4.1.0
└─ num-bigint-dig 0.8.6 ──> rsa 0.9.10
```

`openidconnect` 是 `aster_forge_external_auth` 的直接 optional normal 依赖；Forge 自己的 OAuth2 Driver 不引入上游 `oauth2`。目标图同时使用 `rand 0.10.5`；`Cargo.lock` 还有 `rand 0.9.5`，但它不在这个目标图中。`Cargo.lock` 同时有 `rsa 0.9.10` 与 `rsa 0.10.0`；后者经 `aster_forge_db → sqlx → sqlx-mysql` 进入，是另一条链。

`deny.toml` 的 `RUSTSEC-2023-0071` 例外明确对应 `openidconnect → rsa 0.9.10`，清理后可重新审计删除；不能同时删掉无关的 SQLx/`rsa 0.10` 或 chrono 告警例外。

这些数字是“改动前”。最终 PR 必须在最终 commit 上重跑同一脚本并给出前后对照；本轮没有声称依赖已经减少。

## 14. RFC 0001–0004 影响

| 文档 | 必须同步的变化 |
| --- | --- |
| RFC 0001 | L1 表新增无表 `aster_forge_oauth`；记录其节点依赖；`external_auth` 依赖列表增加 `oauth?` 并登记 `same-layer-deps = ["aster_forge_oauth"]`；保留密码学原语只能由 crypto 直接依赖的规则，并把 AWS-LC 纳入检查；分层脚本不得加 `EXCEPTIONS` |
| RFC 0002 | 新 crate 声明默认/单 feature/组合的测试计划，解析正确性和签名失败的测试集，fuzz 构建脚本，规范向量及可选的 conformance/interop 脚本；新 test target 不能落入 `UNCOVERED`；`external_auth` 与新 crypto feature 的隔离消费测试同步 |
| RFC 0003 | 写明 AWS-LC 作为独立非对称库只由 crypto 直接依赖，不由 `aster_forge_tls` 重新导出，也不改变 rustls/native-tls 选择；OIDC 在 native-tls 产品中仍用 AWS-LC |
| RFC 0004 | 新 crate 是多领域形态：只有 `oauth2`、`oidc` 是公开模块，根不 re-export 其项；私有模块由父模块选择公开面；无 `mod.rs`、无 `#[path]`；测试支持只在 `testing`/`test-support` |

同时需要更新 crate 文档、中英文页面、README、crate AGENTS、`docs/src/lib/crates.ts`、CHANGELOG 和依赖检查脚本。实现完成后才能标记这些变化完成。

## 15. 实现后依赖复算

2026-12-22 在同一 `x86_64-pc-windows-msvc` 主机、同一 `cargo tree -e normal --prefix none --format '{p}'` 去重口径下复算，包含根包：

| Features | 改动前唯一包 | 改动后唯一包 |
| --- | ---: | ---: |
| 无 | 89 | 89 |
| `oauth2` | 121 | 122 |
| `oidc` | 188 | 125 |
| `oauth2,oidc` | 189 | 125 |
| 默认 | 189 | 125 |
| `google` | 188 | 125 |
| `microsoft` | 188 | 125 |
| `github` | 121 | 122 |
| `qq` | 121 | 122 |

默认目标图从 189 个唯一包降到 125 个，净减少 64 个；`Cargo.lock` 不再含 `openidconnect`、上游 `oauth2` 或 `rsa 0.9`。工作区仍经 `sqlx-mysql` 使用 `rsa 0.10.0`，未误删。`deny.toml` 中只针对 `rsa 0.9` 的 `RUSTSEC-2023-0071` 临时例外已删除，无关的 chrono 告警保留。

## 16. 实施选择与仍待证据的项目

本轮实施据此固定以下默认值：算法为 RS256、PS256、ES256、ES384、EdDSA（仅 Ed25519），RSA 密钥 2048–8192 位；skew 为 60 秒、`iat` 最大龄 24 小时、JWKS TTL 1 小时、未知 `kid` 强制刷新冷却 30 秒；通用 OIDC 使用逐字节 issuer 与严格 `azp`，Discovery/JWKS 仅允许 HTTPS 或 loopback HTTP；EdDSA 携带 `at_hash` 时拒绝。

为保持现有产品源码兼容，`ExternalAuthProviderRegistry::new()` 与内置 Driver 的无参构造继续使用进程 `SystemClock`，同时新增 `new_with_time_source` 与 `with_runtime` 显式注入路径。这与 §12 中“旧入口 fail closed”的建议不同：选择兼容旧产品调用，而不是强制迁移；新路径和 OIDC 协议层不再各自创建时钟。该项应由独立安全审查复核。

QQ 的旧式查询串 `client_secret` 没有被通用 OAuth2 引擎复制，也没有在缺少真实 QQ 互操作验证时静默改写；它仍是合并前的人工决定。规范向量、mutation、OIDF、真实 Keycloak/Google/Entra 互操作及独立安全审查不能由代码存在代替，缺少环境或未执行的项目必须继续保持未完成。

独立复查后的遗留 Medium 是 DNS 解析型私网 SSRF：协议层现在拒绝字面回环、私网、link-local、CGNAT 与 IPv4-mapped IPv6 Endpoint，但客户端注入的 `HttpClient` 拥有 DNS 解析与连接策略，协议层无法在解析后锁定地址。完全封堵需要产品出站层做解析后校验和地址固定，或显式配置受信私网 Endpoint；上线前必须接受或补齐该边界。
