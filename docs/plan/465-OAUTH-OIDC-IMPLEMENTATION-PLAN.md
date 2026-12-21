# #465 OAuth 2.0 / OpenID Connect 实施计划

| 字段 | 值 |
| --- | --- |
| 状态 | 用户已授权实施；按 Gate 执行，未验证项保持未勾选 |
| 基线 | `8bcb0e958cf8535ca7f4e5a8a2dc1e00335100eb` |
| 架构依据 | `docs/design/465-OAUTH-OIDC-ARCHITECTURE.md` |
| 实施约束 | Rust 2024，MSRV 1.95.0；不得手写密码算法；不得加分层/测试检查例外 |
| 完成条件 | 功能和负向测试通过、依赖清理、规范/模糊/互操作证据齐全，且非实现者完成安全审查 |

本计划不把“代码已生成”“能在 Google 登录”或“mutation 工具运行过”视为完成。每个 Gate 都要求对应 commit SHA 上的可复验证据。

## 1. 目标与不变项

最终由 Forge 执行 OAuth 2.0 和 OpenID Connect Authorization Code Flow 客户端，删除 `openidconnect`、它带入的 `oauth2 5` 和 `rsa 0.9` 链；非对称验签只经 `aster_forge_external_auth → aster_forge_oauth → aster_forge_crypto → aws-lc-rs`。

下列行为是不变项：

- `ExternalAuthProviderDriver`、Registry、配置、start/callback/profile/test-result 的产品接缝和 Provider Kind/Protocol wire 值。
- Google、Microsoft、Generic OIDC、Generic OAuth2、GitHub、QQ 的默认 scopes、固定端点和 Profile 语义。
- issuer + subject 是身份；邮箱不是身份替代；Microsoft 邮件永不因此变成已验证。
- #462 的结果分类：超时、5xx、429 与服务商明确拒绝、配置错误、非法回复不能混为一类。
- state 保存、一次性消费、浏览器绑定和 callback 路由仍归产品/`aster_forge_auth::external`；协议 crate 不取得用户账号或会话所有权。

不做：Provider Server、Implicit/Hybrid Flow、JWE/加密 ID Token、动态注册、刷新 Token 流程、产品自动关联政策。

## 2. 开工前必须签收

Gate A 结束前由维护者确认架构文档 §12，至少包括：

1. `aster_forge_oauth` 采用方案 B、属于 L1、公开模块只有 `oauth2` 与 `oidc`。
2. 初始算法为 RS256、PS256、ES256、ES384、EdDSA(Ed25519)；RSA 位数范围和拒绝规则固定。
3. OIDC 验签永远执行，不以 TLS 直连代替；Discovery/JWKS 端点生产要求 HTTPS。
4. 注入同一 `TimeSource` 的公开接线、旧无时钟 OIDC 入口的失败方式，以及 #404 第六个单一读取点的记录方式。
5. Client Authentication 的显式选择入口不破坏两个产品直接构造的配置结构；旧 Provider 默认先由特征测试固定。
6. audience/azp、clock skew、iat 最大龄、at_hash 与 EdDSA 的处理。
7. JWKS 缓存、强制刷新冷却、大小的初始常量。
8. QQ 查询串 Secret 冲突的处理。
9. OIDF 的准确计划/Profile/suite 版本、运行归属和外部凭据管理。
10. 非实现者的独立安全审查人及 Blocker/High 的关闭负责人。

没有这些决定时只能实现与产品策略无关的 crypto 原语和测试工具，不切换内置 Provider。

## 3. 工作分解与依赖

### M0：基线和设计，当前轮

产物：

- 本计划与架构文档。
- 当前 HEAD、feature 依赖计数、反向依赖、锁文件版本和 `deny.toml` 例外归属。
- Forge 文件映射、两个产品 remote snapshot 的调用点映射。

验收：

- 文档明确区分已确认事实、建议、假设和需人工决定项。
- 没有生产代码、Cargo feature、锁文件、产品代码、提交或 PR 改动。

