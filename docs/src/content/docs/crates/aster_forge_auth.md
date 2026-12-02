---
title: "aster_forge_auth"
---

> API 参考：[docs.rs/aster_forge_auth](https://docs.rs/aster_forge_auth)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

本 crate 拥有产品无关的本地网页会话机制：严格 JWT 签发/验证、Subject/SessionId/RefreshJti/SessionVersion 类型、refresh 状态决策、有界实例协调和事务感知的存储 port。

可选 `login-backoff` feature 另外提供按「提交的标识符 + 客户端来源」计数的登录失败退避（见下文）。

账号、租户、权限、MFA/step-up、数据库实体/migration、事务、Cookie/CSRF、会话与 token 缓存、审计和最终 HTTP 错误由产品拥有。它不是 OAuth/OIDC Authorization Server，也不属于上游认证客户端 `external_auth` 或加密原语 `crypto`。

## 适用场景

- Drive 的整数账号与 Gate 的 UUID 账号共用 token/refresh 机制，使用独立签名配置和命名空间。
- 保留服务端会话、账号 generation 和单次 refresh CAS；不为省一次数据库查询放宽撤销或权限承诺。
- 同进程竞争与跨实例竞争使用同一套拒绝/提交契约。

## Cargo 与 Features

```toml
[dependencies]
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge" }

# 或在另一种产品配置中选择 RustCrypto（必须关闭默认 AWS-LC）
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false, features = ["rust-crypto"] }
```

上面两项是互斥的配置示例，只保留一项。后端 feature 必须恰好开启一个；都不开或同时开启 `aws-lc-rs` / `rust-crypto` 会由 `compile_error!` 拒绝，包括多个依赖合并 Forge features 的情况。默认 feature 是 `aws-lc-rs`，不能对 auth 使用 `--all-features`。workspace 根的 `jsonwebtoken` 关闭默认 features，不再强制后端，也不启用当前 HMAC API 不需要的 PEM/ASN.1 功能。

| Cargo 后端 | HS256 | HS384 | HS512 | 非对称算法 |
| --- | --- | --- | --- | --- |
| `aws-lc-rs`（默认） | 支持 | 支持 | 支持 | Forge 未暴露 |
| `rust-crypto` | 支持 | 支持 | 支持 | Forge 未暴露 |

可选 `password` feature 提供实例级 `PasswordHashRuntime`：同步密码学原语仍在 crypto，blocking 执行和 semaphore 成本控制由 auth 提供；产品选择并发上限、凭据来源和错误映射。取消请求不会提前释放仍在执行的 blocking job 额度。

`verify_password` 是等待语义，账号敏感验证的默认选择：已知账号与未知标识符的虚拟验证（dummy burn）共用同一排队行为，响应时间不泄露账号是否存在。`try_verify_password` 在池满时立即返回 `Busy`，只适用于响应时间不泄露账号信息的固定凭据检查（例如 metrics Basic auth 共享密码）；把它用于登录或 dummy burn 路径会让攻击者用并发请求制造饱和并凭响应时间探测账号存在性（AsterYggdrasil PR #14 的实际教训）。

可选 `login-backoff` feature 引入 `aster_forge_cache`（产品自己选择 memory/Redis 后端）、`aster_forge_crypto/sha256` 和 `tracing`，不用的产品不会拉入这些依赖；它不依赖 HTTP 框架或 `aster_forge_middleware`。

默认内核不引入 HTTP 框架、SeaORM、Redis、OpenAPI 或产品实体。JWT 签发/验签由 `jsonwebtoken` 完成。RustCrypto 的上游 feature 也会引入 RSA/EC/EdDSA 依赖，但 Forge 当前只暴露三种 HMAC，不支持把 HMAC key 当非对称密钥使用。RustCrypto JWT 依赖路径没有 AWS-LC，不代表产品其他 TLS/HTTP 依赖没有 AWS-LC；纯 Rust 不等于默认更安全，AWS-LC feature 也不等于 FIPS 合规。

**Cargo 后端和产品 token 算法是两个独立选择。** `JwtPolicy::new` 默认 HS256；产品在组合入口用 `with_algorithm` 显式选择唯一算法，Forge 不读取 token header 来选择 policy，不提供逐算法 Cargo feature：

```rust
let policy = JwtPolicy::new("aster-gate", "aster-gate-web", 900, 604_800)?
    .with_algorithm(JwtAlgorithm::Hs512);
let key = JwtKey::hmac(product_hs512_key_bytes)?; // 独立高熵且至少 64 字节
```

HS256/384/512 的 HMAC key 至少分别为 32/48/64 字节；`JwtAlgorithm::minimum_key_bytes()` 是公开的 `const fn`，产品可在加载最终配置后复用它做启动校验。长度检查不等于熵检查。`JwtKey::hmac` 对不足 32 字节的输入返回 `AuthError::KeyTooShort`；签发/验证时若不满足所选算法的长度下限，也返回同一错误，而其他非法 policy 仍返回 `InvalidPolicy`。错误不包含密钥内容，具体配置字段、实际/期望字节数和最终 HTTP 映射由产品补充。产品加载高熵签名 key，负责轮换和用途隔离，不复用 AEAD master key。相同算法、key 和 claims 在两个后端生成相同 token；只切换后端无需重新登录，也不会放宽算法/旧 key 的接受范围。JWT 内容是签名而非加密，不应放入秘密。

## 启动初始化

产品组合入口必须在启动 worker、签发/验证 JWT 或直接调用 `jsonwebtoken` 之前，调用一次 `initialize_jwt_crypto_provider()?`。现有 Drive 接入保留默认 AWS-LC，但升级时也要补上这次显式初始化；不可在请求路径或每次构建 signer 时调用。

上游 provider 是进程级且不可替换，没有 signer/verifier 实例隔离。Forge 根据唯一编译 feature 显式安装对应 provider；其他依赖直接启用第二个 `jsonwebtoken` 后端时，Forge features 仍满足二选一，显式初始化仍然确定选择 Forge 配置的实现，不依赖上游自动选择。

- 未完成 Forge 初始化：签发/验证返回 `AuthError::CryptoProviderNotInitialized`，不会进入上游 provider 自动选择路径。
- Forge 已成功初始化后再次调用：返回 `CryptoProviderAlreadyInstalled`，已有 JWT 操作仍可用。
- 其他依赖先显式安装或通过 JWT 调用触发自动初始化：Forge 初始化返回 `CryptoProviderAlreadyInstalled`，不覆盖、不接受现存 provider，Forge JWT 保持不可用。产品应在启动时失败。
- 并发初始化只允许一名调用者成功。产品必须在单一组合入口初始化并完成后再提供服务，不能把初始化竞态当选择机制。

上游未提供公开 provider 查询接口，无法可靠区分“其他依赖装了相同后端”和其他冲突，因此统一拒绝。本轮不支持自定义 provider。

## 最小接入

```rust
use aster_forge_auth::{AuthTokenType, JwtKey, JwtPolicy, JwtSigner, JwtVerifier,
    Restriction, SessionId, SessionVersion, Subject};

fn example(signing_key_bytes: &[u8]) -> aster_forge_auth::Result<()> {
    aster_forge_auth::initialize_jwt_crypto_provider()?; // 产品启动入口，只执行一次
    let key = JwtKey::hmac(signing_key_bytes)?;
    let policy = JwtPolicy::new("aster-drive", "aster-drive-web", 900, 604_800)?;
    let signer = JwtSigner::with_system_clock(key.clone(), policy.clone());
    let verifier = JwtVerifier::with_system_clock(key, policy);
    let pair = signer.issue(Subject::new("42")?, SessionId::new("session-1")?,
        SessionVersion::new(1), Restriction::None)?;
    let verified = verifier.verify(&pair.access_token, AuthTokenType::Access)?;
    assert_eq!(verified.claims().sub.as_str(), "42");
    // 产品先提交会话创建，再发送 pair；鉴权还需要当前账号状态和有效授权。
    Ok(())
}
```

同样的 rustdoc 示例会执行 doctest。完整可编译的签发、认证、refresh、撤销和关闭 fixture 位于 `crates/aster_forge_auth/examples/session_flow.rs`：

```bash
cargo run -p aster_forge_auth --example session_flow
```

JWT 必需 `sub/sid/session_version/token_type/restriction/iat/exp/iss/aud`；refresh 还必需非空 JTI，access 不允许携带 JTI。`nbf` 可选。验证要求明确的预期 token 用途，算法、issuer 和 audience 不可由客户端 header 选择；不提供禁用 namespace/session 校验的兼容开关。默认最大 token 16 KiB，在解析 header 前检查。时间和 ID 来源可注入，时间转换/溢出和标识符约束均显式检查。

## 运行时资源

产品初始化一个 `RefreshCoordinator`，与 HTTP 实例一起持有，所有 request-scoped service 使用它的 clone；TTL 热更新可重新构建 signer/verifier，但不能每次重建锁表。默认请求预算 1024，包含执行中和等待同 JTI 的请求；超限立即拒绝。正常返回、store 错误、等待取消和 future drop 都释放 permit 和 JTI entry。

`close()` 停止接纳新请求并唤醒等待者。产品在 HTTP drain 后关闭 writer；已经进入 store 的事务允许完成。显式取消只在等待和进入 persistence 前生效，避免把已提交结果错误描述成未执行。如果调用方直接丢弃 future，store 必须保证未提交事务 rollback-on-drop；提交后响应丢失的旧 refresh 仍然不能再成功。

## Store 与事务契约

`RefreshSessionStore::Error` 是产品原始错误，通过 `RefreshError::Store(error)` 原样返回。两个 port 分工如下：

| Port | 产品执行内容 | 返回条件 |
| --- | --- | --- |
| `rotate_refresh` | 同事务检查账号、version、restriction、sid、撤销和 session 到期；调用 `classify_refresh`；执行 CAS 或重放撤销及必要审计 | 提交后才能返回 `Rotated` / `Rejected` |
| `resolve_conflict` | CAS 失败后新建 writer 事务，重读赢家的提交状态，重新校验并分类；必要时同事务撤销与审计 | 只返回拒绝，不能第二次旋转或发送输家的候选 token |

鉴权拒绝与基础设施失败是两回事。`Ok(Rejected(ReuseDetected))` 意味着必要安全动作已经提交，HTTP 401 不能把撤销回滚；DB、audit、CAS 或 commit 失败是 `Err`，没有可用新 token，也不能宣称撤销成功。提交后的缓存/通知失败与事务失败分开处理；权限检查不能被旧缓存回填恢复。

`current_refresh_valid_until` 保存验证时的 `exp + leeway`，使用宽整数防止溢出。产品取得数据库锁后必须从可信时钟更新请求的 `now` 再分类；数据库锁等待不能延长凭据有效期。Drive 使用取得账号锁后的时间，已有过期凭据不得触发旋转或重放撤销。

`RefreshPolicy::Strict` 是默认。产品可以显式选择 `SameClientWithin { seconds }`：只有同账号、同 sid、活跃且未过期 session 的立即前一枚 JTI，在非负时间窗口内、非空 UA 匹配且 IP 不冲突，才分类为 stale。stale 始终拒绝且没有新 token；窗口不是宽限授权。UA/IP 可伪造，只是产品接受风险后的拒绝分类信号。更旧的 replay 根据签名 sid 定位活跃 session 后仍分类 reuse；跨账号/会话、缺失和撤销状态不触发别的账号撤销。

## 授权与错误边界

`VerifiedToken` 只证明 JWT 验证通过，不能证明账号仍活跃或权限仍有效。产品仍须校验当前账号状态、generation、登录 restriction，以及敏感操作的实时权限/MFA。

单会话立即撤销要求 `sid + 权威 session 状态检查`；只携带 sid 不足以兑现承诺。Drive 当前明确保留单会话撤销后的短期 access 到期窗口，同时账号级 generation/禁用/权限检查读取 writer，不依赖可能迟到的缓存。Gate 接入时必须保留其立即撤销和高危实时权限要求。

`AuthError` 只描述机制失败，产品选择状态码、文案和审计 action。provider 初始化错误是启动配置失败，不能映射成用户凭据失效或在请求里重试初始化。token、key 和 JTI 不出现在 Debug/Display。产品审计使用稳定 session/actor 标识，不能记录 refresh 凭据或 JTI。

## 登录失败退避（`login-backoff`）

`LoginBackoff` 是产品登录入口（Web 登录、Yggdrasil `authenticate`、WebDAV Basic Auth）显式调用的三步原语，不是中间件：

```rust
use aster_forge_auth::{LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy};

// 启动时构建一次，clone 后共享；rate limiting 关闭时用 LoginBackoff::disabled()。
let backoff = LoginBackoff::new(cache, "auth:login-failure", LoginBackoffPolicy::default());

// 请求里：来源必须与 IP 限流器同一套可信代理解析。
let source = aster_forge_middleware::actix::client_ip::real_ip_from_headers(
    req.headers(), peer_ip, &trusted_proxies);
// 标识符先解析成 LoginIdentifier（含 @ 为邮箱，否则按产品的 UsernamePolicy 解析为用户名）。
let identifier = LoginIdentifier::parse(&input, &UsernamePolicy::ASCII_4_TO_16)?;
let key = LoginBackoffKey::new(&identifier, source);
if let LoginBackoffDecision::Backoff { retry_after_seconds } = backoff.check(&key).await {
    return product_429(retry_after_seconds); // 状态码、Retry-After、错误码由产品决定
}
// 未知标识符与密码错误：backoff.record_failure(&key).await
// 密码正确（在账号禁用/待激活/封禁等策略检查之前）：backoff.record_success(&key).await
```

**语义（AsterYggdrasil #96、#117 决定）**

- 桶 = 标识符的规范键 + 来源。`LoginBackoffKey::new` 只接受解析后的 `aster_forge_validation::login::LoginIdentifier`（#157）：用户名不区分大小写，`Alice`、` alice `、`ALICE` 是同一个桶；邮箱用 `normalize_email` 的结果。原始字符串进不了桶，产品查找账号与退避使用同一个规范键，二者不会漂移；`check`、`record_failure`、`record_success` 三步使用同一个 key。`LoginBackoffKey::account_wide(&BackoffAccount)` 是不分来源的账号级桶（`BackoffAccount::new(account_id)`，不是登录标识符），用于 MFA 等第二因素的尝试预算，不与任何按来源的桶共享状态。IPv4 用完整地址；IPv4-mapped IPv6（`::ffff:a.b.c.d`）按 IPv4 处理；其他 IPv6 按 /64 归组（`login_backoff_source`）。缓存键是二者的 SHA-256，明文标识符和地址不进入缓存。
- 默认策略：15 分钟窗口内第 3 次失败起退避 2s，之后每次失败翻倍（4/8/16/32），上限 60s。`LoginBackoffPolicy::new(threshold, window, initial, max)` 可调，非法组合返回 `AuthError::InvalidPolicy`；窗口和最大延迟不超过 `MAX_LOGIN_BACKOFF_SECONDS`（30 天），保证作为缓存 TTL 时任何后端都能表示，不会因溢出立即过期而让退避静默失效。
- **计数窗口**：失败按注入 `Clock` 的窗口长度 epoch（`now / window`）计数，在自己所在的 epoch 和下一个 epoch 内有效，即 1 到 2 个窗口：持续失败的来源跨窗口保持上限，两个窗口内不再失败的来源从零开始。
- `check` 报告退避时产品不得再记录这次尝试：被拦截的尝试不计数，也不延长退避。恰好到截止时间的尝试放行；`retry_after_seconds` 至少为 1，且不超过策略最大延迟（即使截止时间由时钟偏快的实例写入）。
- 什么算失败由产品决定：未知标识符必须与密码错误同样记录，否则退避会暴露账号是否存在；密码正确就 `record_success`，即使随后账号策略拒绝登录，账号主人也不会被推入退避。用户名与邮箱是不同的桶，原语不合并标识符（合并会泄露邮箱与用户名的对应关系）。
- `record_success` 只清除这个标识符 + 来源的桶，同一标识符的其他来源保持不变：它们不会延迟账号主人所在的来源，而清除它们等于在主人每次登录时给攻击者重置预算。

**保证**：单个来源对单个标识符被逐步放慢；任何来源都无法把账号主人从其他来源锁在外面。从大量来源对同一标识符的喷洒只按来源受限，由产品的密码哈希成本（Argon2）、验证码、令牌桶和 passkey 兜底。

**存储与并发**：状态经 `aster_forge_cache` 存放，Redis 下多实例共享。每个桶至多 4 个 key、通常 3 个：每个存活 epoch 一个计数器（`CacheBackend::increment` 原子加一，TTL 为两个窗口，只在创建时设置），加一个保存退避截止时间的 key（TTL 为退避时长）。`check` 只读截止时间这一个 key。`record_failure` 做一次 increment、读取前一和下一 epoch 的计数器（下一 epoch 让时钟偏慢的实例或跨边界回拨的时钟也能数到“未来”写入的失败），触发退避时再写一次截止时间。并发失败全部被精确计数（每次 increment 看到不同的值）。截止时间是普通写入：同一来源的并发失败竞争时，留下的是最后写入的那个（可能是较短的退避），但计数是精确的，下一次失败按正确的级别继续升级；这类竞争需要多个尝试都在任何一个被记录前通过 `check`，是检查与记录分离的固有竞争，由产品的令牌桶和 IP 限流兜底。`record_success` 一次 `delete_many` 删除三个计数器和截止时间。策略校验把阈值限制在 `MAX_LOGIN_BACKOFF_THRESHOLD`（16）以内、上限相对初始延迟最多翻倍 `MAX_LOGIN_BACKOFF_DOUBLINGS`（16）次、窗口和最大延迟不超过 30 天。

**关闭**：`LoginBackoff::disabled()` 永远放行且不写缓存；不存储数据的 no-op 缓存同样永远放行。时钟早于 Unix epoch 时放行并记录 `tracing::warn!`。

**失败与取消（fail open）**：缓存后端把读失败报告为未命中、写失败静默丢弃，因此缓存故障时 `check` 放行、`record_failure` 可能少计；需要在故障期间仍有节流的产品应在前面保留 IP 限流等兜底。`record_failure` 先计数再写退避：future 在两步之间被丢弃时，这次失败已计数但退避未写，下一次失败会计入它并写入更长的退避。缓存无法计数（increment 返回 `None`，例如计数 key 被写入了非计数值）时放行并记录 `tracing::warn!`。`check` 无副作用，`check` 与 `record_failure` 的这些边界只会少计、不会多计。`record_success` 尽力而为：它用一次非原子的 `delete_many` 删除，失败或取消后桶可能未清除、部分清除或已清除；残留的失败仍会计数，账号主人之后输错密码可能比完整重置后更早进入退避。

## 本地密码验证入口（`credentials`）

`CredentialVerifier::verify` 是所有本地密码路径（Web 登录、Yggdrasil `authenticate`、WebDAV Basic Auth、external-auth 按密码绑定）的唯一入口（#152），顺序由 API 决定，产品写不出错误的顺序：

```rust
use aster_forge_auth::{CredentialAttempt, CredentialOutcome, CredentialVerifier, LoginBackoff};

// 启动时：复用产品的 PasswordHashRuntime 与 LoginBackoff（关闭限流时用 LoginBackoff::disabled()）。
let verifier = CredentialVerifier::new(password_hash_runtime, backoff, UsernamePolicy::ASCII_4_TO_16).await?;

// 请求里：
let attempt = CredentialAttempt { identifier, password, source: real_client_ip };
// 用户名按 verifier 的 UsernamePolicy 解析（两个产品用 ASCII_4_TO_16，
// 由构造参数给出，必须是产品唯一的那份策略）；lookup 按 identifier.canonical() 做字节精确比较。
match verifier.verify(attempt, |identifier| repo.find_by_login(identifier)).await? {
    CredentialOutcome::Accepted(verified) => {
        // 密码已匹配，这里才看账号状态（禁用、待激活）、MFA，再签发会话；
        // 通过后若 verified.needs_rehash() 再重新哈希。
    }
    CredentialOutcome::Rejected(rejection) => {
        // 所有拒绝映射到同一个响应；rejection.reason() 只给审计和指标。
    }
    CredentialOutcome::Backoff { retry_after_seconds } => { /* 429 + Retry-After */ }
}
```

- **顺序**：(1) 用规范标识符 + 来源检查 `LoginBackoff`，被退避的尝试不 lookup、不哈希、不记录；(2) 调用产品 lookup；(3) 排队取得哈希预算并完成一次密码验证（没有账号或账号没有本地密码时对 dummy hash 验证，dummy 在构造时用同一个 `PasswordHashRuntime` 的策略哈希随机值生成，成本与当前策略的真实 hash 一致）；(4) 密码验证完成后再次检查退避：并发突发中的尝试如果在等待哈希预算期间桶已进入退避，返回 `Backoff` 而不是这次校验的结果，也不记录。这只拒绝已经看到退避的尝试：在第一次失败被记录前全部完成第二次检查的并发请求仍各自得到结果，所以阈值是事后约束；需要严格上限时，按桶串行处理（例如在账号行锁内）或在产品层先原子地预占预算（格式非法的标识符跳过 lookup，但同样做 dummy 验证和第二次检查）；(5) 账号只在 `Accepted` 中交还给产品，账号状态在密码匹配之前不可观察。
- **规范标识符**：提交的标识符由 verifier 解析为 `LoginIdentifier`（解析失败即格式非法）；退避桶和 lookup 使用同一个规范键（#157），大小写不同的用户名共享一个桶，二者不会漂移。
- **工作量**：退避时什么都不做；空的或超长的标识符/密码（默认 512 / 1024 字节，`CredentialLimits` 可调，含边界）不 lookup、不哈希（成本与账号无关，也不让请求体买到无限的哈希工作）；其他所有情况（格式非法、未知账号、无本地密码、密码错或对）恰好排队做一次密码验证，使用排队的 `verify_password`，不用 `try_verify_password`。
- **记录**：每个拒绝恰好记录一次失败，包括未知标识符；接受记录成功（在产品的状态检查之前）。密码正确后的状态拒绝不记录失败。
- **类型**：`CredentialRejection` 不透明，只有审计用的 `reason()`（`CredentialRejectionReason`，`#[non_exhaustive]`）。只有 `Backoff` 可区分（429），未知标识符同样会退避，因此不泄露账号是否存在。
- **账号匹配**：`CredentialAccount::login_key()` 返回查找匹配到的存储值（用户名或邮箱列），verifier 与标识符的规范键逐字节比较，不一致按未知账号处理（仍做 dummy 哈希）。这样产品列的排序规则比字节宽（大小写或重音不敏感）时，变体也进不了别的账号的退避桶；产品的用户名、邮箱列仍应按字节比较。
- **不可用的存储 hash**：存储的 hash 损坏、为空、旧格式或超出验证上限时，做一次 dummy 验证、记录警告并拒绝为 `UnusableStoredHash`，计入退避；不会以快速报错暴露账号存在。
- **错误**：`CredentialError::Lookup(E)` 原样返回产品错误；`CredentialError::PasswordWork` 只表示哈希无法执行（worker 关闭或失败）。两者都不记录退避。在密码哈希完成前取消 future 不记录任何东西，阻塞哈希仍在自己的 permit 上跑完；在记录阶段取消与退避自身的 `record_failure` / `record_success` 相同（失败可能已计数但未写截止时间，成功清除可能只完成一部分，见上文“失败与取消”）。
- **剩余差异**：dummy hash 使用当前策略；仍保存旧（更弱）参数的账号验证更快，已存在账号与未知账号的耗时会有可测差异，差异大小取决于参数差距。`needs_rehash` 会在下次成功登录时把账号升级到当前策略，差异随之收敛；产品可在调参后强制所有账号重新设置或在登录时升级。
- **产品保留**：用户名策略的取值（`UsernamePolicy`）、账号实体、状态规则、MFA、会话、错误码和审计事件。共享静态凭据（例如 metrics Basic Auth）不走这里。

## 第二因素（`mfa`）

TOTP 与恢复码原语（#142），以 AsterDrive 的实现为基线：

```rust
use aster_forge_auth::BackoffAccount;
use aster_forge_auth::mfa::{RecoveryCodes, SecondFactorOutcome, SecondFactorVerifier, TotpSecret};

// 启动时：账号级预算用独立 namespace 的 LoginBackoff。
let second_factor = SecondFactorVerifier::new(LoginBackoff::new(cache, "auth:mfa", LoginBackoffPolicy::new(5, 900, 900, 900)?));

// 注册：生成 secret，展示 provisioning URI（含 secret，只展示一次），密封后存入产品的 factor 表。
let secret = TotpSecret::generate();
let uri = secret.provisioning_uri(site_name, username)?; // 标签含冒号返回 MfaError::InvalidLabel
let stored = secret.seal(&mfa_sealer, format!("mfa_factor:{account_id}:totp").as_bytes())?;

// 挑战：先占用账号预算的一次尝试，再验证；超出预算的尝试不触达 store。
let (secret, needs_reseal) = TotpSecret::open(&mfa_sealer, aad, &stored)?;
let account = BackoffAccount::new(account_id);
match second_factor.verify_totp(&account, &secret, code, now_unix, &factor_step_store).await? {
    SecondFactorOutcome::Accepted => { /* 完成登录 */ }
    SecondFactorOutcome::Rejected => { /* 统一错误 */ }
    SecondFactorOutcome::Backoff { retry_after_seconds } => { /* 429 + Retry-After */ }
}

// 恢复码：只存哈希，展示一次明文。
let codes = RecoveryCodes::generate(10)?;
store_hashes(codes.hashes()); show_once(codes.codes());
let outcome = second_factor.verify_recovery_code(&account, input, &account_recovery_store).await?;
```

- **TOTP**：RFC 6238 HMAC-SHA1、6 位、30 秒步长（所有认证器 App 支持的形式），接受当前步及前后各一步（`TOTP_SKEW_STEPS`）。secret 20 字节随机，接受 16–64 字节；base32 解码容忍大小写和空白。`provisioning_uri` 生成 `otpauth://totp/` URI，issuer/account 百分号编码；为空或含冒号（Key URI Format 的分隔符）返回 `MfaError::InvalidLabel`。
- **防重放**：`TotpStepStore::advance_step(step)` 是产品实现的唯一原子操作：当且仅当 step 晚于该 factor 上次接受的 step 时记录并返回 `StepAdvance::Advanced`，否则 `StepAdvance::NotLater`（单条条件 `UPDATE ... WHERE last_used_step IS NULL OR last_used_step < :step`，`rows_affected == 1` 才算前进）。同一个 code 不会验证两次，接受较晚步之后较早步的 code 也被拒绝，并发验证同一个 code 恰好一个成功。格式错误、错 secret、负时间不会触达 store。
- **恢复码**：16 个 base32 字符（80 位），展示为 `XXXX-XXXX-XXXX-XXXX`，一次生成 1–32 个、互不重复。存储 SHA-256（带域分隔前缀）。输入忽略空白和 `-`、不区分大小写；格式错误不触达 store。`RecoveryCodeStore::consume(hash)` 返回 `RecoveryCodeUse::{Consumed, Unavailable}`，是单条条件 `UPDATE ... WHERE account_id = :id AND code_hash = :hash AND used_at IS NULL`：每个 code 至多消费一次，不会消费别的账号的 code。
- **密封**：`TotpSecret::seal` / `open` 使用 `aster_forge_crypto::SecretSealer`（校验型 `MasterKey` + 用途 context，见 #145），AAD 绑定 factor 所有者；旧 key 打开时报告需要重新密封。
- **存储决策**：factor、恢复码和重放标记留在产品表里，通过两个 store trait 接入，因为它们属于产品账号（外键、级联删除、管理员重置、审计），Forge 没有账号表可挂。
- **尝试预算**：6 位 code 必须按账号限制尝试次数，而不是按来源：到达这一步的人已经持有密码。`SecondFactorVerifier` 是唯一的验证入口，顺序由类型决定：先用 `LoginBackoff::reserve` 在 `LoginBackoffKey::account_wide(&BackoffAccount)` 桶上原子地占用一次尝试，计数不超过阈值才验证；超出的尝试直接 `Backoff`，不触达 store，因此不会推进 step、烧掉账号主人当前的 code。并发突发中最多剩余预算个尝试被验证。接受时清空预算。预算是每个计数窗口的硬上限：用完后在计数过期（1 到 2 个窗口）之前一直拒绝。例如阈值 5、初始/最大延迟 900 秒。
- **产品保留**：注册与挑战的 HTTP 流程、UI、审计事件、哪些账号必须启用 MFA、factor 表结构。

## 测试要求

- JWT 的必需字段、类型、空/超长/非法 ID、错 key/算法/用途/issuer/audience、未来/过期/nbf/时间溢出、畸形/超大 token、密钥长度和 redaction。
- 两个后端分别执行同一套 JWT/refresh 测试，三种运行时算法验证固定签发向量、旧 token 互验、最小 key 长度和跨算法/算法族拒绝。
- provider 状态测试用独立进程验证未初始化、重复/冲突、上游先初始化和并发初始化。独立消费项目验证 Forge 零/双 feature 编译失败、上游直接合并 features、RustCrypto JWT 依赖隔离。
- 同实例真实等待、不同实例 CAS、重启后多轮历史 replay；旧 token 没有第二个成功响应。
- 显式 stale/reuse 策略、窗口边界、伪造/缺失指纹、跨账号/会话、撤销/过期/禁用/version/restriction。
- begin/CAS/revoke/audit/commit/重读失败，未提交状态回滚、无 token 泄漏，post-commit 事实不回滚。
- 资源超限、锁回收、排队到期、显式取消、future drop、shutdown 与实例隔离，使用 gate/barrier/注入时钟而非随意 sleep。
- 登录失败退避（memory 与真实 Redis 跑同一套场景，注入时钟、无 sleep）：无失败放行且 `check` 只读一次、单次调用的读写次数、阈值边界与每级精确延迟、上限前后（cap−1/cap/cap+1）、截止时间前一秒/恰好/后一秒、`retry_after` 不为 0 且被限制在最大延迟内、被拦截尝试不计数、计数窗口 1 到 2 个 epoch 的四个边界与两个窗口后重置、窗口在退避中途结束、成功只重置本来源且清除全部 key、来源/标识符隔离、IPv6 /64 与 IPv4-mapped、大小写与空白不同的用户名共享一个桶、2 到 24 个并发失败全部精确计数、成功与失败并发后状态一致、较晚的截止时间写入不丢计数、取消的失败仍计数、多实例共享、跨 epoch 时钟偏差、持续失败跨三个窗口保持上限、自定义策略、最长合法时长、时钟回拨与早于 epoch（不读写缓存）、disabled/no-op 缓存、外来值。单元测试覆盖延迟公式的全范围属性循环与策略校验的全部边界。可信代理解析的伪造头测试归 `aster_forge_middleware::client_ip`。
- 本地密码入口：接受时交还账号且只在此时；每种拒绝（未知、无本地密码、密码错、禁用账号的错密码、格式非法、空/超长输入）是同一个不透明结果；输入上限含边界；在哈希预算被占满时证明已知/未知标识符和格式非法（解析失败、长度合法）的标识符都排队做一次哈希，空或超长输入与退避不哈希；突发中排队的尝试在桶进入退避后得到 `Backoff`（含正确密码）且不记录；退避不 lookup、不哈希、不延长；规范键决定桶、大小写变体共享桶；dummy hash 跟随运行时策略；接受重置失败；4/5 个并发失败对阈值 5 精确计数；lookup 失败与损坏 hash 不记录；旧策略 hash 报告 `needs_rehash`。
- MFA：RFC 6238 向量（6 位截断）、偏移窗口边界（前一步开始前 1 秒/恰好开始、后一步结束前 1 秒/恰好结束）、格式错误与负时间、重放与早于已接受步、16 个并发验证恰好一个成功、secret 长度与 base32 边界、URI 格式、密封往返/错 AAD/轮换、恢复码数量边界/格式/唯一性/规范化/非法输入、用两次、别的账号、16 个并发恰好一个成功、脱敏。
- Drive 的真实 router + SQLite 回归、CAS/audit 触发器与延迟外键 commit 故障注入、缓存删除失败和旧缓存回填；PG/MySQL 接入使用产品测试的 `ASTER_TEST_DATABASE_BACKEND`。SQLite 专用故障注入只在 SQLite 执行，其余适用用例验证三种后端。

```bash
cargo test -p aster_forge_auth --all-targets
cargo test -p aster_forge_auth --doc
cargo test -p aster_forge_auth --no-default-features --features aws-lc-rs,password --all-targets
cargo test -p aster_forge_auth --no-default-features --features rust-crypto,password --all-targets
cargo test -p aster_forge_auth --no-default-features --features rust-crypto --doc
cargo clippy -p aster_forge_auth --features password --all-targets -- -D warnings
cargo clippy -p aster_forge_auth --no-default-features --features rust-crypto,password --all-targets -- -D warnings
cargo test -p aster_forge_auth --features login-backoff --all-targets
cargo test -p aster_forge_auth --features login-backoff-redis-tests --test login_backoff_redis   # 需要 Docker
cargo clippy -p aster_forge_auth --features password,login-backoff --all-targets -- -D warnings
bash scripts/test-auth-features.sh
cargo check --workspace
cargo test --workspace
```

CI 在 Rust 1.95.0 的 Linux/macOS/Windows 分别执行两个后端的 tests、doctests、example、Clippy 和 rustdoc。workspace 的全 feature 检查排除 auth，再按上述合法组合单独检查；docs.rs 使用 AWS-LC + `password` + `login-backoff`（见 `[package.metadata.docs.rs]`），RustCrypto rustdoc 由 CI 单独编译。

## 参考项目

| 原模块 | Forge 机制 | 产品保留责任 | 行为测试 |
| --- | --- | --- | --- |
| Drive JWT encode/decode | `JwtSigner` / `JwtVerifier` / typed claims | key 配置、TTL、整数账号转换、restriction 及实时授权 | namespace/type/时间/旧格式拒绝、登录及受限登录 |
| Drive 全局 JTI 锁与重复 refresh 流程 | `RefreshCoordinator` / `RefreshTokenService` / `classify_refresh` | 实例初始化、关闭、明确 stale 策略、HTTP 错误与指标 | 真正等待、多实例 CAS、取消、超限、回收、历史 replay |
| Drive session 轮换 SQL 与 reuse 副作用 | `RefreshSessionStore` 提交契约 | writer 事务、账号状态、条件 SQL、版本递增、purge、安全审计、缓存失效 | CAS/revoke/audit/commit 故障回滚、跨账号/会话 fence、旧缓存回填 |
| Yggdrasil `services::auth::login_backoff`、Drive `webdav/auth/rate_limit.rs` 的账号失败退避 | `LoginBackoff` / `LoginBackoffKey` / `LoginBackoffPolicy` | 入口与顺序（验证码、令牌桶之后）、什么算失败、来源解析（`client_ip` + 可信代理）、429 渲染、`rate_limit.enabled` 开关、key 命名空间 | 单来源不能锁死其他来源、/64 归组、伪造转发头不改变桶、既有 #96 行为 |
| Drive Cookie 与 session 管理 | JWT 的 sid/version/restriction 契约 | Cookie/CSRF、会话列表与撤销、access 撤销策略 | router、HttpOnly/Path/CSRF、单会话窗口、账号级撤销 |

AsterDrive 的 `services/auth/local/tokens` 保存产品 policy/claims projection，`refresh` 实现事务 port，`db/repository` 保存 SQL 和实体；原始全局 JTI 锁、测试 hook 和重复 refresh 流程已经移除。Drive 旧 JWT 不兼容，升级后用户重新登录；Cookie、DTO 和 HTTP transport 不变，签发与刷新都读取同一份当前产品 TTL。

Drive 账号 generation 使用同事务的原子递增，改密、账号级撤销、MFA 重置、管理员状态修改和 reuse 不再覆盖并发版本。负值或 `i64::MAX` 视为不可继续递增，返回基础设施失败并回滚，不能饱和后仍宣称旧 access 已撤销。持久化的亚秒级 `last_seen_at` 不因秒级 JWT 时间倒退；缺失 UA/IP 保留历史字段，但 replay 决策只使用本次请求证据。

AsterGate 后续使用 UUID subject 和独立 issuer/audience/key，保留自己的实体、即时撤销、system permissions、step-up 和 audit；不能照搬 Drive 的 access 到期窗口。

`password` 在 alpha.2 feature 拆分中仅启用 `aster_forge_crypto/password`，不再隐式编译 SHA-256/HMAC/secret-envelope；JWT 的 AWS-LC/RustCrypto 后端仍按本页规则独立选择。