### M1：先固定旧行为，再建立 crypto facade

先加的测试不改行为：

- 固定当前 Generic OAuth2 的 post/public 请求、特殊字符编码缺口、PKCE 向量、redirect URI、UserInfo 响应类型。
- 对当前 OIDC 实际发送的认证方式、Discovery/JWKS URL、Token 回复和现有 Profile 输出做特征测试，尤其不能凭 `openidconnect` 的类型默认猜 Basic/Post。
- 固定 #462 的 HTTP 状态、`WWW-Authenticate`、RFC 错误码、内容类型和响应大小分类。
- 固定 Microsoft 的租户集合、issuer 模板、tenant/domain proof、邮箱未验证以及 `trusted_tenant` 负向测试。

随后在 `aster_forge_crypto`：

- 新 `signature` feature、独立 `SignatureError`、五种算法与公钥形状校验。
- AWS-LC 只在 crypto 私有模块后；构造算法绑定的 `SignatureVerifier`，验证器可跨线程共享。
- RS256/PS256/ES256/ES384/EdDSA 的跨实现固定向量和全部错配负向测试。
- SHA-384 digest 与供 state/nonce/PKCE 使用的 CSPRNG 字节入口；协议 crate 不直接依赖哈希、随机数或密码库。
- 仅 `test-support` 可提供测试签名夹具；生产 facade 不签发 Token。
- OAuth2-only 隔离构建不启用 `signature` 或 AWS-LC。

退出条件：

- 所有合法向量通过；篡改消息/签名、DER ECDSA、错误盐长、错误曲线、离曲线点、`none`、HMAC、Ed448、Ed25519ph 等全部被结构化拒绝。
- crypto 的错误不携带 AWS-LC source；`Debug`/日志不泄漏原始数据。
- 现有 crypto feature 的 API 和持久化向量不变。

### M2：OAuth 2.0 通用协议引擎

以当前 `provider/oauth2.rs` 的实现为起点提取，不重新设计另一套请求格式：

- Authorization Request：`response_type=code`、scope、redirect URI、state、PKCE S256。
- 显式 `ClientAuthentication::{ClientSecretBasic, ClientSecretPost, PublicClient}`；每次只发一种，不重试。
- RFC 6749 §2.3.1 的两步表单编码和 Basic 编码；Secret 不进 URL、错误和日志。
- 标准 Authorization Code Token 请求与类型化响应；有界 HTTP、超时、内容类型、状态和 RFC 错误。
- Bearer UserInfo 请求和响应大小/类型校验。
- 回调必须提供原 redirect URI、PKCE verifier 和 OIDC nonce（适用时）；缺失是存储/调用参数错误，不进入不完整认证。

退出条件：

- RFC 7636 Appendix B 向量、Basic 特殊字符矩阵和三种认证方式测试通过。
- 两类响应失败（网络/5xx/429 与明确拒绝）在协议层保持不同类别，映射后仍符合 #462。
- Token/请求的 `Debug` 和错误显示无秘密。

### M3：Discovery、JWKS 与并发刷新

- 严格 Discovery 模型、必需字段、Issuer 精确策略接口、HTTPS/URL 和 no-redirect 约束。OIDC well-known URL 按 OIDC Discovery 生成；复用 RFC 8414 的元数据语义，但失败时不能改试 RFC 8414 端点，也不为 Generic OAuth2 新增 Discovery。
- Generic 策略是精确 issuer；Microsoft 策略由 external_auth 提供，不在协议 crate 中写租户集合。
- 严格 JWK/JWKS 解析、大小/数量限制、use/key_ops/alg/kty/曲线筛选、kid/唯一候选规则。
- Provider runtime 所有的有界缓存；单调 TTL；单次强制刷新、singleflight、刷新冷却、代际保护、失败关闭。
- Discovery `jwks_uri` 变化使旧缓存失效；无全局静态缓存。

退出条件：

- 无 kid 多候选、错误 kid、错误 use/key_ops/alg、离曲线点、超大 RSA、重复 JSON 成员、超大正文全部拒绝。
- 合法轮换在旧+新密钥共存、未知 kid、并发刷新和只允许一次刷新下通过。
- 刷新失败不继续接受过期集合；随机 kid 不能触发无界刷新。
- 微软模板 issuer 通过 Microsoft 策略，通用 OIDC 的同一输入仍失败。

### M4：类型化 ID Token 验证

- 私有紧凑 JWS/JOSE 解析；严格 Header、静态算法交集和受信密钥来源。
- 先验证原始 `header.payload` 签名，再解码 Payload。
- `UnverifiedIdToken` 与只能内部构造的 `VerifiedIdToken`；Claim 原文访问器供 Adapter 使用。
- iss、sub、aud/azp、exp、iat/nbf、nonce、at_hash 和有限 clock skew；唯一注入时钟读取点。
- at_hash 在 Token 响应语义中验证；孤立 Token 带 at_hash 且无同次 Access Token 时拒绝。
- UserInfo 必须在 ID Token 验证后获取，`sub` 必须精确一致；只能补充 Profile，不能改身份。
- 禁止 JWE、JWS JSON Serialization、未识别 `crit`、`jku`/`x5u`/内嵌 `jwk` 改变密钥来源。

退出条件：

- `VerifiedIdToken` 没有公开构造或反序列化路径；用 compile-fail 文档测试证明。
- 每条 Claim/签名/时间规则至少一个独立负向测试，错误原因可区分。
- ManualClock 覆盖过期、未生效、未来签发、边界相等、允许/超出 skew、时钟回拨和非法时钟值。
- 改 Payload、签名、非目标算法、Access Token、at_hash、subject 都拒绝。

### M5：Provider 迁移与兼容

顺序：

1. Generic OAuth2 改用新通用认证和 Token/UserInfo 机制；保留手工端点、Profile Claim 映射和当前默认。
2. Generic OIDC 改用新客户端；Profile 映射只接收 `VerifiedIdToken`。
3. Google 切到同一个 OIDC 客户端，只保留固定 issuer 和回复规则。
4. Microsoft 接入参数化 issuer 策略；从 `VerifiedIdToken` 读 `tid`、`idp`、`acct`、`xms_edov`，删除序列化再解码。
5. GitHub 共享 OAuth2 机制并保留 emails；QQ 保留 openid 特例，其 Secret 位置按 Gate A 的决定处理。

每一步保留 `ExternalAuthProviderConfig`、Driver、Registry、Profile 值类型和错误 class。新增时钟/认证策略入口采用独立类型或新构造路径；不得给两个产品直接构造的结构体偷加字段。

退出条件：

- 现有 Provider Descriptor、kind/protocol 字符串、默认 scopes、Public Provider 可见性不变。
- Google 无第二验签器；Microsoft 无未验证 payload 读取；其他 Provider 不获得 OIDC 要求。
- 旧/新实现的请求、Profile、错误分类特征测试逐项一致；有意收紧项逐条在兼容说明列出。
- `openidconnect` 类型只存在于迁移前的测试/旧路径，切换后生产和新测试都不依赖它。

### M6：证据体系

- 每条安全规则建立负向测试与 mutation 对应关系并实际运行 mutation。
- 为六个解析边界建立持续维护的 fuzz targets，接入 RFC 0002。
- 冻结规范向量；接入 OIDF RP Conformance Suite。
- 完成 Keycloak、Google、Microsoft Entra ID 三家的真实互操作。

退出条件见 §5–§7。缺环境或凭据时写 `NOT RUN` 和原因，不能生成 PASS。

### M7：依赖清理、文档和发布兼容

只有 M5 全部切换、M6 关键证据通过后才删除：

- `openidconnect`、它带入的 `oauth2 5`、`rsa 0.9` 及其不再使用的纯 Rust 链。
- `deny.toml` 中只服务该链的 `RUSTSEC-2023-0071` 例外。

保留：

- SQLx MySQL 的 `rsa 0.10` 和无关 chrono 告警处置。
- `aster_forge_http` 传输边界和编译期 TLS 后端选择。
- 不引入 `ring`、其他 TLS backend 或第二个加密 provider。

同步中英文 crate 文档、README、AGENTS、RFC 0001–0004、crate 注册表、CHANGELOG 和 Adoption Cost。最终 PR body 给出最终 commit 上的依赖计数、公共 API 计数和产品升级影响。

### M8：独立安全审查和合并

安全审查输入至少包括：

- 最终 diff 和 commit SHA。
- 威胁边界、所有人工决定的实际取值。
- 签名/时钟/JWKS/Claim/Provider 映射的测试与 mutation 报告。
- fuzz 持续时间/语料限制、OIDF 结果、三家 Provider 互操作结果。
- 尚未运行的项及风险。

Blocker 和 High 必须修复并复验；审查报告记录在 issue/PR 可追溯位置。实现者自审、测试绿灯或一次 Google 登录都不能替代该 Gate。

## 4. 任务依赖图

```text
M0 设计签收
 ├─> M1 crypto facade ──┐
 └─> 旧行为特征测试 ───────┤
                          v
                      M2 OAuth2 核心
                          │
                          ├─> M3 Discovery/JWKS
                          │        │
                          └────────┴─> M4 Verified ID Token
                                           │
                                           v
                                       M5 Provider 迁移
                                      /       \
                              Fuzz/Mutation   OIDF/互操作
                                      \       /
                                       v     v
                               M7 依赖清理和文档
                                           │
                                           v
                                   M8 独立安全审查
```

Fuzz target 在相应 Parser 的 API 稳定后立即加入，不等到最后补；OIDF harness 在 M4 后接入。Crypto 与旧行为特征测试可并行，但生产代码不能并行实现两套最终路径。

## 5. 测试与变异矩阵

### 5.1 协议与负向测试

| 安全规则 | 必须拒绝的独立负向输入 | 必须能捕获的 mutant |
| --- | --- | --- |
| JWS 签名 | 改一位签名、改 Payload、换一把同类型公钥 | 跳过验证、验证错误签名字节、只验 Header |
| 算法与密钥绑定 | `none`、HS256、未知 alg、RS256 配 PS256 verifier、EC 配 RSA、错误曲线、DER ECDSA | 关闭白名单、忽略 kty/curve、算法失败后尝试另一算法 |
| JOSE Header | 重复/冲突 `alg`/`kid`/`typ`、错误 typ、非法 Base64URL、padding、未知 `crit`、`b64=false`、外部 `jku`/嵌入 `jwk` | 使用最后重复值、忽略 typ、按 URL 取 key、忽略 `crit` |
| Issuer | 错误 issuer、尾斜线差异、大小写/归一化差异、通用 OIDC 接受 Microsoft 模板 | 删除 issuer 比较、规范化后再比、全局放宽模板 |
| 身份 Claim | 缺 `sub`、非字符串、超长、控制字符；缺失或错误类型 `email_verified` | 从 email 补 subject、默认 Verified、trim/改写 subject |
| Audience/azp | 不含 client ID、多 audience 无/错 azp、单 audience 错 azp、非字符串元素 | 只比较第一项、忽略 azp、接受任意额外 audience |
| 时间 | `exp == now`、已过期、未来 `iat`、过旧 `iat`、超 skew、错误类型/溢出数字 | 删除 exp/iat/nbf、边界改成允许、浮点下溢、无界 skew |
| Nonce | 缺失、错误、类型错误、与另一次流程互换 | 删除 nonce 比较、只判断存在 |
| at_hash | 替换 Access Token、替换 ID Token、截断/追加字节、错误哈希族、非法 Base64URL、EdDSA 带 at_hash | 不比摘要、比较编码字符串、总用 SHA-256、不支持时跳过 |
| JWKS 选择 | 无 kid 多候选、错 kid、重复候选、错 use/key_ops/alg、错误 kty | 取第一把、忽略 use/key_ops/alg、kid 不匹配仍尝试 |
| JWKS 轮换 | 未知 kid 不刷新、刷新后仍无、两次强制刷新、并发重复拉取、刷新失败使用旧过期 key | 删除刷新上限、允许 stale、去掉 singleflight/冷却 |
| UserInfo | 无 `sub`、错误 `sub`、错误 Token、非 JSON/超限 | 删除 subject 比较、用 UserInfo subject 覆盖 identity |
| OAuth2 Client Auth | Basic/Post 混用、错误 method、缺 secret、Public 发 secret、特殊字符错误编码 | 同时加 header 和 body、失败重试另一方式、只对 ASCII 编码 |
| Redirect/PKCE | 改 redirect URI、缺 verifier、verifier 进授权 URL、`plain` challenge | 重建 redirect URI、关闭 S256、接受缺失 verifier |
| 微软身份 | 未验签 payload 有 tid/domain proof、guest 伪装成员、可信租户不匹配、邮件声明 true | 从未验签 JSON 取值、忽略 idp/acct、放宽 trusted_tenant、保留 Verified email |
| #462 恢复分类 | 5xx、429、超时、无有效 Code 的 200、明确 invalid_grant、内容类型错误 | 把 5xx 归 Refused、不检查状态/类型、把错误字符串当分类 |

Mutation 使用固定的工具、版本、目标模块和排除理由，实际报告每个 mutant 的 killed/survived/timeout/unviable 状态。存活 mutant 要么补能区分行为的测试，要么记录等价性证明；不能只粘贴工具摘要。

### 5.2 Fuzz targets

新 crate 沿用仓库现有独立 fuzz workspace 模式，在 RFC 0002 中用 `script` 测试集登记构建；不把 fuzz 伪装成普通单元测试。

| Target | 入口 | 断言和边界 |
| --- | --- | --- |
| Compact JWT/JWS | Token 全流程结构解析 | 无 panic/OOM；段数、ASCII、Base64URL、长度；无效输入不能生成 Verified |
| JOSE Header | Header 解码和字段解析 | 重复成员、嵌套、类型、长度、未知关键扩展 |
| JWKS | 整份 JWK Set 解析和缓存模型 | 根类型、keys 数量、总字节、重复成员、空/畸形集合 |
| JWK Key | 单键到 crypto 公钥构造 | n/e 位数、x/y 曲线点、Ed25519 长度、私钥/对称字段、错类型 |
| Discovery | 元数据解析与 URL/issuer 校验 | 必需字段、URL、类型、重复成员、深层嵌套、总字节 |
| Token Response | OAuth2/OIDC Token 回复解析 | 状态/内容类型边界、字段类型、JSON 嵌套/重复、超大 Body、秘密不进错误 |

语料含每种算法的小型合法 Token、规范错误向量和生成的畸形输入。Fuzz 断言恶意输入不成功；仅“没崩溃”不足以证明验证安全。

### 5.3 规范向量与 OIDF

- RFC 7636 Appendix B 的 S256 值。
- RFC 7515/7518 的 JWS 签名例子与经独立实现生成的 RS256、PS256、ES256、ES384、EdDSA 固定签名向量；测试中不放生产私钥。
- RFC 6750 Bearer 与 RFC 6749 client authentication 编码向量。
- OIDC Core 的 audience/azp、at_hash 左半摘要、过期/nonce 边界。
- 在 Gate A 固定 OIDF suite commit/image digest、计划标识和 Basic RP/Code Flow 配置；分别覆盖 confidential Basic/Post 与 public PKCE，记录每项结果、未通过/未运行项和重复运行命令。

OIDF 是协议一致性证据，不替代内部负向/mutation，也不替代真实 Provider 的账户和 Claim 行为。

## 6. 真实 Provider 互操作

测试只使用环境变量或测试专用配置，源码不写真实凭据；日志只记步骤、分类和 Host，不记 Token、Secret、完整响应或邮箱。

| Provider | 环境与覆盖 | 通过条件 |
| --- | --- | --- |
| Keycloak | 受控 HTTPS 容器/独立脚本；可控制 JWKS 轮换和撤销；真实浏览器 Authorization Code + PKCE | Discovery、授权、Token、验签、JWKS 缓存/轮换、UserInfo、issuer+subject、拒绝路径均通过 |
| Google | 非生产 OAuth client 与测试用户，显式环境变量 | 固定 issuer、Discovery、Code+PKCE、Token、RS256 验签、UserInfo、subject/Profile |
| Microsoft Entra ID | 测试租户及应用；覆盖具体租户与多租户 alias 的代表集合 | Discovery 模板、issuer 策略、Code+PKCE、验签、tid/domain proof（按配置能力）、未验证邮箱、错误分类 |

Google 和 Entra 的交互登录即使只能人工触发，也要保存最终 commit、配置摘要、结果和失败详情；未提供环境时报告 `NOT RUN`。Keycloak 与模拟轮换适合自动回归，但可控模拟不能替代一次真实 Provider 验证。

## 7. 文件级修改清单

这是预计边界；文件在实现时按 RFC 0004 的 `x.rs` + `x/` 布局落位，不把大模块或全部测试塞进单一文件。

### 新 crate

| 路径 | 责任 |
| --- | --- |
| `crates/aster_forge_oauth/Cargo.toml` | L1 metadata、`oauth2`/`oidc`/测试 feature、RFC 0002 集合、无 TLS feature |
| `crates/aster_forge_oauth/README.md`、`AGENTS.md` | 所有权、支持范围、安全边界、验证命令 |
| `crates/aster_forge_oauth/src/lib.rs`、`error.rs` | 仅 crate 公共边界；只暴露 `oauth2`、`oidc` |
| `src/oauth2.rs`、`src/oauth2/{request,client_auth,token,userinfo,tests}.rs` | 共享 OAuth2 机制及三种认证 |
| `src/oidc.rs`、`src/oidc/{client,token,claims,validation,at_hash,userinfo,tests}.rs` | OIDC 无构造器泄漏的类型化验证 |
| `src/discovery.rs/`、`src/jwks.rs/`、`src/jose.rs/` | 私有严格解析、策略和验证；不提供绕过 API |
| `src/cache.rs`、`src/clock.rs` | 有界 JWKS 状态、刷新协调、单一时间读取 |
| `src/testing.rs` | `test-support` 模拟传输、固定时钟和测试夹具；不进入生产公开面 |
| `tests/`、`fuzz/` | 规范、互操作适配、compile-fail、fuzz corpus/targets |

### 现有代码和构建

| 路径 | 修改 |
| --- | --- |
| `Cargo.toml`、`Cargo.lock` | workspace 成员/依赖、最终移除旧依赖；保留 SQLx `rsa 0.10` |
| `crates/aster_forge_crypto/Cargo.toml`、`src/lib.rs` | 独立 `signature`/系统随机能力、SHA-384；不改变 `CryptoError` 稳定性 |
| `crates/aster_forge_crypto/src/signature*`、`src/digest/sha384*`、`testing*`、`tests/` | facade、错误、固定向量、负向和测试签名夹具 |
| `crates/aster_forge_external_auth/Cargo.toml`、`src/provider/{oauth2,oidc,google,microsoft,github,qq}.rs` | 改为调用协议引擎；保留描述符、端点、Profile、微软策略 |
| `provider/{driver,registry}.rs` | 若 Gate A 接受，增加共享 TimeSource/请求策略入口；不改 Driver/Profile 产品值 |
| `provider/endpoint.rs`、`error/provider.rs`、`token_reply_tests.rs` | 保留并调整 #462 映射；协议错误不改变产品 class |
| `provider/microsoft/tests.rs`、`provider/oidc/profile_tests.rs`、各 Provider reply tests | 兼容特征、Verified 类型边界、微软负向测试 |
| `deny.toml` | 只移除旧 `rsa 0.9` 告警例外，不碰无关项 |
| `scripts/ci/check-crate-layers.py`、`scripts/test-http-crypto-features.py`、crate test metadata | 把 AWS-LC 纳入密码原语限制和隔离构建；不加 `EXCEPTIONS`/`UNCOVERED` |

### 文档

- `docs/src/content/docs/rfcs/0001-crate-layers-and-domain-owned-tables.md` 到 `0004-public-paths-and-module-layout.md`。
- `docs/src/content/docs/crates/aster_forge_oauth.md`、`aster_forge_external_auth.md`、`aster_forge_crypto.md` 及对应英文页。
- 根 `README.md`、相关 crate README/AGENTS、`docs/src/lib/crates.ts`、`CHANGELOG.md`。
- 安全审查报告和执行证据放在 issue/PR 或仓库约定的审查记录位置；本计划不预造结果。

不修改 `aster_forge_auth` 的表、产品账号关联政策或产品仓库的生产代码。产品升级验证是候选 Forge 发布后的独立步骤。

## 8. 分阶段验收

### Gate A：设计签收

- 架构和本计划经人工审阅，§12 决定有记录。
- RFC 0001/0002/0003/0004 影响、产品映射和依赖基线可复验。
- 安全规则、规范章节、测试和 mutation 对应表完整。

### Gate B：协议实现

- Code+PKCE、state/nonce、Basic/Post/Public、Discovery、JWKS/Rotation、类型化物证、UserInfo subject、Microsoft 策略和 #462 分类全部实现。
- 未验签 Token 在类型和 API 上都不能成为 Profile。
- 没有第二套 OAuth2 驱动或 Google/Microsoft 专属验签器。

### Gate C：测试证据

- 单元、全部负向、规范向量、ManualClock 边界、错误分类和产品特征测试通过。
- Mutation 表有最终报告；存活 mutant 有处置。
- 六个 fuzz targets 纳入测试计划，有持续运行和有意义的断言。
- OIDF 和 Keycloak/Google/Entra 结果对应最终候选 commit；缺项没有记成 PASS。

### Gate D：工程质量

在最终 commit 上执行并记录：

- `cargo fmt --all -- --check`。
- 受影响 crate 的 stable/MSRV Clippy `-D warnings`、Rustdoc `-D warnings`。
- `uv run scripts/ci/crate-test-plan.py --run aster_forge_oauth` 的全部声明集合，以及 crypto/external_auth 的受影响集合。
- 默认、无默认、`oauth2`、`oidc`、两 feature、每个 Provider feature、all features 的构建/测试；隔离 consumer 证明 feature 没有靠 workspace 合并偷带。
- 分层、测试计划、TLS 选择、公开路径、日志依赖、test-only code 和 TODO marker 检查。
- `cargo deny check`，确认 `openidconnect`、上游 `oauth2`、`rsa 0.9` 不再出现，SQLx `rsa 0.10` 保留。
- 文档站 `bun run docs:build`；公共 API 计数和 Adoption Cost。

命令失败时记录原因并修复，不以“与本次无关”跳过影响本改动的失败；真正无关的既有失败单独列出。

### Gate E：安全与合并

- 独立安全审查完成，所有 Blocker 和 High 关闭。
- 报告对应最终 commit SHA；后续任何影响验证逻辑的修改重新触发受影响审查。
- CHANGELOG、迁移/破坏性说明和最终依赖前后表完成。
- 没有这些证据时不签收 #465、不合并、不把完成框勾上。

## 9. 风险登记

| 风险 | 等级 | 触发点 | 缓解与证据 |
| --- | --- | --- | --- |
| ECDSA DER/定宽、PSS 盐长或算法绑定错误 | 高 | crypto facade | 跨实现向量、错误格式负向、固定参数、独立审查 |
| 先解析/使用 Claim 再验签，或 Verified 可外部构造 | 高 | Token 类型/API | 验签先于 Payload、私有构造、compile-fail、mutation |
| 通用 issuer 被 Microsoft 模板放宽 | 高 | Discovery/Token 策略 | 精确默认策略、Microsoft adapter 策略、跨 Provider 负向 |
| 未验证 `tid`/domain proof 或邮箱升级 | 高 | Microsoft Profile | 只从 Verified Claims 读；未验证邮件恒拒绝；删除再解码路径 |
| ECDSA/时钟边界和回拨导致错误接受 | 高 | Claims、ManualClock | 显式 now、skew 上限、边界/回拨测试、一次读取点 |
| 5xx/传输失败被误判为凭据拒绝 | 高 | 错误映射 | 保留 #462 矩阵，协议原因只映射到现有 class |
| JWKS 缓存陈旧、刷新风暴或错误密钥 | 高 | 轮换/并发 | 有界缓存、singleflight、冷却、代际、失败关闭、并发测试 |
| Basic 编码错误或失败后重试另一认证 | 高 | Client Auth | 特殊字符向量、单方法断言、无重试 |
| QQ Secret 位置与“不进 URL”冲突 | 高 | QQ 兼容 | Gate A 决定；真实环境验证迁移，不能私自留通用例外 |
| 时钟入口破坏 #404 或不兼容公开构造 | 中 | Registry wiring | 新显式入口、旧 OIDC fail closed、更新规则和产品迁移 |
| 公开配置加字段破坏两个产品 | 高 | external_auth API | 新包装/请求策略，特征测试，候选版本产品编译 |
| AWS-LC 使 native-TLS 构建也需其工具链/体积增加 | 中 | crypto/OIDC features | 只由 OIDC 启用、隔离 feature 构建、文档说明 |
| 解析器 CPU/内存 DoS | 中 | JSON/大 RSA/JWKS | 各层大小/计数上限、验签前限长、fuzz 超时/OOM 断言 |
| 旧测试签名依赖被删库后无法动态造 mock | 中 | 测试迁移 | 先冻结固定向量和 crypto 测试签名夹具再删依赖 |
| OIDF/真实 Provider 环境或凭据不可用 | 中 | Gate C | 尽早固定 suite/环境；可重复脚本；`NOT RUN` 透明记录 |
| 误删 SQLx 的 `rsa 0.10` 或放宽其他 deny 例外 | 中 | 依赖清理 | 反向树核对、按 advisory/advisory 版本逐一处理 |
| 为过检查新增 EXCEPTIONS/UNCOVERED | 高 | CI | 明令禁止，评审以 diff 检查这些表只缩不增 |

## 10. 建议的可审查交付顺序

不为凑提交数拆分；每个 PR 保持可编译、可测试、可回退：

1. 本架构与计划。
2. crypto 签名/摘要/随机 facade 和固定向量，不接 Provider。
3. `aster_forge_oauth` OAuth2 机制、Client Auth 和特征测试。
4. OIDC Discovery/JWKS/缓存与轮换。
5. 类型化 ID Token、Claims/at_hash/UserInfo 和其 fuzz/mutation。
6. external_auth Provider 迁移；每个 Provider 的可观察行为有对照。
7. 依赖移除、公开文档/迁移说明与最终依赖报告；此前并发准备 OIDF 和真实 Provider 证据。

独立安全审查在所有可能改变验证行为的提交稳定后进行；审查后的验证逻辑变更不能沿用旧签名。

## 11. 本轮核对

本轮已经完成：文档阅读、当前 Forge 只读代码调查、依赖树唯一计数、两个产品 remote snapshot 的只读调用点调查、官方协议条款核对。本轮没有修改生产代码、Cargo 文件或产品代码，没有运行实现测试、mutation、fuzz、OIDF 或真实 Provider 互操作，也没有独立安全审查。以上 Gate 均未因写完计划而通过。
