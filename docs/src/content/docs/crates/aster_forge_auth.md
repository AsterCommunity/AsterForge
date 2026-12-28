---
title: "aster_forge_auth"
---

> API 参考：[docs.rs/aster_forge_auth](https://docs.rs/aster_forge_auth)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

本 crate 拥有产品无关的本地网页会话机制：严格 JWT 签发/验证、AccountPublicId/SessionId/RefreshJti/SessionVersion 类型，以及（`accounts`）Forge 自己的账号表和会话表：签发、每个请求的会话检查、refresh 轮换、吊销、设备列表和清理。

账号内核（`accounts`）另外提供按「提交的标识符 + 客户端来源」计数的登录失败退避，以及所有本地密码路径共用的验证入口（见下文）。

账号、租户、权限、MFA/step-up、数据库实体/migration、事务、会话与 token 缓存、审计和最终 HTTP 错误由产品拥有。Forge 的 cookie（外部登录的浏览器绑定、待定登录，#729；浏览器会话的 access、refresh 和 CSRF，#734）由 Forge 决定名字、值、寿命和属性，CSRF 和来源校验也由 Forge 执行（`browser::BrowserSessions`）；产品只按 `CookieTransport` 写出响应头（含 `Cache-Control: no-store`）、把请求原样的头交给 Forge，再把类型化的拒绝映射成自己的 HTTP 错误。它不是 OAuth/OIDC Authorization Server，也不属于上游认证客户端 `external_auth` 或加密原语 `crypto`。

## 适用场景

- Drive 的整数账号与 Gate 的 UUID 账号共用 token/refresh 机制，使用独立签名配置和命名空间。
- 服务端会话行、账号会话版本和在会话行上的 refresh 轮换；不为省一次数据库查询放宽撤销或权限承诺。
- 同进程和跨实例的并发 refresh 都在同一把行锁下判断。

## Cargo 与 Features

```toml
[dependencies]
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["accounts"] }
# 最小接入示例里的时间来源（`TimeSource`、`SystemClock`）来自 utils。
aster_forge_utils = { git = "https://github.com/AsterCommunity/AsterForge" }
```

没有默认 feature（#548）。feature 按产品真正选择的组合划分（#692），每个都写明谁在用：

| feature | 包含 | 谁在用 |
| --- | --- | --- |
| `password` | `credentials::PasswordHashRuntime`：只做哈希和校验已存的 hash | `aster_forge_middleware` 的 `metrics-auth`；产品接入账号内核之前自己的密码检查 |
| `accounts` | 账号内核：账号表与 `AccountStore`、会话与登录（`sessions`、`sign_in`）、JWT（`tokens`）、本地密码入口与登录退避（`credentials`）、一次性验证 token 与冷却（`verification`）、账号流程（`flows`），以及锁序见证 | AsterYggdrasil 的面板和启动器；AsterDrive 接入时 |
| `mfa`（含 `accounts`） | TOTP、恢复码、邮件验证码、第二因子尝试额度 | AsterDrive（自己的 TOTP）；AsterYggdrasil 不用，走 `NoSecondFactors` |
| `legacy-recovery-codes`（含 `mfa`） | AsterDrive 接入前的旧恢复码（Argon2，不能导入 Forge 的 SHA-256 表）在 1.0 前继续可用：`LegacyRecoveryCodes` hook，Forge 自己的恢复码都不中时才问；替换恢复码、移除第二因子和移除其它进入方式时删除旧码（`TODO(1.0): ...; remove when ... (#399)`） | AsterDrive（只有它） |
| `external`（含 `accounts`） | 外部登录内核和它的表（`external`） | AsterYggdrasil（GitHub、Google、Microsoft、QQ）；AsterDrive 服务端构建 |
| `captcha`（含 `accounts`） | CAPTCHA 内核（`captcha`）：策略、服务端挑战的缓存状态与尝试预算、widget token 提供方抽象、公开策略与预览。不建表、不依赖数据库；加性 feature，不改任何 hook 或邮件变体 | AsterYggdrasil（图片挑战；未来 Turnstile 等 token 提供方） |
| `invitations`（含 `accounts`） | 邀请流程（#683）：`FlowMail::Invitation`、`AdminRequest::Invite`、`AdminAction::Invite` 和它们的审计；邀请表无论开不开都属于账号 domain（每个 domain 一份 schema） | AsterDrive、AsterYggdrasil（#828） |
| `migrations` | 已启用能力的 Forge 迁移集合和账号导入（`accounts::import`） | 产品的迁移 crate，和服务端开同样的能力再加 `migrations`（AsterYggdrasil 的迁移 crate 开 `accounts`、`external`、`invitations`、`migrations`；不开 `external` 外部登录的表不会迁移）；服务端二进制不需要 |
| `test-support`、`database-container-tests`、`login-backoff-redis-tests` | 只给测试：store 的测试读取、容器上的 PostgreSQL/MySQL 测试、Redis 上的退避测试 | Forge 和产品的测试（只放在 `[dev-dependencies]`） |

原来的 `tokens`、`credentials`、`verification`、`flows` 并入 `accounts`（#692，breaking）：没有哪个产品只开其中一个，单独开时也找不到调用方。产品把 `features` 里这四个换成 `accounts`。

`mfa`、`external`、`invitations` 不是可加的：它们改变 `AccountHooks` 的方法和 `FlowMail` 的变体，所以一次构建里所有实现 `AccountHooks` 或匹配 `FlowMail` 的 crate 都要开同样的这三个 feature（Cargo 的 feature 合并会把一个 crate 开的带给另一个）；产品从不开 `database-container-tests`（它打开全部三个）。

公开模块和 feature 的对应，每个条目只有一条公开路径：

| 模块 | feature | 内容 |
| --- | --- | --- |
| crate 根 | 无（锁序见证、表名和 `SessionId`/`RefreshJti` 要 `accounts`） | `AccountId`、`AccountPublicId`、`SessionVersion`、`SessionId`/`RefreshJti`、`AuthError`、`AuthTxn`、`AuthConnection`、`stage`、`ACCOUNTS_TABLE` 等表名 |
| `credentials` | `password`（只有 `PasswordHashRuntime`）、`accounts` | `PasswordHashRuntime`、`LoginBackoff`、`CredentialVerifier` |
| `tokens`、`accounts`、`sessions`、`sign_in`、`verification`、`flows` | `accounts` | JWT 验证；`AccountStore` 与账号模型、`migrations()`、`import`（`migrations`）；会话；登录；一次性验证 token 与冷却；账号流程 |
| `mfa`、`external` | 同名 | 第二因子；外部登录 |
| `captcha` | `captcha` | 策略、挑战签发/校验、尝试预算、token 提供方接入、公共策略、预览（#1007） |

只需要 `password` 的消费者只编译哈希：

```toml
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["password"] }
```

可选 `password` feature 提供实例级 `PasswordHashRuntime`：同步密码学原语仍在 crypto，blocking 执行和 semaphore 成本控制由 auth 提供；产品选择并发上限、凭据来源和错误映射。取消请求不会提前释放仍在执行的 blocking job 额度。`hash_password` 返回 `PasswordHash`：只有它能造出这个类型，所以拿到的一定是按当前策略算出的 hash；存库用 `into_string()`，`Debug` 不显示内容。

`verify_password` 是等待语义，账号敏感验证的默认选择：已知账号与未知标识符的虚拟验证（dummy burn）共用同一排队行为，响应时间不泄露账号是否存在。`try_verify_password` 在池满时立即返回 `Busy`，只适用于响应时间不泄露账号信息的固定凭据检查（例如 metrics Basic auth 共享密码）；把它用于登录或 dummy burn 路径会让攻击者用并发请求制造饱和并凭响应时间探测账号存在性（AsterYggdrasil PR #14 的实际教训）。

`accounts` 引入 `aster_forge_cache`（产品自己选择 memory/Redis 后端）和 `aster_forge_crypto/sha256`，只开 `password` 的产品不会拉入这些依赖；它不依赖 HTTP 框架或 `aster_forge_middleware`。auth 自己直接依赖 `aster_forge_logging` 只在 `accounts` 下发生，但 `aster_forge_logging` 总在依赖树里：auth 始终依赖的 `aster_forge_utils` 总是依赖它。

默认内核不引入 HTTP 框架、SeaORM、Redis、OpenAPI 或产品实体。

`JwtDomain::new(issuer, audience)` 默认 HS256。产品可用 `with_algorithm` 选择唯一接受的 HMAC 算法：

```rust
let domain = JwtDomain::new("aster-gate", "aster-gate-web")?
    .with_algorithm(JwtAlgorithm::Hs512);
let key = JwtKey::hmac(product_hs512_key_bytes)?; // 独立高熵且至少 64 字节
```

HS256/384/512 的 HMAC key 至少分别为 32/48/64 字节；`JwtAlgorithm::minimum_key_bytes()` 是公开的 `const fn`，产品可在加载最终配置后复用它做启动校验。长度检查不等于熵检查。`JwtKey::hmac` 对不足 32 字节的输入返回 `AuthError::KeyTooShort`；签发/验证时若不满足所选算法的长度下限，也返回同一错误，而非法的 issuer/audience 仍返回 `InvalidPolicy`。错误不包含密钥内容，具体配置字段、实际/期望字节数和最终 HTTP 映射由产品补充。产品加载高熵签名 key，负责轮换和用途隔离，不复用 AEAD master key。相同算法、密钥和 claims 继续生成相同的 token，升级时沿用密钥、issuer、audience 和算法即可保留现有会话。JWT 内容是签名而非加密，不应放入秘密。

## 有界设置

auth 从产品配置接收的每个时长和数量都是一个类型，范围写在类型里（#475）。它们是 `aster_forge_utils::setting::Bounded<B>` 加 auth 自己的范围标记类型（`TokenLifetimeBounds` 等），和产品自己的有界设置是同一个类型（#478）。API 只接受这些类型，所以没有检查过的数字到不了 Forge：

| 类型 | 范围 | 用在 |
| --- | --- | --- |
| `TokenLifetime` | 1 秒到 365 天 | `TokenLifetimes { access, refresh }`，每次签发时传入 |
| `JwtLeeway` | 0 到 300 秒 | `JwtVerifier::new` |
| `TokenBytes` | 1 KiB 到 64 KiB（默认 16 KiB） | `JwtDomain::with_max_token_bytes` |
| `PasswordHashConcurrency` | 1 到 64（默认 2） | `PasswordHashRuntime::new` / `with_policy` |
| `BackoffThreshold`、`BackoffSeconds` | 1 到 16；1 秒到 30 天 | `LoginBackoffPolicy::new` |
| `InputBytes` | 1 字节到 64 KiB | `DEFAULT_MAX_IDENTIFIER_BYTES`、`DEFAULT_MAX_PASSWORD_BYTES` |
| `verification::TokenTtl` | 1 秒到 30 天 | `Lifetime::new` |
| `verification::CooldownPeriod`、`AllowanceCount` | 1 秒到 1 天；1 到 16 | `AllowanceWindow::new` |
| `verification::CodeDigits`、`CodeAttempts` | 6 到 10；1 到 20 | `CodePolicy::new` |
| `mfa::RecoveryCodeCount` | 1 到 32（默认 10） | `MfaStore::replace_recovery_codes_in` |

```rust
// 常量：越界编译不过。时长用 secs，数量用 new。
const ACCESS_DEFAULT: TokenLifetime = TokenLifetime::secs::<900>();
const HASH_JOBS: PasswordHashConcurrency = PasswordHashConcurrency::new::<2>();

// 静态配置：字段直接用这个类型，反序列化时检查。
#[derive(serde::Deserialize)]
struct AuthConfig { password_hash_max_concurrency: PasswordHashConcurrency }

// 运行时配置存的是字符串：保存时的 normalize 和加载都用 FromStr。
let access: TokenLifetime = stored.parse()?; // SettingError：哪个设置、允许的范围，不带输入

// 读取：as_secs() 是 u64 秒数；get::<T>() 按任意装得下范围的整数类型读，装不下的编译不过。
let jobs: usize = HASH_JOBS.get();
```

`SettingError` 的 `setting()` 是设置名（给消息用）；要按设置分支用 `error.is_for::<BackoffThreshold>()`，按类型判断，不比较名字。

运行时配置声明成 `aster_forge_config::system::ConfigKey<TokenLifetime>` 等，用 `read` 读，放在 `DerivedConfig` 里（#478、#512）：存储的值解析不了时**启动时拒绝启动**，错误写明配置 key；**运行中重新加载时**保留上一个有效值，每个被拒的值记一次 WARN。

## JWT 线格式

JWT 使用三段式 compact JWS。验签在解码前检查长度上限，要求规范的无填充 Base64URL，并以 `JwtDomain` 指定的算法校验原始签名输入。`crit` 和 `b64: false` 会被拒绝。MAC 验证成功后才读取 claims，时间检查使用注入的 `Clock` 和既有 leeway 规则。

## 最小接入

`tokens` 模块只做验证：`JwtVerifier` 和 claims。它随账号内核（`accounts`）一起编译：只验 token、不带数据库的单独组合没有调用方（#692）。签发也在 `accounts` 里：只有会话 store（`sessions::Sessions`）签 token，而且每对 token 背后都有它写的一行会话。完整流程（迁移、经账号流程建账号、登录、签发、校验请求、refresh、登出）在 `crates/aster_forge_auth/examples/session_flow/`，跑在 SQLite 上：

```bash
cargo run -p aster_forge_auth --no-default-features --features accounts,migrations --example session_flow
```

JWT 必需 `sub/sid/session_version/token_type/restriction/iat/exp/iss/aud`；refresh 还必需非空 JTI，access 不允许携带 JTI。`nbf` 可选。验证要求明确的预期 token 用途，算法、issuer 和 audience 不可由客户端 header 选择；不提供禁用 namespace/session 校验的兼容开关。默认最大 token 16 KiB，在解析 header 前检查。时间和 ID 来源可注入，时间转换/溢出和标识符约束均显式检查。时间来源是进程唯一的 `Arc<dyn aster_forge_utils::time::TimeSource>`，`JwtVerifier::new` 必须传入，与 `aster_forge_db::clock::Clock::new` 用的是同一个（生产 `SystemClock`，测试 utils `test-support` 的 `ManualClock`；#443 起没有自带 `SystemClock` 的 `with_system_clock`），在 auth 边界向下取整为整秒；时钟早于 Unix epoch 时签发和验证返回 `InvalidPolicy`。

`sub` 只能是 `AccountPublicId`（#227）：签发只接受它，验证后的 `TokenClaims::sub` 也是它。它的文本形式只有一种，即小写、带连字符的规范 UUID v4（RFC 9562 变体）；`sub` 是整数 id、大写/无连字符/带花括号/URN 形式的 UUID、或别的版本的 UUID 时，token 一律返回 `InvalidToken`。升级前签发的 token（`sub` 是整数 id）因此全部失效，用户重新登录，没有兼容路径。

## 会话（`sessions::Sessions`）

会话表 `aster_forge_auth_sessions` 归 Forge 所有，只有内核写它（47，2026-12-09）。产品把每个会话自己的附加信息（地址、user agent、最后活跃时间、设备名）放在以 `sid` 为键的自己的表里，Forge 从不读它。

- **签发**：`sessions.issue_in(signed_in, lifetimes)` 只接受第二因子步骤给出的 `SignedIn`。它插入会话行（登录时间是账号锁之后读到的时钟，restriction 由账号决定：`must_change_password` 是 `MustChangePassword`，否则访问复查到期（`access_review_due`，密码重置后）是 `ReviewAccess`），签第一对 token，把锁交回给产品写附加信息。签发、刷新轮换、访问复查结束时的会话接续和改密码（`change_password`）都返回 `IssuedSession`：`session()`、`account()`（账号 id）和 `username()`（都是签发它的那把锁读到的）、`restriction()`（access token 里带的那个：登录、接续和改密码时由账号决定，刷新时是会话行上的）和 `into_tokens()`。产品从这里读账号和 restriction，不自己再推一遍（#821）。签名器和 refresh/session id 的来源都是 crate 私有的：产品没法绕过会话签 token，也没法换成可预测的 id。
- **每个请求**：`sessions.live(&access_token)` 验证 access token，再把会话行和账号一起读出来。会话已吊销或过期、版本变了、账号不能再登录时是 `None`。`SessionProof`、`PasswordChangeProof`、`AccessReviewProof` 只能从它的结果造出来，所以单独登出一台设备，那台设备的 token 下一个请求就失效，产品不用记得额外检查。
- **启动**：会话 store 用 `Sessions::connect(&ready, tokens).await` 建立（检查表和附加信息外键，见下）。`SessionTokens::new(verifier)` 用 verifier 的 key 和 domain 签发（随机 id），签发和验证不可能不一致；key 对 domain 的算法太短（比如 HS512 配 32 字节）是 `SessionTokensError`，产品拒绝启动。
- **加锁**：`lock_session`、`lock_for_admin` 的操作者和 `reverify` 在账号锁之后再锁住并读一次会话行（`FOR UPDATE`），recency 用行里的登录时间判断。`SessionLock::Held(held)` 给出的 `HeldSession` 是账号锁和它的活会话合成的一个值，产品插入任何能给人访问权限的东西（passkey、应用密码、分享）时，仓储函数接受它作为见证，只有内核能造。
- **refresh**：`sessions.refresh(&refresh_token, lifetimes)` 在会话行上轮换：先锁账号，再锁行。现行 id 换成新的一对；刚被换掉的 id 在 `REFRESH_REUSE_GRACE`（常量，10 秒）内再来，返回同一对（同样的 claims，从行里重新签）；本实例时钟落后于轮换时（实例间偏差、时钟回拨），差值为负，按零算，也在窗口内（窗口因此放宽了这段偏差）；窗口之后再来，只吊销这个会话（这一族 token），账号的其他会话不受影响（47，2026-12-09，参照 RFC 9700）。Drive 原来的“重用即全部吊销”和 Ygg 的“直接拒绝”都不再存在。
- **吊销**：`revoke_in(&held, &sid)`（登出一台设备）、`revoke_others_in(&held_session)`（登出其他设备）、`sign_out_in(&held_session)`（登出这台）；后两个只接受 `HeldSession`，锁和会话不可能属于不同账号。`revoke_in` 和 `sign_out_in` 返回 `Revocation::{Revoked, NotLive}`：`NotLive` 表示没有写任何东西（会话不存在、属于别的账号或已吊销）。`bump_session_version`（登出所有设备、管理员结束会话、密码重置）同时吊销账号所有仍有效的会话行。
- **设备列表**：`sessions.list_in(conn, account)` 列出仍有效的会话（两种都列，`SessionInfo::credential` 区分浏览器和 bearer），产品按 `sid` 拼上自己的附加信息。
- **计数**：`sessions.count_live_in(conn, SessionCredential::Browser)`、`count_live_in(conn, SessionCredential::Bearer)` 数出某一种仍有效的会话，给管理后台的概览用（Ygg 的“N 个活跃会话”“N 个启动器 token”）。“有效”和 `live`、`bearer` 用的是同一条规则：未吊销、未过期、版本是账号当前的版本、账号未删除且能登录（启用，邮箱状态是 `StandingKind::may_sign_in` 放行的那几种，SQL 里的白名单从这条规则生成）。受限会话（必须改密码、访问复查到期）也算：`live` 同样接受它们。一条语句（会话表对账号表的半连接），在 `conn` 上不加锁地读：传产品的 reader（`DbHandles::reader`），或者和概览的其他计数共用一个只读快照（`with_read_snapshot`），让几个数一致。结果只是给人看的快照：读完的下一刻就可能有人登录、登出或过期，不要拿它做任何判断。产品按 `sid` 的附加信息行不能代替它：那些行要等清理删掉会话才消失，也不知道账号的版本。
- **bearer 会话（启动器，Yggdrasil 协议）**：同一张表、同一套生命周期，只是凭据不同（`SessionCredential::Bearer`）。协议本身留在 Ygg，Forge 只管会话。
  - `issue_bearer_in(signed_in, lifetime, keep)` 对必须改密码或访问复查到期的账号返回 `BearerIssue::Restricted`，什么都不写（启动器没法让用户改密码或做复查，用户先在网站上完成）；否则写一行会话，只存新 token 的 SHA-256（token 是 32 个小写十六进制字符，和启动器现在见到的一样），并在同一把锁下吊销这个账号超出 `keep`（`BearerSessions`，1 到 100）的最旧的 bearer 会话，按最近一次轮换与签发中较晚的时刻排序（实例时钟落后时盖下的轮换时间早于签发时间，不会把刚轮换的会话排到它签发之前）。
  - `sessions.bearer(&token)` 按 hash 查行再读账号，每个请求都查，不缓存；已吊销、过期、版本变了或账号不能登录时是 `None`。它不产生会话证明：启动器从不作为已登录用户行事，`live` 也不接受 bearer token。
  - `sessions.bearer_by_id(&sid)`（#876）按会话 id 读同一个 bearer 会话，给只留了 id、没有 token 的产品用（AsterYggdrasil 的 `join` 记下会话，之后游戏服务器的 `hasJoined` 只带玩家名来查）。它和 `bearer(&token)` 用同一条规则（`rows::is_live`，两条路径共用一个私有函数），轮换保留 id，所以刷新之后仍然可读。它只承诺一件事：有效的 bearer 会话才返回 `Some`。`None` 不区分原因：id 不存在、是浏览器会话的 id，或者会话已吊销、过期、版本变了（改密码、管理员结束会话）、账号不能登录（停用、删除）。依赖这个会话的每次检查都要调用它，不缓存。
  - `rotate_bearer_in(&held, &token, lifetime)` 是启动器的 refresh：先不加锁按 hash 读行，确认属于锁住的账号之后才按主键锁行（`FOR UPDATE`）再检查一次，所以别的账号的行从不被锁；然后换新 token、保留 `sid`、续期，旧 token 立即失效。同一个 token 的第二次轮换（并发 refresh、重放）什么也拿不到。
  - `revoke_bearers_in(&held)` 是启动器的登出：只吊销这个账号的 bearer 会话，浏览器会话不受影响，也不推进版本。`revoke_bearer_in(&held, &token)` 是 invalidate，按 token 的 hash 限定，同样返回 `Revocation`：并发 refresh 已经换掉的旧 token 什么也不吊销（`NotLive`），换出来的会话留着。反过来，`revoke_others_in` 只吊销其他浏览器会话。版本推进两种都吊销。
  - 数据库用一个 CHECK 约束（`ck_aster_forge_auth_sessions_kind`）把两种行的列分开：浏览器行有当前 token 对、没有 hash；bearer 行有 hash、没有 token 对和旧 refresh id、没有 restriction。读取时也再检查，不对就是 `CorruptRow`。
  - Ygg 的协议附加信息（client token、选中的角色、临时失效）放在它自己按 `sid` 的附加信息表里，外键 `ON DELETE CASCADE`。
- **测试**（feature `test-support`，release 构建拒绝）：`sessions::test_support::issue_bearer(accounts, sessions, auth, account, lifetime, keep)` 在调用方的事务里为已有账号铸一个真实 bearer 会话：走 `AccountStore::lock` 和 `Sessions::issue_bearer_in`，不经过凭据校验、第二因子、审计或产品 hook。回答 `Option<BearerIssue>`：`Issued` 带 `sid`、token 和账号锁（产品同事务写自己按 `sid` 的附加信息行），`Restricted` 不写任何东西，`None` 是这个 id 没有存活账号。产品测试要一个会话行做外键父行时用它，不要自己拼 `SignedIn`/`NoSecondFactors`。
- **清理**：`AccountFlows::upkeep(&sessions, &settings)`（#706）每次运行调用 `sessions.delete_expired(limit)`， 分批删除已结束（已吊销或已过期）的行。每批先不加锁读出候选，再在事务里用 `SKIP LOCKED` 逐个按主键锁住候选所属、没人持有的账号（按整个主键查一行只加记录锁，不管优化器怎么看表的大小），再读一次哪些候选还在（另一个清理可能已经删了），只按主键删这些，删除时再判断一次已结束。它和其他路径一样先锁账号再锁会话行，从不等待，也不锁活着的行或范围：别的账号的登录和 refresh 不会等它，被持有的账号留到下一次清理。删除时的再判断让清理实例时钟走快时，也不会删掉另一个实例刚刷新的会话。
- **产品的附加信息表**：按 `sid` 的外键必须 `ON DELETE CASCADE`，附加信息随会话一起删除；`RESTRICT` 会让每次清理都失败。`Sessions::connect(&ready, tokens)` 启动时读数据库目录，任何指向会话表的外键不是 `CASCADE` 就拒绝启动（`SessionsConnectError::ExtrasNotCascading`，写出表、约束和删除动作），产品不需要登记表名，也不会忘。
- **升级**：账号导入把每个账号的 `session_version` 加一，所以升级前签发的每个 token（包括只检查版本的，比如 WOPI token）都在升级时失效；版本已经是最大值的行在判定时被拒，修复方式是 `ResetSessionVersion`。

### 浏览器会话传输（`browser`，#734）

产品启动时校验一次 cookie 名前缀 `CookiePrefix::new("ygg")`（非空的 RFC 6265 token；cookie 不按端口隔离，同一主机上的两个产品只能靠名字分开），建一个 `BrowserSessions::new(sessions, public_origins, prefix)`（公开地址改了就重建）。每个请求的 transport 是 `CookieTransport::for_request(&request_origin, &public_origins, prefix)`（会话的回答用 `BrowserSessions::transport(&request)`，同一个值），这个请求读的和设的所有 cookie（会话、外部登录、待定登录）都用它。按主机决定：请求的主机（含端口）是某个配置的公开地址的主机时，用那个公开地址的 scheme（`PublicSiteOrigins::scheme_for`），所以 TLS 在不在可信代理列表里的代理处终止、请求读成 `http` 时，配置为 `https` 的主机仍然带 `__Host-` 和 `Secure`；真正用纯 HTTP 访问这个主机时浏览器会丢掉这些 cookie，登录失败，配置错误就暴露出来，而不是 cookie 悄悄失去 `Secure`。没命中的请求（包括什么都没配的新装）用自己的 scheme：`https` 来的就带 `__Host-` 和 `Secure`，`http` 来的就按纯 HTTP；`RequestOrigin` 是 client-address 中间件按可信代理解析的（连接的 scheme，或可信代理的 `X-Forwarded-Proto`），所以 TLS 在代理终止时浏览器用 HTTPS、cookie 也按 HTTPS；它不是进程监听的 `aster_forge_utils::net::Scheme`，两者回答不同的问题。同一个安装可以同时有 `https://drive.example.com` 和 `http://192.168.1.10`，每个请求拿自己 origin 的属性（cookie 按主机隔离，同一主机的 `__Host-` 名和无前缀名是两个 cookie）；刚装好、什么都没配也一样按请求自己的 scheme，从不拒绝；请求没有 `Host` 或 `Host` 解析不了时仍是连接（或可信代理）的 scheme，可信代理转发了 `http`/`https` 以外的 scheme 时按纯 HTTP。每个请求把原样的头和请求的 origin 交给 Forge（`BrowserRequest { method, cookie_headers, request_origin, origin, referer, sec_fetch_site, csrf_token, authorization }`，产品用 `aster_forge_middleware::browser::BrowserHeaders::from_actix(&req)` 或 `from_axum(&parts)` 一次读出、再 `.request()`，不自己复制这些头（#826）；transport 由 `BrowserSessions` 自己按它算；从不读 `Forwarded`/`X-Forwarded-*`，那是 client-address 中间件按可信代理做的）：
- **来源**：配置了公开地址时只信任它们（`PublicSiteOrigins::contains`，默认端口等于不写）；还没配置时只信任请求自己的 origin（`RequestOrigin::is`，scheme、host、端口都要相同）。`Host` 是客户端选的，这个比较只在没配置时用：浏览器只带那个主机的 cookie，`Origin` 和 `Host` 一致（包括 DNS rebinding 的页面）证明不了别的主机的会话。CORS 不这样比较，它的同源放行只看配置的公开地址（`aster_forge_middleware`）。所以还没配置公开地址的安装，对没有会话的写请求（登录、第二因子、初始设置、注册、接受邀请、外部登录的步骤，`check_source`）没有 DNS rebinding 防护：rebinding 的页面能通过来源校验（比如把浏览器登进攻击者的账号）；配置公开地址之后才有。

- **认证**：`authenticate(&request) -> BrowserAuth::{Cookie(LiveRequest), Bearer(LiveRequest), Anonymous, Refused(BrowserRefusal)}`。access cookie 优先于 `Authorization: Bearer`（cookie 死了也不退回 Bearer）；带 cookie 的不安全方法（GET/HEAD/OPTIONS/TRACE 以外）先做来源校验（`RequestSourceMode::OptionalWhenPresent`：有 `Origin`/`Referer`/`Sec-Fetch-Site` 就必须可信），再做 double-submit（CSRF cookie 等于 `X-CSRF-Token` 头，常量时间比较）。`BrowserRefusal::{CsrfMissing, CsrfInvalid, UntrustedSource, MalformedSource}` 答 403；DEBUG 日志只记具体检查名，不记头的值或 token。Bearer 不查 CSRF（页面不能让浏览器带它）。
- **来源校验**（#829）：`check_source(&request, mode) -> Result<SourceChecked, BrowserRefusal>`。`SourceChecked` 是 `issue` 要的证明，只有两处能造出来（#845）：来源校验（`check_source`，以及 `refresh` 自己做的校验），和让账号登录的外部登录回调（`ExternalSignIn::SignedIn` 的 `checked`，见“外部登录内核”）。回调是 provider 的重定向，是从别的站点来的顶层导航（浏览器带 `Sec-Fetch-Site: cross-site`，GET 不带 `Origin`），来源校验在哪种模式下都拒绝它；它的证明是登录流程本身：`begin_callback` 只在发起这次登录的浏览器里（`__Host-` 绑定 cookie；纯 HTTP 下 cookie 不带这个前缀，由部署方选择）、带着只有这次开始的重定向知道的 `state` 接收回调，并且只消费一次，别的站点既读不到这个 `state`，也设不了这个 cookie。证明不能 `Clone`，`issue` 会把它消耗掉，所以一个证明对应一次签发；它不区分模式，也不说明请求带的是哪种凭据。两种模式：
  - `RequestSourceMode::OptionalWhenPresent`：没有 `Origin`、`Referer`、`Sec-Fetch-Site` 的请求放行，带了就必须可信。用于还没有会话的步骤（密码和 passkey 登录、第二因子、初始设置、注册、接受邀请），以及 cookie 会话自己换新 pair 的路由（改密码、结束访问复查）。浏览器的跨站 `POST` 一定带 `Origin` 或 `Sec-Fetch-Site`，会被拒；什么来源头都不带的请求不是浏览器发的，别的站点驱动不了它。
  - `RequestSourceMode::Required`：必须带可信来源，只用于从页面发起的外部登录步骤；不用于回调（provider 的重定向在哪种模式下都被拒绝）。
- **接入检查**：会话 cookie 只能经 `issue`（或 `refresh`）设置。每个设置会话 cookie 的路由都先 `check_source`，再把证明交给 `issue`；外部登录的回调例外，它不调 `check_source`，用 `ExternalSignIn::SignedIn` 带回来的 `checked`。邮件里的链接（激活、重置、改邮箱、邀请、外部登录的邮件步骤）都打开产品的页面，页面用同源 `POST` 提交，所以照常 `check_source`；拿不到证明就写不出 `issue`（编译期保证）。`IssuedSession::into_tokens()` 只给自己保存 token 的客户端（Bearer，放在响应体里），不要拿它手写会话 cookie。`refresh` 自己做来源和 double-submit 校验，产品不用另调。`authenticate` 不给证明：cookie 会话的路由要换新 cookie 时照样调一次 `check_source`。用 `Authorization: Bearer` 认证的客户端从响应体拿新 pair（`IssuedSession::into_tokens()`），产品不在 bearer 的路径上设 cookie。
- **签发**：`issue(SourceChecked, IssuedSession) -> Answered<BrowserSession>`：回答是 `BrowserSession`（`session()`、`account()`、`username()`、`restriction()`）。产品用它告诉客户端下一步（比如要改密码、要做访问复查），也用它写自己的审计，不需要 token（#821）。`<prefix>-access`、`<prefix>-refresh`（`HttpOnly`）和 `<prefix>-csrf`（页面脚本可读，`BrowserSessions::csrf_cookie_name(&request)` 给出这个请求下的完整名字），`Path=/`、`SameSite=Lax`，HTTPS 下加 `__Host-` 和 `Secure`；寿命是各自 token 剩下的时间（access 到 access 过期，refresh 和 csrf 到 refresh 过期）；每次签发和刷新换新的 CSRF token。登录、改密码、刷新都经它。
- **刷新**：`refresh(&request, lifetimes) -> Answered<BrowserRefresh::{Rotated(BrowserSession), Refused(RefreshRefusal), Rejected(BrowserRefusal)}>`（轮换和宽限期内的重签都回答会话的账号和它保留的 restriction）：只读 refresh cookie（不收请求体里的 token），总是先做来源和 double-submit 校验；伪造的请求不动任何 cookie，拒绝时清掉三个 cookie。
- **登出**（#732）：`sign_out(&request) -> Answered<SignOut::{Revoked { account, username }, NothingLive, Rejected(BrowserRefusal)}>`：带会话 cookie 时先校验；按 access token 找会话，access 过期了就按 refresh token（各自验签、在各自的有效期内），锁账号、再锁会话行，会话还存活就吊销，之后它的 refresh token 被拒；`Revoked` 带着吊销它的那把锁读到的账号 id 和用户名，产品用它写登出审计（#821）；无论找没找到都清三个 cookie。写库失败返回错误，cookie 保留，客户端重试。
- **吊销当前会话、删除账号**：`cleared()` 给出清三个 cookie 的 intent。
- **写响应**：用这个请求的 transport，`browser.transport(&request).response_headers(&answered.cookies)` 给出每个 `Set-Cookie` 再加 `Cache-Control: no-store`（RFC 9111 允许共享缓存存带 `Set-Cookie` 的响应）；把凭据放在响应体里的回答（launcher 的 bearer JSON）由产品自己设 `NO_STORE`。
- **纯 HTTP**（请求经 `http` 来，由部署方选择，比如局域网安装）：cookie 名不带 `__Host-`、不带 `Secure`，`HttpOnly`、`SameSite` 和全部 CSRF 校验不变；失去的是 `__Host-` 防兄弟子域种 cookie 的保证。
- **升级**：cookie 名（带前缀和 `__Host-`）和 refresh 的 `Path`（`/api/v1/auth` 变成 `/`，`__Host-` 要求 `Path=/`）都变了，旧 cookie 被忽略，升级后每个用户重新登录一次。

## 授权与错误边界

`VerifiedToken` 只证明 JWT 验证通过，不能证明账号仍活跃或权限仍有效。产品仍须校验当前账号状态、generation、登录 restriction，以及敏感操作的实时权限/MFA。

单会话立即撤销由 `Sessions::live` 兑现：每个请求读会话行，证明只能从它造出来。账号级 generation、禁用和权限检查读取 writer，不依赖可能迟到的缓存。

`AuthError` 只描述机制失败，产品选择状态码、文案和审计 action。token、key 和 JTI 不出现在 Debug/Display。产品审计使用稳定 session/actor 标识，不能记录 refresh 凭据或 JTI。

## 登录失败退避（`credentials`）

`LoginBackoff` 是产品登录入口（Web 登录、Yggdrasil `authenticate`、WebDAV Basic Auth）显式调用的三步原语，不是中间件：

```rust
use aster_forge_auth::credentials::{
    AttemptBucket, DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY, DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
    DEFAULT_LOGIN_BACKOFF_THRESHOLD, DEFAULT_LOGIN_BACKOFF_WINDOW, LoginBackoff,
    LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
};
use aster_forge_cache::GcraFallback;

// 启动时构建一次，clone 后共享；rate limiting 关闭时用 LoginBackoff::disabled()。
// time_source：进程唯一的 Arc<dyn TimeSource>，与 aster_forge_db::clock::Clock::new 用的是同一个（#443）。
// 命名空间是反向域名（ReverseDns），共用同一个命名空间的入口共用退避桶。
// limiter：产品唯一的 GcraLimiter（建在同一个 cache 上），放每个标识符的尝试桶（#733）。
// 策略没有默认值，产品选每一个值：两个产品的退避时间表是 DEFAULT_LOGIN_BACKOFF_* 常量，
// 尝试桶用自己 [rate_limit] 的 auth tier，Redis 故障时选可用性（Local）。
let policy = LoginBackoffPolicy::new(
    DEFAULT_LOGIN_BACKOFF_THRESHOLD,
    DEFAULT_LOGIN_BACKOFF_WINDOW,
    DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
    DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
    AttemptBucket { limit: cfg.rate_limit.auth, fallback: GcraFallback::Local },
)?;
let backoff = LoginBackoff::new(
    cache,
    limiter.clone(),
    ReverseDns::new("com.example.product.login"),
    policy,
    time_source.clone(),
);

// 请求里：来源是客户端地址中间件解析好的 ClientAddress（与 IP 限流同一个，#735），原样传入。
let client: ClientAddress = *client; // client: web::ReqData<aster_forge_utils::net::ClientAddress>
// 标识符先解析成 CredentialIdentifier：登录用 LoginIdentifier（用户名或 NormalizedEmail），
// WebDAV 账号这类独立命名空间用 ExactIdentifier；查账号用的也是同一个值。
let identifier = aster_forge_validation::identity::login::LoginIdentifier::parse(input, &USERNAMES)?;
let key = LoginBackoffKey::new(&identifier, client);
if let LoginBackoffDecision::Backoff { retry_after_seconds } = backoff.check(&key).await {
    return product_429(retry_after_seconds); // 状态码、Retry-After、错误码由产品决定
}
// 未知标识符与密码错误：backoff.record_failure(&key).await
// 密码正确（在账号禁用/待激活/封禁等策略检查之前）：backoff.record_success(&key).await
```

**语义（AsterYggdrasil #96、#117 决定）**

- 桶 = 产品解析出的标识符（密封 trait `CredentialIdentifier`，只有下面两种）+ 来源，原始字符串拿不到 key，解析失败的输入也拿不到：
  - `LoginIdentifier` 用规范形式（`Username` 或 `NormalizedEmail`，见 `aster_forge_validation`）。key 只对规范形式做哈希，自己不去空白、不转小写（#157）；能解析成同一个标识符的拼写共用一个桶。
  - `ExactIdentifier`（#379）用命名空间（`ReverseDns`，例如 `com.astercosm.drive.webdav`）+ 原样的值：不去空白、不转大小写、不做 Unicode 规范化，`My.Dav` 与 `my.dav` 是两个桶。摘要输入是 `exact`、命名空间、值、来源四行；`LoginIdentifier` 的输入只有规范形式和来源两行（用户名和邮箱都不含控制字符），所以同一个值在两个命名空间里、或者和某个用户名相同，都不会共用桶。`LoginIdentifier` 的摘要输入与之前的版本相同，升级不会清空正在进行的退避。IPv4 用完整地址；IPv4-mapped IPv6（`::ffff:a.b.c.d`）按 IPv4 处理；其他 IPv6 按 /64 归组（crate 私有的 `login_backoff_source`）。缓存键是二者的 SHA-256，明文标识符和地址不进入缓存。
- 策略：`LoginBackoffPolicy` 没有 `Default`，产品用 `LoginBackoffPolicy::new(threshold, window, initial, max, AttemptBucket)` 选每一个值。两个产品共用的时间表是 `DEFAULT_LOGIN_BACKOFF_*` 四个常量：15 分钟窗口内第 3 次失败起退避 2s，之后每次失败翻倍（4/8/16/32），上限 60s。各值的范围在类型里（`BackoffThreshold`、`BackoffSeconds`），最大延迟小于初始延迟或超过初始延迟 2^16 倍时返回 `AuthError::InvalidPolicy`。`BackoffSeconds` 不超过 30 天，保证作为缓存 TTL 时任何后端都能表示，不会因溢出立即过期而让退避静默失效。
- **计数窗口**：失败按注入的 `Arc<dyn aster_forge_utils::time::TimeSource>`（`LoginBackoff::new` 的最后一个参数，整秒；#443 起没有自带系统时钟的构造函数）的窗口长度 epoch（`now / window`）计数，在自己所在的 epoch 和下一个 epoch 内有效，即 1 到 2 个窗口：持续失败的来源跨窗口保持上限，两个窗口内不再失败的来源从零开始。
- `check` 报告退避时产品不得再记录这次尝试：被拦截的尝试不计数，也不延长退避。恰好到截止时间的尝试放行；`retry_after_seconds` 至少为 1，且不超过策略最大延迟（即使截止时间由时钟偏快的实例写入）。
- 什么算失败由产品决定：未知标识符必须与密码错误同样记录，否则退避会暴露账号是否存在；密码正确就 `record_success`，即使随后账号策略拒绝登录，账号主人也不会被推入退避。用户名与邮箱是不同的桶，原语不合并标识符（合并会泄露邮箱与用户名的对应关系）。
- `record_success` 只清除这个标识符 + 来源的桶，同一标识符的其他来源保持不变：它们不会延迟账号主人所在的来源，而清除它们等于在主人每次登录时给攻击者重置预算。

**保证**：单个来源对单个标识符被逐步放慢；任何来源都无法把账号主人从其他来源锁在外面。从大量来源对同一标识符的喷洒由这个标识符的尝试桶限制（见下）。

**每个标识符的尝试桶（#733）**：`CredentialVerifier::verify` 对退避放行的每次尝试（不论结果，成功登录也算），先从这个标识符的尝试桶取一次，再看密码、做 lookup 或哈希。桶是 `LoginBackoff::new` 收到的产品 `GcraLimiter` 上的 GCRA 桶，按标识符（与退避桶相同的规范形式或命名空间 + 原样值，不含来源）的 SHA-256 命名，所有来源共用；容量和速率是策略的 `AttemptBucket::limit`（`GcraLimitConfig`，产品的 `[rate_limit]` auth tier，加载时校验）。桶空时 `verify` 返回 `Backoff { retry_after_seconds }`（到下一次放行的整秒数，向上取整），不 lookup、不哈希、不记录；`verify` 的 DEBUG 事件用 `cause`（`source_backoff` / `attempt_bucket`）说明是哪个限制回答的。桶被取空时每个进程最多每分钟记一条 `WARN`，带上距上一条以来被拒的次数（`refusals`），其余是 `DEBUG`；不写标识符、不写缓存（攻击者控制被拒的频率，写缓存会在攻击时放大负载），运维能看到分布式锁定。被退避拒绝的尝试不取桶，所以一个处于退避的来源掏不空别的来源的桶。共享 Redis 上所有实例共用一个桶；memory 后端每个实例各有一个桶，N 个实例最多放行 N 倍。

代价由账号主人承担，这是接受的（47，2026-12-12）：许多来源一起（或一个来源按补充速率、又不进入自己的退避），可以在攻击持续期间让这个标识符的密码登录一直被拒绝，每次被拒最多等一个补充间隔。主人仍然可以用另一个标识符（用户名或邮箱）、passkey、外部登录和已经打开的会话进来。跳过尝试桶的可信网段见 #745。

Redis 不可用时由 `AttemptBucket::fallback` 决定，产品选，Forge 不给默认值：`GcraFallback::Local`（两个产品的选择，可用性优先）按各实例的本地桶决定，故障期间猜测预算乘以实例数；`GcraFallback::Refuse`（严格）在故障期间拒绝所有密码登录，直到 Redis 恢复。缓存给不出决定时拒绝一个补充间隔：`Refuse` 下的故障、时钟超出 GCRA 范围、Redis 命令错误第一次记 `WARN`、之后 `DEBUG`、恢复时 `INFO`（`FailureEdge`）；memory 桶表满由缓存自己记录和计数。`LoginBackoff::disabled()` 不取桶。只有 `verify` 取桶，没有给产品单独调用的入口。

**存储与并发**：状态经 `aster_forge_cache` 存放，Redis 下多实例共享。每个桶至多 4 个 key、通常 3 个：每个存活 epoch 一个计数器（`CacheBackend::increment` 原子加一，TTL 为两个窗口，只在创建时设置），加一个保存退避截止时间的 key（TTL 为退避时长）。`check` 只读截止时间这一个 key。`record_failure` 做一次 increment、读取前一和下一 epoch 的计数器（下一 epoch 让时钟偏慢的实例或跨边界回拨的时钟也能数到“未来”写入的失败），触发退避时再写一次截止时间。并发失败全部被精确计数（每次 increment 看到不同的值）。截止时间是普通写入：同一来源的并发失败竞争时，留下的是最后写入的那个（可能是较短的退避），但计数是精确的，下一次失败按正确的级别继续升级；这类竞争需要多个尝试都在任何一个被记录前通过 `check`，是检查与记录分离的固有竞争，由标识符的尝试桶和 IP 限流兜底。`record_success` 一次 `delete_many` 删除三个计数器和截止时间。策略校验把阈值限制在 `MAX_LOGIN_BACKOFF_THRESHOLD`（16）以内、上限相对初始延迟最多翻倍 `MAX_LOGIN_BACKOFF_DOUBLINGS`（16）次、窗口和最大延迟不超过 30 天。

**关闭**：`LoginBackoff::disabled()` 永远放行且不写缓存；不存储数据的 no-op 缓存同样永远放行。时钟早于 Unix epoch 时放行；每个 `LoginBackoff`（含其克隆）只记一次 `WARN`，之后记 `DEBUG`。

**失败与取消（fail open）**：缓存后端把读失败报告为未命中、写失败静默丢弃，因此缓存故障时 `check` 放行、`record_failure` 可能少计；需要在故障期间仍有节流的产品应在前面保留 IP 限流等兜底。`record_failure` 先计数再写退避：future 在两步之间被丢弃时，这次失败已计数但退避未写，下一次失败会计入它并写入更长的退避。缓存无法计数（increment 返回 `None`，例如计数 key 被写入了非计数值）时放行并记 `DEBUG`：缓存故障期间每个请求都会走到这里，故障本身由缓存报告。`check` 无副作用，`check` 与 `record_failure` 的这些边界只会少计、不会多计。`record_success` 尽力而为：它用一次非原子的 `delete_many` 删除，失败或取消后桶可能未清除、部分清除或已清除；残留的失败仍会计数，账号主人之后输错密码可能比完整重置后更早进入退避。

## 本地密码验证入口（`credentials`）

`CredentialVerifier::verify` 是所有本地密码路径（Web 登录、Yggdrasil `authenticate`、WebDAV Basic Auth、external-auth 按密码绑定）的唯一入口（#152），顺序由 API 决定，产品写不出错误的顺序。一个 verifier 服务一种标识符：`CredentialVerifier<P>` 的 `P: IdentifierParser` 决定提交的标识符怎么解析，用户名或邮箱登录用 `UsernamePolicy`（解析为 `LoginIdentifier`），WebDAV 账号这类独立命名空间用产品自己的解析器（解析为 `ExactIdentifier`，见下）。`credentials` 隐含 `password`，带上登录失败退避，不需要 JWT：

```toml
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["accounts"] }
```

```rust
use aster_forge_auth::credentials::{CredentialAttempt, CredentialIdentifier, CredentialOutcome, CredentialVerifier, LoginBackoff};
use aster_forge_validation::identity::username::UsernamePolicy;

// 启动时：复用产品的 PasswordHashRuntime 与 LoginBackoff（关闭限流时用 LoginBackoff::disabled()）。
let verifier = CredentialVerifier::new(password_hash_runtime, backoff, UsernamePolicy::ASCII_4_TO_16).await?;

// 请求里：source 是请求的 ClientAddress（aster_forge_middleware::client_ip），不是 IpAddr。
let attempt = CredentialAttempt { identifier, password, source: *client };
match verifier.verify(attempt, |identifier| repo.find_by_login(identifier.login_key())).await? {
    CredentialOutcome::Accepted(accepted) => {
        // 密码已匹配，凭据对产品不透明：只有 admit 能交出账号。产品自己的检查写在它的
        // LoginStore::refusal 里；放行了才在旧 hash 过时的时候重新哈希并写回。
        match verifier.admit(accepted, &store).await? {
            Admission::Admitted(admitted) => { /* admitted.into_account()，或 FirstFactor::password(&admitted) */ }
            Admission::Refused(refusal) => { /* 什么都没哈希、没写；与密码错同样处理 */ }
        }
    }
    CredentialOutcome::Rejected(rejection) => {
        // 所有拒绝映射到同一个响应；rejection.reason() 只给审计和指标。
    }
    CredentialOutcome::Backoff { retry_after_seconds } => { /* 429 + Retry-After */ }
}
```

- **顺序**：(1) 提交的标识符由 verifier 的 `IdentifierParser` 解析：`UsernamePolicy`（产品唯一的那一个）解析为 `LoginIdentifier`（含 `@` 按邮箱，否则按用户名），产品的精确解析器解析为 `ExactIdentifier`；(2) 用解析出的标识符 + 来源检查 `LoginBackoff`，再从这个标识符的尝试桶取一次，被退避或桶空的尝试不 lookup、不哈希、不记录；(3) 调用产品 lookup；(4) 排队取得**一个**哈希许可，完成一次密码验证（没有账号、账号没有本地密码或存储的 hash 不可用时对 dummy hash 验证，dummy 在构造时用同一个 `PasswordHashRuntime` 的策略哈希随机值生成）；(5) 验证完成后再次检查退避：并发突发中的尝试如果在等待哈希预算期间桶已进入退避，返回 `Backoff` 而不是这次校验的结果，也不记录；(6) 密码匹配后给出 `Accepted(VerifiedCredential)`，产品只能读 `account()` 做自己的检查，账号状态在密码匹配之前不可观察；(7) 账号只经 `CredentialVerifier::admit` 交出（见下面的「放行」）。
- **第二次检查是事后约束**：在第一次失败被记录前全部完成第二次检查的并发请求仍各自得到结果。需要严格上限时，按桶串行处理（例如在账号行锁内）。
- **工作量**：空的、超长的或无法解析的标识符（上限 512 字节 `DEFAULT_MAX_IDENTIFIER_BYTES`，含边界）不检查退避、不 lookup、不哈希、不记录：没有任何账号能匹配它，能否解析只取决于公开规则而不取决于已存账号，所以快速拒绝不泄露信息，也不需要为它单独开一个退避桶。退避时什么都不做。空的或超长的密码（上限 1024 字节 `DEFAULT_MAX_PASSWORD_BYTES`）不 lookup、不哈希，记录一次失败。其他所有情况（未知账号、无本地密码、不可用的 hash、密码错或对）恰好排队取得一个哈希许可，使用排队语义，不用 `try_verify_password`。
- **记录**：已解析标识符的每个拒绝恰好记录一次失败，包括未知账号；接受记录成功（在产品的状态检查之前）。密码正确后的状态拒绝不记录失败。
- **类型**：`CredentialRejection` 不透明，只有审计用的 `reason()`（`CredentialRejectionReason`）。只有 `Backoff` 可区分（429），未知账号同样会退避，因此不泄露账号是否存在。
- **账号匹配**：`CredentialAccount::login_key()` 返回查找匹配到的存储值（用户名、邮箱或账号名列），verifier 与标识符的 `login_key()`（`LoginIdentifier` 的规范键、`ExactIdentifier` 的原样值）逐字节比较，不一致按未知账号处理（仍做 dummy 哈希）。产品列的排序规则比字节宽（大小写或重音不敏感）时，变体也进不了别的账号的退避桶。
- **不可用的存储 hash**：存储的 hash 为空、损坏、是 bcrypt 等旧格式、过长或超出验证上限时，在**同一个许可、同一个 blocking 任务**里改验 dummy，记录警告并拒绝为 `UnusableStoredHash`，计入退避。它与未知账号一样只排队一次，紧张的哈希预算也无法区分二者。
- **错误**：`CredentialError::Lookup(E)` 把产品错误作为 `source` 原样携带，`CredentialError::PasswordWork` 表示哈希无法执行（worker 关闭或失败）；两者的 `Display` 都是固定文本，不转发驱动或库的消息。两者都不记录退避。在密码哈希完成前取消 future 不记录任何东西，阻塞哈希仍在自己的许可上跑完；在记录阶段取消与退避自身的 `record_failure` / `record_success` 相同。
- **已接受的剩余风险**：dummy hash 使用当前策略；仍保存旧参数的账号用它自己的参数验证（不额外再算一次 dummy），已存在账号与未知账号的耗时会有可测差异，差异大小取决于参数差距。下次被放行的登录（`admit`）会把账号升级到当前策略，差异随之收敛。这一行为由测试固定，修改时同步修改本说明。
- **放行（#801，breaking）**：`CredentialVerifier::admit(accepted, &store)` 是从已接受的凭据拿到账号的唯一途径（`into_account()`、`needs_rehash()` 和公开的 `AccountStore::rehash` 都已删除，跳过这一步的产品编译不过）。已接受的凭据（`VerifiedCredential`）对产品不透明，没有读账号的方法。`store` 实现 `LoginStore<A>`：`refusal(&account)`（返回 `Send` future，可以做 I/O，比如 Drive WebDAV 查工作区授权）用这个账号的登录规则加上产品自己的全部检查判断放行（返回 `Some(refusal)` 即拒绝），`replace_hash(&account, &new)` 在存储的 hash 仍是 lookup 读到的那个时换成新 hash，否则什么都不写。Forge 账号的产品要加自己的检查时，包一层 `AccountStore` 实现自己的 `LoginStore`。`admit` 先问 `refusal`：拒绝时直接返回 `Admission::Refused`，**不哈希、不写**，被拒账号的正确密码与错误密码耗时相同（所有检查都在哈希之前）；放行时，若存储的 hash 用的是过时参数，用 verifier 的 runtime 把**刚刚验证通过的那个密码**重新哈希（密码只在需要 rehash 时以 `Zeroizing` 留在凭据里，产品不再传一次，所以不可能把没验证过的字符串存成密码），经 `replace_hash` 写回，然后返回 `Admission::Admitted(Admitted)`（`account()`、`identifier()`、`into_account()`）。升级失败（哈希或写回出错）只记一条 WARN（只有类别），登录照常放行，下次放行的登录再试；`admit` 只在 `refusal` 出错时返回错误。Forge 的账号用 `AccountStore`：规则就是加锁登录的规则（`lock_first_factor` 用的 lifecycle `Event::SignIn`），在锁外按账号当前读到的状态判断，拒绝是 lifecycle 的 `Reason`：`find_login_in` 本来就找不到不能登录的账号，所以登录实际遇到的拒绝是 access review 待完成（`AccessReviewInProgress`）；锁下照旧再判断一次，中间状态变了最多多算一次哈希。密码第一因子只能由放行的登录得到：`FirstFactor::password(&admitted)`。产品自己表里的账号（Drive 的 WebDAV 账号）由产品为自己的存储实现 `LoginStore`，同样经 `admit`。
- **新密码（#736）**：账号的密码只能设成 `NewPasswordHash`，只有 `CredentialVerifier::hash_new_password(password)`（feature `accounts`）造得出（测试另有 `accounts::test_support::new_password_hash`）：注册（`NewRegistration`）、管理员和命令行建号（`NewAccount`）、临时密码、重置、改密、接受邀请（`accept_invitation_in`）都收它，没有哪条路径能跳过检查。它按 verifier 的 `PasswordPolicy`（`credentials`）检查：先是 Forge 的底线，始终生效、不能关闭：8 到 128 个可打印 ASCII 字符（`0x20` 空格到 `0x7E`，47 2026-12-12 定；控制字符和 ASCII 以外的字符，比如中文，一律拒绝；不去空白；长度就是字节数，远在登录读取的 1024 字节上限之内）；再是产品的规则（复杂度由产品决定），启动时用 `CredentialVerifier::with_password_rule(fn(&str) -> Result<(), PasswordRuleViolation>)` 给一次，默认没有。通过才在锁外哈希原样输入；拒绝是 `NewPasswordError::Rejected(PasswordRejected)`，`PasswordRejected::Floor { min, max }`（"the password must be 8 to 128 printable ASCII characters"）或 `PasswordRejected::Rule(violation)`（`violation.code()` 是产品自己的稳定代码，比如 `needs_digit`，由产品映射成文案和 i18n，不含密码）；哈希失败是 `NewPasswordError::Work`。哈希和验证都用原样输入；登录不套用任何规则，规则之前设的已存密码（含非 ASCII、超过 128 个字符）照常登录。请求预检和产品自己表里的密码（Drive 的 WebDAV 账号）只经 `verifier.password_policy().check(..)`，这是拿到底线加产品规则的唯一入口，不要自己另写一份检查；产品删掉自己按字节数的长度检查。改密时策略在验证当前密码（Argon2）之前检查。
- **精确标识符（`ExactIdentifier`，#379）**：WebDAV 账号等不是用户名也不是邮箱的账号名。`ExactIdentifier::new(namespace, value)` 只拒绝任何命名空间都不能安全保存的值：空值、超过 `MAX_EXACT_IDENTIFIER_BYTES`（255 字节）、含控制字符（`char::is_control`）或不可见的格式字符（Unicode Cf 类，如零宽空格、双向控制符，与用户名和邮箱解析一致），错误是 `identifier` 字段的 `ValidationError`，不带输入。值原样保存（可以含 `@`、`.`、空格和大小写），只通过 `CredentialIdentifier::login_key()` 读取（lookup 用的就是这个值），`Debug` 只显示命名空间。产品更严格的规则放在自己的 `IdentifierParser` 里、在构造之前检查（Drive 的 WebDAV 账号是 1–64 字节、不含空格和 `:` 的可见 ASCII `0x21–0x7e`，RFC 7617）。通过原始输入检查（非空、不超过标识符上限 `DEFAULT_MAX_IDENTIFIER_BYTES`，否则是 `InvalidInput`）之后被解析器拒绝的输入，与其他无法解析的标识符一样是 `MalformedIdentifier`；两者都不碰退避桶、不 lookup、不哈希：

  ```rust
  use aster_forge_auth::credentials::{CredentialIdentifier, CredentialVerifier, ExactIdentifier, IdentifierParser};

  #[derive(Debug, Clone, Copy)]
  struct WebdavAccounts;

  impl IdentifierParser for WebdavAccounts {
      type Identifier = ExactIdentifier;
      fn parse_identifier(&self, submitted: &str) -> Option<ExactIdentifier> {
          if !webdav_username_is_valid(submitted) {
              return None;
          }
          ExactIdentifier::new(WEBDAV_ACCOUNTS, submitted).ok()
      }
  }

  let webdav = CredentialVerifier::new(password_hash_runtime.clone(), backoff.clone(), WebdavAccounts).await?;
  webdav.verify(attempt, |account| repo.find_webdav_account(account.login_key())).await?;
  ```

  同时有两种标识符的产品建两个 verifier，可以共用一个 `LoginBackoff`（不同类型、不同命名空间不会共用桶）。退避、哈希许可、rehash 与 `LoginIdentifier` 完全相同。
- **接入前提**：不符合当前 `UsernamePolicy` 的历史用户名无法再用用户名登录（解析失败即拒绝），产品接入前要先迁移这类用户名或让用户改用邮箱登录。
- **产品保留**：用户名策略的取值、账号实体、状态规则、MFA、会话、错误码和审计事件。共享静态凭据（例如 metrics Basic Auth）不走这里。

## 账号与锁序

`AccountId(i64)` 是账号的 id（不带 feature），即 Forge 账号表（`ACCOUNTS_TABLE`，`accounts` feature，见下一节）的 `id`。Forge 拥有的 auth 表都存这个 id；MFA 和外部身份表对它有 `ON DELETE RESTRICT` 外键，它们的迁移集合因此 `requires(ACCOUNTS_DOMAIN)`。`accounts::ACCOUNTS_DOMAIN` 和 `ACCOUNTS_TABLE` 都要 `accounts` feature（原来的 `store` 已并入 `accounts`）。

`AccountPublicId` 是账号的公开身份，也是唯一的 JWT subject（不带 feature）：随机 UUID v4，存在产品 `users` 表自己的列里（服务端用 `AccountPublicId::generate()` 生成、唯一、不再修改），产品把它解析回自己的 `AccountId`。两者之间没有任何转换，公开 id 也不从内部 id 推导。它是身份而不是凭据，知道它不授予任何权限。从字符串只接受规范形式（`FromStr`），从产品的 UUID 列读出时用 `TryFrom<Uuid>`，两者都只接受 v4，错误是 `AccountPublicIdError::{NotCanonical, NotVersion4}`。账号表之后移入 Forge 时（#230 第 2 阶段），这一列原样导入。

`AuthTxn<'t, Stage, Holder = AccountHeld>`（feature `accounts`）是 auth 写入全局锁序的见证：

**（open →）account → flow → mfa → cooldown → token → provider → identity**

`Provider` 阶段是产品的外部登录 provider 行：`aster_forge_external_auth` 的登录内核在身份行之前把它锁住（共享锁）并重读，所以一次登录和对 provider 的修改不会互相错过（G1）。

```toml
[dependencies]
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["accounts"] }
```

`accounts` 不选数据库 TLS 后端，由产品在 `aster_forge_db` 上选一次。

这一节写给 Forge 的维护者：阶段是 Forge 内部的机制，产品代码从不写阶段类型，也不调用 `advance`（#704）。产品调用的入口按产品手里的样子接收见证（`lock_first_factor`、`lock_session` 给的），自己推进；hook 只拿 `TransactionRef`。产品自己的 SQL 在账号锁之后锁自己的行：

```rust
use aster_forge_auth::AuthConnection;
use aster_forge_db::transaction::with_transaction;

let value = with_transaction(&AuthConnection::new(&db), async |auth| {
    let AccountLock::Held(held) = accounts.lock(auth, account).await? else { // SELECT … FOR UPDATE
        return Ok(None);
    };
    // 产品自己的行，在账号锁之后；之后的阶段由接收这个见证的 Forge 入口自己推进
    lock_login_flow(&held.auth().transaction(), &flow_token).await?;
    Ok(Some(value))
})
.await?;
```

- **唯一入口**：把 `AuthConnection::new(&db)` 传给 `aster_forge_db` 的事务边界（`with_transaction`、`with_transaction_effects` 和它们的 retry 形式，#477），回调拿到的就是 `stage::Open` 的见证，提交、回滚、重试和错误语义都是那个边界自己的。需要提交副作用的 auth 写入（例如删账号时让缓存失效）直接用 `with_transaction_effects`；重试时每次尝试都是新的见证。见证只能从边界在连接上刚开的事务（`Fresh<'_, DatabaseConnection>`）打开一次，所以产品手里的事务、savepoint 或同一事务的第二份都建不了见证。
- **只往前**：只有 `accounts::AccountStore` 的锁（feature `accounts`，见下一节）能进入 `stage::Account`（holder 变为 `AccountHeld`）：它锁住账号表里那一行，见证记下的就是它锁的账号。产品不能自己声明持有某个账号。匿名流程（例如按地址申请重置密码）从 `Open` 直接往后走，不持有账号。之后只能按值 `advance::<Next>()` 往后走或停在原阶段（`Precedes` 每个正向阶段对一个 impl，外加每个阶段对自己，sealed；停在原阶段让 `confirm_totp_in` 还回的 `Mfa` 见证能接着 `replace_recovery_codes_in`），`advance` 只给 Forge 的 store 和它们的测试用，产品调用的入口自己推进（#704）。见证不是 `Clone`/`Copy`，留不住较早的阶段。每个 store 方法要求自己那一阶段，需要账号的还要求 `AccountHeld`。
- **借出的事务**：`transaction()` 按值返回 `aster_forge_db::transaction::TransactionRef`（`Copy`，#404：先 `let txn = auth.transaction();` 再传 `&txn`，经它拿到的锁见证借用的是这个局部拷贝，阶段推进之后仍可用），只能执行语句和查询，没有 `begin`（savepoint）、`commit`、`rollback`，也不是原始的 `DatabaseTransaction`。事务何时结束只由开启它的边界决定。它是 `InTransaction`，所以其他领域的 `_in` 方法（例如 `AuditLogStore::create_in`、`MailOutboxStore::create_in`）可以直接接收它，审计行和待发邮件随 auth 写入一起提交或回滚。
- **生命周期**：见证借用回调的事务，离不开回调。

Forge 的 store（都要求阶段见证）因此在事务里不可能先锁较后阶段再锁较早阶段，Forge 在事务里的写入和回调结果一起提交或回滚。构造见证、往回走、复制较早阶段、借出的事务开 savepoint、拿到原始事务、把见证带出回调，都有 compile-fail 文档测试。见证约束的是接受它的 store API，看不到产品通过 `transaction()` 执行的自有 SQL：这些 SQL 仍须自己遵守全局锁序（先由 Forge 锁账号行，产品在它之后锁自己的行，之后不再锁更早的东西），产品也要保证锁的是正确的账号行；经它执行的事务控制 SQL（`SAVEPOINT`、`ROLLBACK TO`）不在契约内。

两次事务调用是两个连接上的两个事务：锁序只在各自内部成立，一个请求里嵌套调用并锁同一行会等自己。一个请求的 auth 写入放在一次调用里。

**锁序之外的等待**（`AuthTxn` 文档的“Waits outside the order”是同一份清单）：锁序管的是 store 有意加的锁。下面这些路径在持有账号锁时，还会等用户名保留或别的账号行，锁序不给它们排位置：

- 管理员建号（`create_account_in` 带 `Actor::Session`）：锁着操作者的账号认领新名字的保留；插入被拒时对占着名字或地址的账号加共享锁读（MySQL 上被拒的插入本身就锁那一行）。
- 外部登录建号（回调和邮件步骤）：名字被占后留着那次锁住的东西（名字的认领，或对占用账号的共享锁），再认领下一个候选名。
- 管理员改名（`AdminChange::Rename`）：锁着目标和操作者认领新名字的保留，并对占着名字的账号加共享锁读。
- 新地址（邮箱变更确认、`AdminChange::Email`）：锁着账号，对占着地址的账号加共享锁读。

它们都可能和守锁序的事务成环：先锁较小的 id 再锁本账号的事务（`lock_for_admin`），或持有过期保留再等它名字的账号的注册维护（`delete_unactivated`）。数据库打破这个环（PostgreSQL 在 deadlock_timeout 后，MySQL 立即；SQLite 的 `BEGIN IMMEDIATE` 一次只有一个写者，不会成环），被选中的一方得到可重试的错误（`DbError::is_retryable`，经 `AccountStoreError::is_retryable` 或 `FlowError::is_retryable`），重跑事务即可；维护的释放在时限内重试，剩下的留给下一轮。只有这些；新增这类等待要先加进这份清单。钉住它的测试：`a_creation_meeting_the_release_of_its_name_is_retryable`、`a_creation_meeting_an_administrators_lock_is_retryable`（PostgreSQL、MySQL）。

## 账号表（`accounts`）

`accounts` feature（账号内核，也带锁序见证）提供 Forge 拥有的账号表 `aster_forge_auth_accounts` 和它的 `AccountStore`，domain 是 `ACCOUNTS_DOMAIN`（`com.astercosm.forge.auth.accounts`），独立于 token 与 cooldown 的 `com.astercosm.forge.auth`：用账号的产品不会多出验证 token 表，只用验证 token 的产品也不会多出账号表。产品的角色、配额、显示名等仍在产品自己的资料表里，主键引用账号的 `id`（RFC 0001 的公开键）。

只使用账号的运行时组件用 `features = ["accounts"]`，跑迁移的组件用 `features = ["accounts", "migrations"]`：

```rust
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::sessions::{Recency, SessionLock};
use aster_forge_auth::sign_in::SignInLock;
use aster_forge_auth::sign_in::SecondFactorInput;
use aster_forge_auth::sign_in::SignInDecision;
use aster_forge_db::schema::ForgeStore as _; // AccountStore::connect

// 启动时
let forge = ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations());
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
let accounts = AccountStore::connect(&ready, ())?;

// 签发会话：密码、passkey 和第二因子流程最后都走到这里
let issued = with_transaction(&AuthConnection::new(&db), async |auth| {
    let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &first_factor).await? else {
        return Ok(SignIn::Refused);
    };
    // 产品自己的行（如果有）在账号锁之后，经 `pending.auth().transaction()`；邮件验证码是否可用由产品的 hook 回答
    let email_codes = flows.email_codes_in(&pending, &context).await?;
    let signed_in = match mfa.second_factor_in(pending, input, &budget, &email_codes).await? {
        SignInDecision::Completed(signed_in) => signed_in,
        SignInDecision::SecondFactorNeeded => return Ok(SignIn::AskForTheCode),
        SignInDecision::Rejected => return Ok(SignIn::WrongCode),
        SignInDecision::Limited { retry_after } => return Ok(SignIn::Limited(retry_after)),
    };
    let (held, issued) = sessions.issue_in(signed_in, lifetimes).await?;
    insert_session_extras(&held.auth().transaction(), issued.session(), &client).await?;
    Ok(SignIn::Issued(issued.into_tokens()))
})
.await?;

// 已登录用户添加 passkey：在账号锁下插入
let added = with_transaction(&AuthConnection::new(&db), async |auth| {
    let SessionLock::Held(held) = accounts.lock_session(auth, &session, Recency::Recent).await? else {
        return Ok(AddPasskey::SignInAgain);
    };
    insert_passkey(&held, &credential).await // 仓储函数接受 HeldSession
})
.await?;
```

- **先查找，事务里先加锁**：按用户名、地址或 token 的 `sub` 查账号（`find_in`、`find_public_in`、`find_login_in`）放在事务之外；事务里 store 的锁是第一条语句，判断用锁下读到的行（`Held::account`）。`lock`、`lock_first_factor`、`lock_session` 和建号只接受 `AuthTxn<'_, Open, NoAccount>`，返回的 `Held` 带着锁序见证和那一行，只有 store 能造出来，离不开事务回调。时钟在锁之后读一次（`Held::locked_at`）。
- **锁**：`lock(auth, id)` 是 `Held` 或 `NotFound`，给没有会话授权的工作用（产品自己的 token 刷新在锁下再检查一次旧 token、系统任务）。`lock_first_factor(auth, &FirstFactor)` 在账号可以登录（`active`，且不在等待激活或认领）并且会话版本仍是因子通过时的版本时是 `Pending`，否则 `Refused`；账号的访问复查到期、而因子不是重置给出的（密码、passkey、外部 provider）时是 `AccessReviewInProgress`，什么都不写（见"结束访问复查"）。生命周期给出登录不会遇到的拒绝理由时是 `AccountStoreError::LifecycleMismatch`（Forge 的 bug）。`lock_session(auth, &proof, Recency)` 在锁下判断会话：版本变了、账号不能再登录、或者要求 `Recent` 而登录时间与锁后读到的时钟相差超过 `RECENT_SIGN_IN`（10 分钟，两个方向都算，容许实例间的时钟偏差；窗口在本机时钟上总是到 `signed_in_at + 10 分钟` 为止，所以别的实例时钟走快时，最长约 20 分钟真实时间内仍算 recent）时是 `SignInAgain`。`proof` 是三种证明之一（密封 trait `SessionKind`）。
- **第二因子由内核把关**：`lock_first_factor` 给出的 `PendingSignIn` 不让任何人登录（`must_use`，不能 `Clone`；产品经 `pending.auth().transaction()` 在账号锁之后锁自己的行）。只有同一把账号锁下的第二因子步骤才把它变成 `SignedIn`：`MfaStore::second_factor_in(pending, SecondFactorInput, &budget, &EmailCodes)`（`SignInDecision`：`Completed`、`SecondFactorNeeded`、`Rejected`、`Limited`），没有第二因子的产品用 `NoSecondFactors::sign_in`（`NoSecondFactors::connect` 查数据库目录，Forge 的第二因子表存在就拒绝，不管组件验证了哪些表；它只在启动时判断一次，所以启用第二因子要重启所有组件）。有 TOTP 的账号在密码或只验证在场的 passkey 之后还要验证码或恢复码；带用户验证的 passkey（`PasskeyVerification::UserVerified`）算两个因子，这是产品的说法：Forge 不验证 WebAuthn 断言（#529）。签发会话只接受 `SignedIn`（`Sessions::issue_in`），产品没有别的签发入口。这个保证覆盖 TOTP、恢复码和邮件验证码（见"邮件验证码"，K6b）。丢掉 `PendingSignIn` 什么也不完成。
- **两次请求之间的登录（pending sign-in）**：有 TOTP 的账号只给了第一因子时，`MfaStore::second_factor_in` 在同一事务里写一行 `aster_forge_auth_pending_sign_ins`，回答 `SignInDecision::SecondFactorNeeded(PendingToken)`。`PendingToken` 有 `id()`（产品的附加信息表按它存回跳路径、地址、user agent、浏览器绑定，外键 `ON DELETE CASCADE`，启动检查覆盖这张表）和 `cookie()`（一个 `CookieIntent`：名字 `[__Host-]<前缀>-pending-sign-in-<id>`（`<前缀>` 是产品的 `CookiePrefix`，这个请求是 HTTPS 时带 `__Host-`）、值是 token（32 个小写十六进制字符）、`Max-Age` 是 `PENDING_SIGN_IN_LIFETIME`，都由 Forge 定；产品用 `CookieTransport::render` 写成 `Set-Cookie` 头，token 不经过产品代码，也不放 URL 或请求体；Forge 只存 SHA-256，#729）。第二次请求先在事务之外用 `sessions.find_pending(CookieHeaders::new(&cookie_headers, transport))` 从请求原样的 `Cookie` 头里读这种 cookie（最新的 8 个，从新到旧），按 hash 查行（不加锁，得到 `PendingLookup`）。结束这次登录的回答自己带着清掉这个 cookie 的 intent，产品不用另外取：`ContinuedLock::SignInAgain(intent)`、`SignInDecision::SignInAgain(intent)`，以及完成时的 `Completed(Answered<SignedIn>)`（`cookies` 里是清除），再在事务里调用 `accounts.continue_sign_in(auth, &found)`：第一条语句就是锁账号（版本必须还是第一因子通过时的版本、账号还能登录），再在 `Flow` 阶段按主键锁行并再检查一次（token 的 hash、账号、版本、未过期）。"在外面查、在里面先锁"和 refresh、bearer 一样。以下情况是 `ContinuedLock::SignInAgain`：行已经没了（另一个请求完成了它，token 只能用一次；作为超出 `PENDING_SIGN_INS_KEPT` 的最旧一行被删；被清理）、过期（`PENDING_SIGN_IN_LIFETIME`，5 分钟）、中间改过密码或"退出所有设备"、账号不能登录。后三种情况这一行再也不能完成，会在同一事务里连同产品的附加信息一起删掉（提交事务，之后这个 token 什么也查不到）。产品按 `pending_id()` 读自己的附加信息，再把验证码交给 `second_factor_in`：只有账号仍有效的 TOTP 的验证码（或恢复码）能完成，完成时删掉这一行；验证码错误或额度用尽时这一行留着，可以再试，尝试次数只由账号的 `SecondFactorBudget` 限制；账号在两次请求之间没了 TOTP 时回答 `SignInDecision::SignInAgain`，不扣额度，同时删掉这一行（重新登录就不再需要验证码）。pending 的 id 不是秘密，只用来关联产品的附加信息和日志，永远不能代替 token；只有 token 能继续登录。每个账号最多留 `PENDING_SIGN_INS_KEPT`（5）行，再开一个就删掉最旧的。`FirstFactor::from_mfa_flow` 已删除。过期的行由 `sessions.delete_expired` 一起清理。
- **先看这个账号怎么确认（#1013）**：`AccountFlows::reverify_methods(&account) -> Result<ReverifyMethods, FlowError<_>>` 回答账号能否原地确认、先给哪种方式：`ReverifyMethods::{Password, Passkey, Totp, ProviderOnly, Unavailable}`，`confirms_in_place()` 判断前三种。优先级：生效的 TOTP 最先（验证码单独就能确认，不管账号还有别的什么；feature `mfa` 时读 `MfaStore::status`）→ 密码登录开着时的本地密码 → 产品在 `AccountHooks::has_passkey(account)`（无锁的提示性读；passkey 归产品，Forge 不验 WebAuthn 也不持 passkey 行）里报的 passkey → feature `external` 下账号有外置身份时 `ProviderOnly` → 都没有是 `Unavailable`。`ProviderOnly` 表示纯外置账号没有可填的原地确认因子：产品不要弹确认表单，直接引导用户重新用关联的 provider 登录（`ExternalFlows::start_login`）；10 分钟 recency 规则不变。不开锁、不改任何状态，只是提示；确认和动作仍按各自的锁下检查判断。
- **在原地确认身份**：要求 `Recent` 的操作得到 `SignInAgain` 时，产品先用上一项的 `reverify_methods` 看有没有原地因子，有则在原页面显示“确认是你”，不登出、不换 token。`reverify(auth, &SessionProof)` 在账号锁下检查会话仍有效（版本是当前版本、账号还能登录），是 `ReverifyLock::Pending`，否则 `SignInAgain`，什么都不写。接着用户给出的 `ReverifyInput` 由第二因子步骤（`MfaStore::second_factor_in` 或 `NoSecondFactors::sign_in`）在同一把锁下判断：有效的会话已经算一个因子，所以有 TOTP 的账号只用验证码（先扣一次尝试额度）或带用户验证的 passkey 确认，只给密码是 `SecondFactorNeeded`（让用户输入验证码），恢复码不接受（它是给丢了设备用的：退出后用恢复码登录）；没有第二因子的账号用密码（经 `CredentialVerifier`，带退避）或 passkey 确认，验证码不接受。只有这一步给出 `Reverified`（不能 `Clone`，`must_use`）。这一步已经把新的登录时间（锁后读到的时钟）写进这个会话的行；`Reverified` 给出锁（`held()`、`into_held()`）、会话（`session()`）和这个时间（`signed_in_at()`），产品不再写会话行。会话版本不动，所有会话都还有效。
- **先看会话是否近期（#861）**：`Sessions::live` 给出的 `LiveRequest`（也就是 `BrowserSessions::authenticate` 的 `BrowserAuth::Cookie`、`BrowserAuth::Bearer`）带 `recent_until() -> Option<DateTime<Utc>>`：会话还算近期时是 `Some(登录时间 + RECENT_SIGN_IN)`，不再算时是 `None`。它由 `live` 已经读到的会话行和已经读过的时钟算出，不多一次查询；判断规则和 `lock_session` 相同（登录时间与本机时钟相差不超过 `RECENT_SIGN_IN`，两个方向都算，窗口总是到 `signed_in_at + 10 分钟` 为止）。它只用于显示：不加锁读，时钟也不加锁读（同一请求里 `live` 判断会话是否有效用的就是这次读数），操作仍在账号锁下、按锁后读到的时钟再判断一次，所以在中间过了窗口的操作照样回答 `SignInAgain`。要和服务器的时间比较，浏览器的时钟可能和两者都不一样：产品在同一个回答里带上服务器的当前时间（或直接给剩余秒数），前端按它判断。产品推荐的流程：
  1. 打开要求 `Recent` 的表单（添加 passkey、关联登录方式、修改邮箱）之前，先看 `recent_until`（产品把它放进自己的"当前用户"回答，例如 Ygg 的 `/auth/me`）：是 `None` 或快到了，就先看 `reverify_methods`：是原地因子就在原页面显示"确认是你"（`reverify`，见上），确认之后再打开表单；是 `ProviderOnly` 就提示用户重新用 provider 登录（`ExternalFlows::start_login`），不显示填不了的确认表单；
  2. 提交操作。操作仍回答 `SignInAgain` 时（窗口在中间过去了），按同样规则再确认一次然后重试一次；
  3. 只有 `reverify` 本身回答 `SignInAgain`（会话已结束、账号已不能登录、版本变了）时，才让用户重新登录。

  修改自己的密码不要求近期登录，不用先确认：有 TOTP 的账号在同一个表单里填验证码（见"修改自己的密码"）。
- **证明**：`FirstFactor` 只用于开始登录（`password(&VerifiedCredential)`、`passkey(&Account, PasskeyVerification)`，后者传验证断言之前读到的账号，期间结束的会话会被发现；删除 passkey 不结束会话，所以要在账号锁下再查一次 passkey 行）。已登录用户做的事要 `SessionProof`：只能从 `Sessions::live` 的结果造出来（访问 token、会话行仍有效、版本是当前版本），而且会话没有 restriction。`PasswordChangeProof` 另外接受 `Restriction::MustChangePassword`，`AccessReviewProof` 另外接受 `Restriction::ReviewAccess`（密码重置后复查页面用的会话；复查页面的删除在它的锁下做，结束复查只经 `AccountFlows::finish_access_review`，这个会话接续到新版本：不受限，还要改密码时是 `MustChangePassword`）。三者的登录时间都取 Forge 会话行里的登录时间（签发会话时写入，用户在原会话里再次确认身份时更新，会话版本和 token 都不变），不用每次刷新都会更新的 `iat`；会话已结束或账号已不能登录时 `live` 是 `None`，三者都造不出来。受限会话只能造出它的 restriction 允许的那种证明，所以改密码会话只能用 `PasswordChangeProof` 加锁。给登录的人加访问途径（passkey、应用密码、WebDAV 账号）用 `Recent`，分享等用 `Any`，都在账号锁下插入。证明按请求从 `Sessions::live` 现造，不要留着用（后台任务、WebSocket 状态、重试）；留着的证明在 `lock_session` 下也会再锁住并读一次自己的会话行，单独登出的会话是 `SignInAgain`。
- **创建**：账号只经账号流程创建（#709）：管理员或服务器命令行用 `AccountFlows::create_account_in`（见“管理员操作”），注册用 `register_in`，外部登录由 provider 建号；邀请（#683）也走同一个内部写入。它们共用 store 里唯一的写入（crate 私有的 `create_row`），产品没有绕过流程（密码登录开关、审计）的公开建号入口；`accounts::test_support::create_account`（feature `test-support`，release 构建拒绝）只给没有账号流程的测试用。写入先在用户名保留表 `aster_forge_auth_username_holds` 里认领用户名（一次 upsert，锁住这一行，同名的并发创建要等它；仍在保留期的用户名直接回答 `UsernameTaken`），然后插入账号，由插入判定（`insert_locked`）：插入前先用共享锁读名字和地址，被占就不插入（MySQL 上被拒的插入会在唯一索引上锁住被占的项和它前面的间隙，直到事务结束，让名字或地址排在那个间隙里的无关建号一直等它，#663），没读到也照样插入、由插入回答；返回锁住的新账号（`Created::Held(NewlyCreated)`，只有创建能给出的见证），或者 `UsernameTaken`（任何账号，包括已删除的，或者保留中的用户名）、`EmailTaken(TakenAddress)`（存活账号）；两者都被占时报告用户名。被拒时除了认领留下的占位行什么都没写。插入被拒、名字和地址却都没被占时，被占的是 store 生成的键（PostgreSQL 上落后于显式写入 id 的序列，或公开 id），换新的键再试一次，仍被拒是可重试的 `GeneratedKeyTaken`，不会报成名字或地址被占。一个事务只建一次号：被拒会消耗见证，事务还持有认领和占着名字或地址的那个账号的行，之后只能执行产品自己的 SQL 或保留用户名，要尽快结束；换个候选名要开新事务。
- **注册窗口**：`flows::RegistrationWindow`（10 分钟到 30 天）是注册等待激活的时长，属于账号流程的策略（`FlowPolicy::with_registration_window`，默认 `DEFAULT_REGISTRATION_WINDOW` 一天），`AccountStore` 没有自己的配置（`AccountStore::connect(&ready, ())`）。每次注册读当时策略里的窗口，所以 `AccountFlows::set_policy` 改了它，下一次注册就用新值；已经注册的账号和保留留着注册时写下的截止时间（#681）。用户名保留和清理从未激活的账号都用同一个截止时间，地址空闲和被占用在整个窗口里看起来一样。
- **登录只看能登录的账号**（47，2026-12-09）：`find_login_in` 是登录的查找，只返回能登录的账号；待激活或停用的账号在这里和不存在的名字一样：验证器跑假哈希（从不验它自己的哈希）、把失败计入退避、给同样的通用回答，所以正确的密码也不会给这种账号清零退避，登录分不出它和不存在的账号。产品在登录页常驻一句"还没激活？重新发送激活邮件"，任何情况都显示。
- **保留用户名**：待激活、地址已被占用的注册由 `AccountFlows::register_in`（注册唯一的入口；密码登录关闭时拒绝）把它认领的用户名保留到注册窗口结束（一次 update，并给出寄给地址主人的通知），再注册这个用户名和地址空闲时一样回答"用户名已被占用"。地址空闲、待激活的新账号也在同一个事务里把名字保留到同一个截止时间（同一个值、同样的算法），所以两种注册释放名字的方式只有一种：`AccountFlows::delete_unactivated` 删除过期的保留，账号从未激活时在同一个事务里一起删除账号（过期本身不释放名字）。保留不指向任何账号，也不存地址。用户名是否可用只由建号判断（只有它看得到保留）：产品不要另做"这个用户名可用吗"的查询接口，改名也同样先认领（待激活账号改名时一并移动保留）。没有窗口的账号的建号留下不保留任何名字的占位行，同一个维护任务另行删除。新账号的状态由 `NewAccount.status` 决定（注册、邀请和 provider 建号传 `active`；管理员或命令行可以直接建 `disabled`），会话版本 1。`create_account_in(auth, &Actor, NewAccount, ctx)` 只建 `Assumed` 的账号（管理员、命令行）；注册经 `register_in` 选 `flows::NewStanding`，只有 `AwaitingActivation` 和 `Assumed`：地址由它的主人证明，不由创建账号的代码证明。
- **写入**：`bump_session_version(&mut Held 或 AdminHeld)`（"退出所有设备"）在任意后续阶段推进版本，同时更新 `Held::account`；版本用尽时 `SessionVersionExhausted`，不回绕。被放行的登录换 hash（`LoginStore::replace_hash`，经 `CredentialVerifier::admit`）在事务外用一条语句写，只在存储的 hash 仍是登录时读到的那个时才写，否则（密码已改、已移除、账号已删除，或登录本来就没有密码）什么也不写；会话保留。
- **删除只做标记**：账号行不删除（唯一的例外是注册后窗口内没有激活的账号，由 `delete_unactivated` 彻底删除，见下面的"从未激活的账号被删除"），`deleted_at` 标记已删除，id、公开 id 和用户名不再复用，地址立即释放。每个查找、锁和写入都只看存活账号。`any_ever_in` 回答"这里是否创建或导入过账号"，首次安装向导问它，不问存活账号数：它读 `aster_forge_auth_first_account` 的唯一一行（第一个账号的建号或导入在同一个事务里写入，永不删除），不读账号行，所以删除从未激活的最后一个账号也不会重新开放首次安装。删除本身是管理员操作 `delete_account_in`（见"删除账号"）。
- **管理员加锁**：`lock_for_admin(auth, &Actor, target, Recency)` 按 id 升序锁住操作者和目标（同一个账号只锁一次），作为事务的第一批语句（产品自己更早的锁除外）。`Actor::Session(&SessionProof)` 的会话在它自己的锁下判断，先于目标：会话结束、已不能登录，或者要求 `Recent` 而登录时间不在两把锁之后读到的时钟的 10 分钟内时是 `SignInAgain`，此时不透露目标是否存在；`Actor::Offline` 是服务器上的命令行，没有登录时间，不看 recency。目标不是存活账号时是 `NotFound`，被禁用的账号照样锁住。返回的 `AdminHeld<'t, S>` 和 `Held` 一样按值 `advance` 到后面的阶段，给出目标（`target()`，见证记下的就是它）、操作者的 id（`actor()`，仍被锁着，产品按它在同一事务里读角色）和 `auth()`。能不能做这个修改由产品在锁住的行上决定；所有管理写入都经过它，`bump_session_version` 接受 `Held` 和 `AdminHeld`（密封 trait `HoldsAccount`）。持有两个账号时，产品也按 id 升序锁它们的 profile 行，不锁别的账号的 profile 行。
- **清理已删除账号**：删除第二步是 Forge 的 `AccountPurge` 任务：每批一个事务、每批先用 crate 内部的 `lock_deleted` 锁住已删除的账号（存活或不存在的 id 是 `NotDeleted`，所以清理永远不会作用在存活账号上），再调产品的 `purge_deleted_in`，产品最后删自己的 profile 行；Forge 的账号行永远留着，清理做完后在最后一批的事务里写 `purged_at`。释放保留的用户名是管理员操作，见"删除账号"。`DeletedHeld` 给出 `DeletedAccount`（id、公开 id、保留的用户名、创建和删除时间，没有地址、hash 或会话）和见证，只有 store 造得出来（compile-fail 文档测试）。已删除的行里还留着存活账号的值（地址、地址状态、hash、`active`）时是 `CorruptRow`。
- **列表**：一边排序分页，另一边贡献一个账号 id 集合。按 Forge 的列排序（`AccountSortKey::{Id, Username, Email, Status, CreatedAt}`，id 作同方向的 tiebreak）时用 `page_in(conn, AccountPageQuery { filter, scope, order, limit, cursor })`：keyset 分页（只有游标，没有 offset），游标带着排序，换了排序是 `CursorOrderMismatch`，`limit` 是 `aster_forge_api::PageLimit`，超过 `PAGE_LIMIT_MAX`（100）时截到 100，返回 `AccountPage { items, unreadable, next_cursor }`，不计数。`AccountScope::ids(select, column)` 取产品自己 entity 的查询和其中的账号 id 列（例如 `Role::find().filter(role::Column::Role.eq("admin"))` 和 `role::Column::AccountId`），只会变成 `id IN (…)`，加在存活条件和筛选旁边，不能放宽到已删除账号，也不能改排序；子查询里不要带 `LIMIT`（MySQL 拒绝）。按产品自己的列排序（例如存储用量）时，产品查自己的表，条件里加 `filter.restrict(column)`（`column IN (SELECT id FROM 账号表 WHERE 存活 AND 筛选)`），再用 `find_many_in(conn, &ids)` 补上账号字段（返回 `AccountsRead { items, unreadable }`，按 id 排序，未知和已删除的 id 省略，超过绑定参数上限时分批）。计数、分页和产品自己的读取放在同一个 `with_read_snapshot` 里，结果才一致。用户名和地址的排序在 PostgreSQL 上跟随数据库的排序规则，在 SQLite 和 MySQL 上按字节。
- **列表的形状**（#708、#728）：auth 和 audit 的 store 列表都返回 `aster_forge_api::CursorPage<T, C> { items, total, limit, next_cursor }`，`total` 不随游标变化；`limit: PageLimit`（`aster_forge_api`，#818）超过这个列表的上限时截到上限，`cursor: Option<&游标>` 是上一页的 `next_cursor`。这些列表（`AuditLogStore::find_with_filters_cursor`、`ExternalIdentityStore::list_for_account`、`AccountStore::page_deleted`、邀请列表）都在 store 自己的连接上开一个只读快照读 `total` 和 `items`，两者一定一致。读不出来的行留在原位（`DeletedEntry::Unreadable`），不另放一个列表。唯一的例外是 `page_in`：它在产品的快照里、带产品的 scope 读，列表不一定显示总数，所以不计数，总数由 `count_in` 用同样的筛选和 scope 在同一个快照里另读（#504 定）。
- **筛选与计数**：`AccountFilter { status, standing: Option<StandingKind>, search: Option<AccountSearch> }`，`count_in(conn, &filter, scope)` 是唯一的计数，列表要显示总数时和 `page_in` 放在同一个 `with_read_snapshot` 里。`StandingKind` 是不带证明时间的 `EmailStanding`（`EmailStanding::kind()`），管理员按它筛选。`AccountSearch::username_or_email(term)` 和 `::username(term)` 做子串搜索：term 去掉首尾空白后按存储地址的方式折叠（`aster_forge_validation::email::fold_like_email`：组合字符、ASCII 字母转小写、其他字母保持原样，所以 `É` 不匹配 `é`），`%`、`_`、`\` 按字面匹配，空的或超过 254 字节是 `None`；没有搜索索引，扫描存活账号。
- **已删除账号和历史**：`page_deleted(limit, cursor: Option<&DeletedCursor>)` 按删除时间、id 降序列出已删除账号，返回 `CursorPage<DeletedEntry, DeletedCursor>`，`DeletedEntry::{Account(DeletedAccount), Unreadable(UnreadableAccount)}`，读不出来的行在原位（总数和这一页在一个只读快照里读；给管理员看已删除的账号，例如释放保留的用户名；已删除的行永久保留，这个列表不表示产品自己对账号的后续处理，产品要显示“正在清理”之类的状态时分页读自己的任务记录，名字从 `labels_in` 取），`labels_in(conn, &ids)` 给出存活和已删除账号的 `AccountLabel { id, public_id, username, deleted }`（放在 `AccountsRead` 里），审计、分享等历史记录显示名字时用，`Debug` 不显示用户名。
- **读不出的行**：store 不会写出的行（未知的状态或邮箱状态、坏的公开 id 等）在存活账号的列表和 `labels_in` 里被放到 `unreadable`（`UnreadableAccount { account, column }`），已删除账号的 `page_deleted` 则把它作为 `DeletedEntry::Unreadable` 留在原位（按删除时间、id 降序）；日志只记 id 和列名、不记值；其余行照常返回，分页越过它继续：游标保存最后一行在库里的排序值（`AccountSortValue::Status(String)`、`Email(Option<String>)`，没有地址的行升序排在最后），整页都读不出时也有位置。游标里可能是一个页面没有显示的用户名或地址，不该把它们给客户端看的产品先封装游标再发出。单个读取和加锁仍然返回 `CorruptRow`。
- **用户名**：`UsernamePolicy::new` 在编译期拒绝 `~` 和超过 `MAX_USERNAME_LEN`（64）个字符，所以任何 `Username` 都放得进 64 字符的列，`~` 开头的名字留给以后释放的已删除账号。
- **表**：`aster_forge_auth_accounts`：`id`（自增）、`public_id`、`username`、`email`（已删除时为 NULL）、`email_standing`、`email_proven_at`、`pending_email`、`password_hash`、`status`、`must_change_password`、`access_review_due`（`NOT NULL DEFAULT FALSE`）、`session_version`、`registration_expires_at`、`deleted_at`、`created_at`、`updated_at`。`public_id`、`username`、`email` 各有唯一索引，另有 `(deleted_at, created_at, id)` 和 `(deleted_at, status, created_at, id)` 两个列表索引；比较和唯一的列在 MySQL 上按字节比较（`ddl::binary_key`）。`aster_forge_auth_username_holds`：`username`（主键，按字节比较）、`held_until`（带索引，供维护用）。`accounts::migrations()` 的条目是 `com.astercosm.forge.auth.accounts/` 下的 `m20261208_000001_accounts`、`m20261209_000001_sessions`、`m20261209_000002_pending_sign_ins`、`m20261209_000003_username_holds` 和 `m20261210_000002_first_account`，每张表一个建表条目；发布前直接改这些条目，不加新的迁移文件（47，2026-12-10）。没有 extend 这个 domain 时 `AccountStore::connect` 在启动时失败，列出缺失的表和要 extend 的 domain。
- **失败模型**：找不到账号、名字被占、会话结束都是结果，不是错误。错误是 `AccountStoreError::{CorruptRow { account, column }, SessionVersionExhausted, GeneratedKeyTaken, Clock, AfterInsert, Database}`：一行里出现 store 从不写入的值时只拒绝那个账号，不猜测；`AfterInsert` 表示已经插入了一行，要把错误从事务回调返回让事务回滚。`is_retryable()` 是 `aster_forge_db` 重试边界的判断函数。`Display` 不带用户名、地址、hash 或驱动文本，`Account` 和 `LoginAccount` 的 `Debug` 也不显示它们。

## 账号导入（`accounts` + `migrations`）

产品原来的用户表（`users`）由 `aster_forge_auth::accounts::import::AccountImport` 拷进账号表，id 不变。账号导入是产品接入的第一个、单独记录的 migration；引用账号的表（外部身份、第二因子）的导入和重整各自是后面单独记录的 migration。MySQL 上每条 DDL 都会提交，一个 migration 中途崩溃时前面的 migration 已经记录，下次启动从第一个没记录的继续；记录了旧版本不认识的 migration 之后，旧版本拒绝启动：

```rust
use aster_forge_auth::accounts::import::{AccountImport, PublicIdSource};

// AsterDrive
fn legacy_users() -> AccountImport {
    AccountImport::new("users", UsernamePolicy::ASCII_4_TO_16)
        .linked_identities("external_auth_identities", "user_id")
        .listed_credentials("passkey", "passkeys", "user_id")
        .listed_credentials("WebDAV account", "webdav_accounts", "user_id")
}
// AsterYggdrasil：另加 .public_id(PublicIdSource::Column("public_uuid"))，没有 WebDAV 账号

// m…_000001_import_accounts
async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    legacy_users().run(manager).await?;
    Ok(())
}
// m…_000002_import_identities：单独的 migration
async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    aster_forge_auth::external::store::legacy::identities().run(manager).await?;
    Ok(())
}
```

| 列 | 规则 |
|---|---|
| `id` | 照抄；新账号从旧表发出过的最大 id 之后继续（见下） |
| `public_id` | `PublicIdSource::Generate` 每个账号新生成；`Column(name)` 取旧列，必须是 32 位小写十六进制的 v4 UUID，否则拒绝 |
| `username` | 用产品的策略解析，存规范形式；解析不了或和别的行的规范形式相同就拒绝 |
| `email` | 按地址解析，存规范形式；解析不了或相同就拒绝 |
| 邮箱状态 | `email_verified_at` 有值：`Assumed`；为 `NULL` 且有关联的外部身份：`Unchecked`，**不带密码 hash**（今天没有密码能登录这种账号）；为 `NULL` 且没有：`AwaitingActivation`，保留 hash（激活、重置密码或管理员打开它） |
| `password_hash` | 照抄；空串变成 `NULL` |
| `status` | `active` 或 `disabled`，其他值拒绝 |
| `session_version` | 照抄；小于 1 拒绝 |
| `must_change_password`、`created_at`、`updated_at` | 照抄 |
| `pending_email` | 清空 |

- **旧表有 `password_hash` 且没有任何行引用账号时，旧表是事实**：每次 `run` 都清空账号表、整张重新拷贝。之后的步骤一旦跑过（引用账号的表已经导入，或者重整删掉了搬走的列），账号表就是事实：还有行引用账号时 `run` 在任何修改之前返回 `AccountImportError::Referenced { tables }`（文字说明：后面的导入已经跑过，不要再跑账号导入，继续下一个 migration），旧表搬走之后返回 `AccountImportOutcome::AlreadyMoved`。
- **先全部检查，再改**：任何值被拒绝时 `run` 返回 `AccountImportError::Refused(report)`，什么都不写。`report.refused` 按账号 id、字段列出每个被拒的值（`ImportRefusal { account, field, stored, problem, proposed }`）。名字冲突时 id 小的保留，其余的拒绝。能提出修法时 `proposed` 是一个 `AccountFix`：用户名提一个没被占用的名字（从原名派生，必要时加数字后缀），会话版本提 `ResetSessionVersion`，公开 id 提 `NewPublicId`；地址和未知状态没有提议：只有地址的主人知道正确的地址，只有运维知道产品的状态原本是什么意思（`Display` 写“choose active or disabled”）。错误转成 `DbErr::Migration` 时逐行写出问题和修法（用户名转义写出，地址从不写出），运维通过启动错误的 `operator_detail()` 看到。
- **升级前检查**：`check(&PreflightConnection)` 什么都不改，也不需要账号表，返回 `AccountImportCheck::{AlreadyMoved, Importable(ImportReport), Refused(ImportRefusals)}`。产品在两处调用同一个检查：升级前的命令行用 `PreflightConnection::new(&SchemaManager::new(&db))`，打印 `Importable` 的报告或 `ImportRefusals::import_report()`；升级预检钩子（`MigrationLockOptions::with_preflight`，见 `aster_forge_db_migration` 的产品规则 9）在导入 migration 待执行时调用，把 `Refused` `push` 进 `PreflightRefusal`，这样被拒绝的升级什么都不改。预检里的 `Display` 和 `Debug` 不写用户名和地址，`operator_detail()` 逐行列出问题和修法（地址从不写出）。表或列不存在、已有表引用账号等（`AccountImportError`）在预检里是 `PreflightError::Unfit`，失败的语句是 `PreflightError::Database`。报告另外列出每个没有确认地址的账号（`UnverifiedAccount { account, username, email, standing, linked_identities, credentials }`，`credentials` 按 `listed_credentials` 的顺序计数）：升级之后地址的主人可以重置这些账号，所以运维先改正错误的地址。两个产品的升级说明都写“升级前先运行 `accounts check`”。
- **修正**：`fix(&manager, &clock, account, AccountFix)` 在升级前改旧表的一行，不用手写 SQL。它在线上的旧表上运行，一个事务：先锁住这一行，新用户名、新地址按导入的规则解析并存规范形式，和别的行相同时拒绝（`AccountFixError::Refused { problem }`），然后写入新值和 `updated_at`（锁之后从 `clock` 读）。旧版本同时不加锁地写别的行时看不到，所以在旧版本停下或空闲时运行，之后再 `check` 一次。命令名和参数是产品的：Forge 只给结构化数据，`ImportRefusal` 的 `Display` 用文字说明问题和修法，产品从 `AccountFix` 拼出自己的命令行（例如 Drive 的 `accounts fix --id 42 --username alice-2`）。
- **id 的高水位**：新账号的 id 从旧表发出过的最大 id 之后开始，被删掉的最新几行也算在内（PostgreSQL 读旧表的序列，MySQL 读 `AUTO_INCREMENT`（为此在同一个连接上临时把 `information_schema_stats_expiry` 设为 0，读完无论成败都恢复），SQLite 读 `AUTOINCREMENT` 表的 `sqlite_sequence`，都不低于 `MAX(id) + 1`），所以旧用户的 id 不会落到新账号上。PostgreSQL 和 SQLite 在拷贝事务里设置计数器；MySQL 的 `ALTER TABLE … AUTO_INCREMENT` 隐式提交，在提交之后执行，只往上调，中断时重跑会再设一次。导入之后马上注册的账号拿到下一个 id，不会因为序列落后变成可重试的 `GeneratedKeyTaken`。
- **中断**：在拷贝事务的任何一步停下（进程被杀、连接断开）都什么也没留下，在提交之后停下留下完整的拷贝；两种情况重跑都完成，包括计数器。暂停点 `account_import.emptied`、`account_import.copied`、`account_import.committed` 被测试使用，改名要一起改。
- **重整**：`reshape(manager)` 在账号导入之后、在它自己记录的 migration 里把旧表变成产品的资料表 `ACCOUNT_PROFILES_TABLE`（`account_profiles`，crate 根上的常量，feature `accounts`，产品的 entity 和 migration 都从这里取名字）。产品先把自己旧资料表的列加到旧表（可空）并填好，重整之后再删掉旧资料表。三步，每一步都按目录判断，所以 MySQL 上在两条语句之间崩溃后重跑会接着做：
  1. 删掉搬走的列（`username`、`email`、`password_hash`、`status`、`must_change_password`、`session_version`、`email_verified_at`、`pending_email`，以及公开 id 列；`created_at`、`updated_at` 留给资料行），同一条语句加上 `id` 指向账号表 `id` 的外键（`ON DELETE RESTRICT`）。`password_hash` 删掉之前旧表都是事实；
  2. 去掉 `id` 自己的计数器（PostgreSQL 的 identity 或序列，MySQL 的 `AUTO_INCREMENT`，SQLite 的 `AUTOINCREMENT`）：资料行的 id 就是账号的 id；
  3. 改名为 `account_profiles`，产品其他表指向它的外键跟着走。

  PostgreSQL 三步在一个事务里；如果别的列的默认值也从 `id` 的序列取号，先列出它们拒绝（`SequenceInUse`，产品先给它们自己的序列）。MySQL 每步单独提交；第 1 步同时删掉含搬走列的索引（MySQL 删列时只把该列从多列索引里拿掉，唯一索引会变窄，其他后端直接删掉这样的索引）；搬走的列上有外键、或者要删的索引是某个保留列的外键唯一可用的索引时，在任何修改之前同样以 `ReshapeUnsupported` 列出拒绝；第 2 步改列时必须临时关掉 `foreign_key_checks`（否则报 1833），在一个固定的连接上执行，无论成败都恢复成原来的值。PostgreSQL 上 `id` 的默认值如果来自不归它所有的序列（或别的默认值），只删默认值、保留序列。SQLite 在一个事务里重建表（保留其余列、默认值、单列外键、不涉及搬走列的索引和唯一约束）；重建带不过去的东西在任何修改之前列出拒绝（`ReshapeUnsupported { table, what }`：`CHECK`、列的 collation、`ON CONFLICT`、可延迟或多列外键、生成列、`WITHOUT ROWID` 或 `STRICT` 表，以及提到旧表的视图或其他表的触发器）；显式设 `legacy_alter_table = OFF` 让改名更新其他表的外键，结束后恢复连接原来的设置；外键约束打开时拒绝（`ForeignKeysOn`，从产品 migration 里运行，`run_product_migrations` 会为它关掉，重整自己从不改这个设置），旧表上有触发器时拒绝（`TriggersOnUsers`，重建会丢掉它们）。旧表里有没有账号的行时拒绝（`MissingAccounts`），旧表和资料表同时存在时拒绝（`ProfilesTableExists { users, profiles }`），资料表已在、旧表已没时什么都不做（`ReshapeOutcome::AlreadyReshaped`）。
- **表名和列名**必须是小写的普通标识符（小写 ASCII 字母、数字、下划线，不以数字开头，最多 63 字节），否则在任何数据库访问之前返回 `InvalidName`。

## 第二因子（`mfa`）

`mfa` feature（隐含 `accounts`：每个写入都要账号存储锁住的账号）提供 TOTP 和恢复码，表归 Forge，所在 domain 是 `MFA_DOMAIN`（`com.astercosm.forge.auth.mfa`），独立于 token 与 cooldown 的 `com.astercosm.forge.auth`。两张表的 `account_id` 对账号表有 `ON DELETE RESTRICT` 外键，集合 `requires(ACCOUNTS_DOMAIN)`：用 MFA 的产品同时 extend `accounts::migrations()`（只 extend MFA 会在访问数据库之前被拒绝），加锁也要 `accounts` feature 的 `AccountStore`；导入旧数据时先导入账号，再导入因子。只用到 MFA 的产品才 extend 它：

只使用 MFA 的运行时组件：

```toml
[dependencies]
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["mfa"] }
```

跑迁移的组件（二选一，不要在同一个 `[dependencies]` 里写两次）：

```toml
[dependencies]
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", features = ["mfa", "migrations"] }
```

```rust
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore, SecondFactorBudget, SecondFactorOutcome};
use aster_forge_db::schema::ForgeStore as _; // MfaStore::connect
use aster_forge_auth::AuthConnection;
use aster_forge_db::transaction::with_transaction;

// 启动时
let forge = ForgeMigrations::new()
    .extend(aster_forge_auth::accounts::migrations())
    .extend(aster_forge_auth::mfa::migrations());
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
let accounts = AccountStore::connect(&ready, ())?;
let store = MfaStore::connect(&ready, MfaSecretKeys::new(master_key))?;
let limiter = GcraLimiter::new(cache, config.rate_limit.redis_eviction, time_source.clone()).await?;
let login_budget = SecondFactorBudget::new(
    limiter,
    config.rate_limit.second_factor, // GcraLimitConfig，例如 { seconds_per_request = 180, burst_size = 5 }
    ReverseDns::new("com.example.product.mfa-login"),
    GcraFallback::Local, // 推荐：Redis 不可用时降级为每个实例各自的 bucket；`Refuse` 会让所有二次验证失败
);

// 登录，一个 auth 事务：第一因子（verifier 放行的登录给出的 FirstFactor::password，或 passkey）锁账号，
// 第二因子步骤是得到 SignedIn 的唯一途径，只有 SignedIn 能签发会话。
let answer = with_transaction(&AuthConnection::new(&db), async |auth| {
    let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &first_factor).await? else {
        return Ok(Answer::SignInAgain);
    };
    let input = SecondFactorInput::Totp(&code); // 第一次请求是 SecondFactorInput::None
    let email_codes = flows.email_codes_in(&pending, &context).await?;
    Ok(match store.second_factor_in(pending, input, &login_budget, &email_codes).await? {
        SignInDecision::Completed(signed_in) => Answer::Session(sessions.issue_in(signed_in, lifetimes).await?.1),
        SignInDecision::SecondFactorNeeded(pending_token) => Answer::AskForCode(pending_token),
        SignInDecision::Rejected => Answer::Unauthorized,          // 提交：尝试次数已经扣掉
        SignInDecision::Limited { retry_after } => Answer::TooManyRequests(retry_after), // 429
        SignInDecision::SignInAgain => Answer::SignInAgain,
    })
})
.await?;
```

尝试预算在 cache 里扣减，发生在任何 MFA store 操作之前；示例里产品自己的账号锁和 flow 锁在它前面，所以被限流的请求仍会先拿到这两个锁。预算不属于这个事务：无论之后提交还是回滚，这次尝试都已计数，不会退还。

- **表**：`aster_forge_auth_totp_factors`（每个账号一行：封装后的活动 secret、`enabled_at`、重放标记 `last_used_step`、待确认 secret 与其过期时间）和 `aster_forge_auth_recovery_codes`（恢复码哈希，唯一索引 `(account_id, code_hash)`）。`mfa::migrations()`（`mfa` + `migrations`）的条目是 `com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors` 与 `…/m20261203_000002_recovery_codes`。没有 extend MFA domain 时，`MfaStore::connect` 在启动时失败，并列出两张缺失的表和要 extend 的 domain；不用 MFA 的产品不会有任何 MFA 表。之后从构建里去掉 MFA（关掉 feature）会被 `UnknownHistory` 拒绝，不会让历史悄悄漂移。
- **TOTP**：RFC 6238，HMAC-SHA1、6 位、30 秒一步、20 字节随机 secret（存储接受 16 到 64 字节）。接受当前步和前后各一步（`TOTP_SKEW_STEPS = 1`），前后两步拒绝；多步都匹配时取最晚的一步并记为已用（同一 secret 的相邻两步可能产生相同的 6 位数字，记最早一步会让这串数字在窗口后移后再被接受一次）；输入里的空白忽略，其余必须恰好 6 位 ASCII 数字，窗口内每一步都计算并常数时间比较。
- **已接受的残余风险**：码只匹配两步同码中较早的一步、较晚那步还在窗口外时，记的是较早那步；窗口移到较晚那步后，同一串数字会对它再被接受一次。这和对较晚那步的一次正确猜测无法区分，概率也相同（每次尝试百万分之一），所以算猜测而不是重放，由尝试预算限制。
- **重放保护**：单调的 `last_used_step`。只有当步数大于上次接受的步数时，条件更新 `UPDATE … WHERE account_id = ? AND secret_envelope = ? AND (last_used_step IS NULL OR last_used_step < ?)` 才影响一行；`secret_envelope = ?` 绑定的是行锁下读到的那个 secret，所以被替换掉的旧 secret 的码永远不会消费新 secret 的步。验证或确认成功会消费匹配的那一步：这一步和更早的步都不能再次通过，并发时恰好一个成功。这个保证针对已消费的步，而不是一串数字：同一串数字若属于一个后来才进入窗口的较晚步，仍可能被接受（见上面的残余风险）。比 AsterDrive 的逐步集合更严格，而且不需要清理。
- **注册**：`stage_totp_in`、`confirm_totp_in` 和 `replace_recovery_codes_in` 按产品手里的样子接收账号锁（`lock_session(..).into_held()`），自己推进到 MFA 阶段（#704）。产品自己的 SQL 用调用前取好的 `transaction()`。`confirm_totp_in` 把推进后的锁和结果一起返回，确认通过后产品在同一个事务里接着调 `replace_recovery_codes_in`（锁序允许停在同一阶段，Drive 就是这样注册的）；另外两个只返回结果。`stage_totp_in` 在活动 secret 旁边放一个待确认 secret，返回 `TotpEnrollment`（手动输入用的 base32 和二维码用的 `otpauth://` URI，`Debug` 隐藏，drop 时清零）。待确认 secret 在 `TOTP_ENROLLMENT_TTL`（300 秒）后过期：299 秒可确认，恰好 300 秒和 301 秒都拒绝。`confirm_totp_in` 通过后它替换活动 secret，确认用的那一步成为 `last_used_step`，所以这一步（以及更早的步）不能在登录时再次通过。重新注册期间旧 secret 继续可用，直到新的确认。
- **URI**：`otpauth://totp/{issuer}:{account}?secret=…&issuer=…&algorithm=SHA1&digits=6&period=30`，标签中除 RFC 3986 unreserved 字符外都做百分号编码，与 AsterDrive 逐字节一致。标签为空、含冒号或超过 255 字节返回 `InvalidEntry`。
- **封装**：用产品的 `MasterKey` 和 Forge 固定的 context `com.astercosm.forge.auth.mfa/totp-secret/v1` 封装，AAD 绑定账号和槽位（`totp:{account}:active` / `…:pending`）。复制到别的账号、或从待确认槽挪到活动槽的信封打不开，返回 `SecretUnreadable`，不会返回 `Accepted`。`MfaSecretKeys::with_previous` 支持轮换：旧 key 打开的 secret 在下次接受时用新 key 重新封装。
- **替换恢复码**：先删旧码再插新码，都在 auth 事务里。出错时把错误从事务回调返回，事务回滚，否则提交会留下"旧码已删、新码未插"。取消整个事务调用的结果见验证码一节的「取消与超时」；只取消回调里这个方法的 future（比如单独给它套 `timeout`）不会结束事务，这个超时必须作为错误从回调返回，不能吞掉后返回 `Ok`。事务调用返回 `Ok`（已提交）后再展示新码。
- **恢复码**：默认 10 个（`RecoveryCodeCount`，1 到 32 个），每个 16 个 base32 字符（80 位随机），显示为 `XXXX-XXXX-XXXX-XXXX`，只返回一次。存储的是带固定前缀的 SHA-256：80 位随机量离线无法暴力破解，所以快速哈希足够，按索引查找并用一条条件更新消费（`used_at IS NULL`）。每个码至多使用一次，并发时也一样，且不会被别的账号用掉；输入里的空白和 `-` 忽略、字母转大写。`replace_recovery_codes_in` 整组替换。
- **旧恢复码**（#1000，feature `legacy-recovery-codes`，只有 AsterDrive）：产品实现 `LegacyRecoveryCodes`——`verify_and_consume_in` 在同一个 auth 事务里核对传入的原始输入并在命中时消费产品自己的行（只有条件更新改到行才回答 `Consumed`），`delete_all_in` 删除账号的全部旧码并返回删了几行——用 `MfaStore::with_legacy_recovery_codes` 安装。`second_factor_in` 先按 Forge 的全部规则查 Forge 自己的恢复码（先扣预算、在账号锁和因子行锁之下、Forge 的码优先），都不中才调 hook，hook 回答 `Consumed` 时 Forge 仍判定 `Completed`。`replace_recovery_codes_in`（重新生成）和 `delete_account_in`（管理员移除第二因子和删除账号）在同一事务里调 `delete_all_in`；管理员批量里的 `TemporaryPassword(_, OtherWaysIn::Remove)` 也调用它。`MfaRemoval::legacy_recovery_codes` 报告 `delete_account_in` 删掉的旧码行数，所以账号只有旧码时移除第二因子也回答 `Removed`。不安装 hook 时只认 Forge 自己的码；没有这个 feature 时 trait、方法和删除的参数都不存在。TODO(1.0): AsterDrive 的 Argon2 恢复码不能导入 Forge 的表，这条路径在 1.0 随 AsterDrive 的 `mfa_recovery_codes` 表一起删；remove when the legacy path goes (#399)。
- **尝试预算**：`SecondFactorBudget` 是 cache 的 `GcraLimiter` 上每个账号一个 GCRA 档位（产品 `[rate_limit]` 里的一个 `GcraLimitConfig`），用 `scope` 区分登录和敏感操作；Redis 不可用时的降级策略由产品在构造时传入 `GcraFallback`，没有默认值。**推荐 `GcraFallback::Local`**：运行中降级而不是失败（启动时 fail-fast，运行时降级），代价是 Redis 不可用期间预算变成每个实例各自一份（见下文 N × `burst_size`）。每次检查在任何 MFA store 操作**之前**扣一次尝试（产品在同一事务里自己的锁更早）：超出预算的尝试直接返回 `Limited { retry_after }`，不查询也不写入 MFA 表，所以用不掉账号主人当前的码。到达 store 的次数取决于 bucket 在哪：共享 Redis 时所有实例共用每个账号一个 bucket，并发突发最多 `burst_size` 次到达 store，之后每 `seconds_per_request` 一次；memory cache 下，以及 Redis 不可用且产品选了 `Local` 时，每个实例各有一个 bucket，N 个实例的突发最多 N × `burst_size` 次，回填也是每 `seconds_per_request` N 次；选了 `Refuse` 时，Redis 不可用期间每次检查都返回 `MfaStoreError::Budget`，没有人能通过二次验证，直到 Redis 恢复。通过的尝试同样消耗预算（GCRA 没有重置，靠时间回填）。bucket 表满或 cache 给不出判定时返回 `MfaStoreError::Budget`，按"不放行"处理，也不碰 store。
- **时钟**：store 构造时从 `ForgeReady` 得到的时钟（`Clock`，#286；生成 `ForgeReady` 时传入，没有默认值，#445；测试传包着 `ManualClock` 的句柄），方法不接收时钟参数。在 MFA 行锁之后读取（需要时间却还没有因子行的写入——第一次注册、导入、生成恢复码——先 ensure 一行空因子行再读，恢复码的使用按那一个码行的锁读），读数是`Clock` 读数的存储形式，一次读数同时用于步数计算（读数的整秒）和这次操作的所有时间戳（微秒）。读数早于 epoch、落在闰秒内（违反 `Clock` 契约），或晚到注册过期时间会超过 `LATEST_STORABLE`（9999-12-31T23:59:59.499999，三种后端都能存的最晚时间）时返回 `MfaStoreError::Clock`（这一步最多已插入那行空因子行，回滚事务即可）；导入的 `enabled_at` 经共享的 `storable` 校验（截断到微秒；闰秒或超出 1000-01-01T00:00:00 到 `LATEST_STORABLE` 时 `TotpImportProblem::EnabledAt`）。上界对所有后端统一，取 MySQL 文档写明的 `DATETIME` 范围（最严格的那个）。
- **事务**：所有写入都在产品的一次 `AuthConnection` 事务里（`*_in(&AuthTxn<'_, Mfa>, …)`）。产品的 flow 消费和 Forge 消费的码一起提交；回调返回错误时一起回滚，码（或步数）恢复可用，但已经在 cache 里扣掉的预算尝试不会退还。
- **失败模型**：结果只有 `Accepted`、`Rejected`（格式不对、码错误、重放、已用、过期、没有因子，统一一个回答）和 `Limited`。错误是结构化的 `MfaStoreError::{InvalidEntry { field, problem }, SecretUnreadable, Sealing, Clock, Budget, Database}`。`InvalidEntry` 在任何写入之前拒绝，什么都没写；`Clock` 发生在因子行的锁之后，这把锁可能已插入一行空因子行（没有 secret、没有注册，不算因子），从事务回调返回错误让事务回滚即可。错误没有 `#[error(transparent)]`，`Display` 不带 secret、码或驱动文本。
- **同一个数据库**：所有 `*_in` 调用拿到的 `AuthTxn` 必须来自 store 验证过的那个数据库上的事务（连接或连接池不限）。写入落在事务所在的数据库，`status` 读的是验证过的那个；如果事务开在另一个（哪怕迁移相同的）数据库上，写入会落到 `status` 永远看不到的地方，而且不会报错。
- **删除与重置**：`delete_account_in` 删掉账号的 TOTP 行和所有恢复码，用于删账号和管理员重置 MFA；谁可以这样做由产品决定。两条 DELETE 在同一个 auth 事务里：出错时把错误从回调返回让事务回滚，否则提交可能只删了 TOTP 行、留下恢复码。取消整个事务调用的结果见验证码一节的「取消与超时」；只取消回调里这个方法的 future 不会结束事务，超时必须作为错误从回调返回；事务调用返回 `Ok` 后才能报告重置成功。
- **接入已有数据**：`mfa::TotpImport`（feature `migrations`）是产品一次性导入自己 TOTP 因子的唯一入口，放在账号导入之后、自己单独记录的一个产品迁移里。产品用自己的 key 和 context 解密出原始 secret，连同账号、启用时间和自己已用步数记录里最大的一步，交给 `ImportedTotp::new(account, TotpImportSecret::new(bytes), enabled_at, last_used_step)`；`TotpImportSecret` 没有显示值的 `Debug` 或 `Display`，drop 时清零，任何拒绝、错误和日志都只带账号 id 和原因，从不带 secret。`TotpImport::new(MfaSecretKeys, Clock)` 用 MFA store 的 key 和进程的时钟：`check(&PreflightConnection, &AccountImport, &records)` 只判定不写（见下），`run(manager, records)` 先判定全部记录，再在一个事务里用 Forge 的 key 和 context 重新封装、写入。拒绝（`check` 是 `TotpImportCheck::Refused(TotpRefusals)`，`run` 是 `TotpImportError::Refused`，报告逐条列出账号和 `TotpImportProblem`）：同一账号出现两次（`Duplicate`）、没有这个存活账号（`UnknownAccount`）、账号已有 Forge 的活动 secret（`FactorExists`）、secret 不在 16 到 64 字节之间（`SecretSize`，多半是 key 或 context 不对）、启用时间存不下（`EnabledAt`）、重放标记晚于当前窗口（`StepAfterTheWindow`）；有任何一条拒绝就什么都不写。所有记录的账号都已经有 Forge secret 时是 `TotpImportOutcome::AlreadyImported`（迁移还没记录时重跑），什么都不做。导入不删除产品的任何东西：删掉产品自己的 MFA 表是产品之后的迁移，在这次导入记录之后。重放标记的保证针对步数：导入后这一步及更早的步都被拒绝。只有产品记下的是 Forge 会消费的那一步（窗口内两步同码时取较晚的一步）时，这才覆盖产品接受过的所有码；不能排除时，像传 `None` 一样在导入前停止验证、等最后一个窗口过去。传 `None` 时重放标记从空开始，前提是产品停止 TOTP 验证的时间足够长：产品最多接受向前一步（和 Forge 一样）且两边时钟一致时是 90 秒（三步），产品每多接受向前一步、两边时钟每差一步，就再加一步。恢复码目前不导入：产品存的是 Argon2 哈希，Forge 存 SHA-256，明文已经没有了，无法转换。
- **TOTP 导入的升级前检查**（#880）：`TotpImport::check` 不需要任何 Forge 表，返回 `TotpImportCheck::{AlreadyImported, Importable, Refused(TotpRefusals)}`。第二个参数是产品导入账号用的同一个 `AccountImport`：它的旧用户表还没搬走时，旧表里有这个 id 就算账号存在（账号导入把每一行都变成存活账号，否则整个拒绝）；搬走之后看账号表。没有 Forge 因子表时，没有账号有 Forge 因子。产品在两处调用：升级前的命令行用 `PreflightConnection::new(&SchemaManager::new(&db))`，打印 `TotpRefusals::import_report()`；升级预检钩子在 TOTP 导入 migration 待执行、产品自己的因子表已经存在时调用，把 `Refused` 和账号导入的拒绝 `push` 进同一个 `PreflightRefusal`。产品把旧数据的解密 key、`MfaSecretKeys` 和 `Clock` 放进自己的 context 结构，用 `MigrationLockOptions::with_product_context(ProductContext::new(...))` 传给这次运行（#1000）：预检函数的第三个参数 `&ProductContext` 用 `get::<T>()` 取，取不到返回产品自己的错误（`PreflightError::Unfit`）；产品 migration 的 `up` 里用 `ProductContext::current::<T>()` 取，两个地方拿到的是同一个值，不再由产品自己用 `tokio::task_local!` 套在 `run_product_migrations` 外面。解不开的行由产品用自己的 `RefusedCheck` 报告。旧用户表读不了是 `TotpImportError::LegacyUsers`，预检里是账号导入自己的错误（`Unfit`），失败的语句仍是 `PreflightError::Database`。`check` 不代替 `run` 的判定：两次之间时钟会走、行会变，`run` 照样重新判定每一条。记录里是解密后的内容，只在运行检查的进程里解密，不写日志、不落盘。
- **产品保留**：注册与登录挑战的 HTTP flow 及其 flow token、UI、审计事件、哪些账号必须启用 MFA、与 passkey 的关系。邮件验证码这类第二因子不在这里，用 `verification` 的验证码（主体 `product_flow`）。

## 一次性验证 token（`verification`）

`verification` 模块（feature `accounts`）提供一次性链接和验证码，表 `aster_forge_auth_verification_tokens` 归 Forge，domain 是 `verification::VERIFICATION_DOMAIN`（`com.astercosm.forge.auth`，原来的根常量 `DOMAIN`），迁移集合是 `verification::migrations()`（需要 `migrations`），条目 `com.astercosm.forge.auth/m20261203_000001_verification_tokens`。用于账号激活、密码重置、邮箱变更、邮件验证码、邀请和外部登录的邮件步骤。验证码只有 feature `mfa` 构建（邮件验证码是唯一用途），而且只发给账号主体：签发和核对的入口都只接收持有账号的事务；`accounts` 或 `external` 单独构建时只有链接。token store 是 crate 私有的（#612）：签发、寄出和消费都只经账号流程（`flows`）和外部登录，产品只给策略（`CodePolicy`、`Lifetime`、`TokenTtl`）和 `TokenKeys::derive(&MasterKey)`；寄出的链接 URL 由 Forge 生成（`LinkMail::url`，见下面的 hook），产品不拼这些链接，也不直接签发或消费 token。下面描述 store 的机制，方法名供读代码时对照。

- **表**：主键 `(subject, purpose)`，每个用途和主体只有一行，再次签发就是覆盖（supersede）。`token_hash` 唯一；`subject`、`purpose`、`kind`、`token_hash`、`issue_id` 都是 `binary_key`（MySQL 上 `utf8mb4_0900_bin`，不折叠大小写、不补空格）。另有 `expires_at` 索引用于清理。
- **主体**：`VerificationSubject::account_of(&AuthTxn<'_, S, AccountHeld>)` 是 `account:<id>`，只能从持有该账号锁的事务构造（id ≤ 0 拒绝）；`flow(&[u8; 32])` 是 `flow:<64 位小写 hex>`（外部登录的 pending flow）；`product_flow(&ReverseDns, id)` 是 `<rdns>#<id>`（产品自己的 flow 行，比如等邮件验证码的登录 flow）。最长 148 字节，列宽 191。所有 `_in` 方法遇到账号主体而事务没持有那个账号（别的账号或没有账号）时返回 `AccountNotHeld`，不写任何东西；`flow:` 主体可以在匿名事务（`NoAccount`）里用，方法对 holder 泛型。
- **secret 不落库**：链接是链接 key 下的 HMAC-SHA-256（消息 `link\n<purpose>\n<subject>\n<issue_id>`，`issue_id` 是每次签发的 128 位随机数；43 个 base64url 字符，`LinkSecret::parse` 只接受规范形式），存它的 SHA-256。表里只有哈希，没有 key 算不出链接：单是数据库泄露拿不到任何链接。key 只能从 master key 派生：`TokenKeys::derive(&MasterKey)` 派生链接 key（HKDF 标签 `aster-forge/verification-link/v1`），开 `mfa` 时还派生验证码 key（`aster-forge/verification-code-hash/v1`）；没有别的构造方式，也不能单独换其中一把。换 master key 不会让任何链接失效（仍按存储的哈希验证），只是旧链接不再被重发，下一次申请签发新的；已发出的验证码则失效（几分钟内本来也会过期）；验证码 6 到 10 位数字，存验证码 key 下的 HMAC-SHA-256（消息 `code\n<purpose>\n<subject>\n<code>`）。`LinkSecret`、`IssuedCode`、`CodeHashKey`、`LinkKey` 的 `Debug` 都隐藏 secret，`VerificationTarget` 的 `Debug` 只显示长度。
- **还有效的链接再发一次**：`mail_link_in` 在行锁下、锁之后读时钟，按锁住的这一行判断：链接仍有效、剩余有效期**超过一半**、目标和绑定完全相同、并且由 store 的链接 key 推导得出时重发（`IssuedLink::is_repeat` 为真，secret 和 `issue_id` 不变；过期时间只会提前：在行锁下写成 `min(已存的过期时间, now + 这次的有效期, not_after)`，所以更短的有效期或更早的上限（flow 提前结束、改密码后的 15 分钟限制）也约束已经发出的链接，更长的从不延长它），否则签发新的。所以别人再申请不会让已经在邮箱里的链接失效，慢到的邮件里的链接仍然能用；目标或绑定一变（比如邮箱变更换了新地址）总是新链接。`plan_link_in`（cooldown 之前调用，不加锁读，`WaitBound::NoLock`，锁序阶段不限，只看它在发送额度之前）用同一条规则预先判断一次，`LinkPlan::is_repeat` 供发送额度区分重发和新链接；它只是给额度的预判，决定以 `mail_link_in` 锁住的行为准。两者只在规划和加锁之间这一行被别的事务改过（只有没有账号锁时才可能，比如 flow 主体）或者链接正好跨过一半有效期时不同：预判新链接、实际重发，多占一个新链接名额（更严）；预判重发、实际新签，这条新链接记在重发名额上。每封邮件都只计一次，所以签发和发送的链接总数不超过新链接和重发两个上限之和。
- **单次、统一回答**：链接只能消费一次；验证码在尝试次数内只能通过一次。未知、过期、已用、被覆盖、被围栏（fence）挡住、次数用尽、用途或主体不对，一律是 `None` 或 `CodeVerdict::Rejected`，不区分。
- **围栏**：每次签发有新的 `IssueId`（32 位 hex），存在行里，`FoundLink` 和消费得到的 `VerificationRecord` 带着它；链接的 secret 由它派生，所以同一次签发重发的是同一条链接。账号流程给每封邮件各取一个幂等键，不用 `IssueId`。`find_link` 拿到的 `FoundLink` 记住它找到的那次签发；之后有重新签发时，`consume_link_in` 什么都不消费。
- **新码不重复旧码**：签发验证码时在行锁内读出被覆盖的码的哈希，新码与它相同就重新生成，旧邮件里的码不会对新签发生效。
- **尝试次数**：`CodePolicy::new(CodeDigits, CodeAttempts, Lifetime)`（6 到 10 位，1 到 20 次）。错码和格式不对的输入（不是 6 到 10 位 ASCII 数字，按固定的假值做 HMAC，耗时相同）都扣一次活码的尝试次数。扣次数是这个事务里的写入，**回调返回 `Ok` 并提交后才算数**；回滚会把它还回去。
- **过期与时钟**：store 的时钟（`Clock`，#286，与 MFA 相同），在行锁之后读取（`find_link` 是不加锁的普通读，`WaitBound::NoLock`；`delete_expired` 写明它可能等持锁的 token 事务），读数是`Clock` 读数的存储形式，一次读数用于这次操作的所有时间；所有时间都精确到微秒。`Lifetime::new(TokenTtl)`（1 秒到 30 天），可以用 `.not_after(cap)` 封顶（验证码的 `CodePolicy` 用封顶的 `Lifetime` 构造）：过期时间 = `min(now + ttl, cap)`（经共享的 `storable` 截断到微秒），结果不晚于 `now` 时返回 `InvalidEntry { NotAfter, NotInTheFuture }`，cap 落在闰秒内时返回 `InvalidEntry { NotAfter, Timestamp(LeapSecond) }`；先封顶再检查 `LATEST_STORABLE` 上限，超出才返回 `Clock`。`expires_at` 前一微秒仍有效，`expires_at` 起失效；时钟往回走只会让 token 多活一段，直到时钟再走到 `expires_at`。
- **加锁**：签发先做 ensure-and-lock（`INSERT … ON CONFLICT DO UPDATE` 插入一个已失效的占位行或什么都不改，拿到行的排他锁；SQLite 的写事务以 `BEGIN IMMEDIATE` 开始，一开始就持有写锁），再读时钟、再 `UPDATE`；从不把共享锁升级成排他锁，并发签发排队而不是死锁。消费和撤销用 `SELECT … FOR UPDATE`（SQLite 上同样由 `BEGIN IMMEDIATE` 的写锁保证）。锁序阶段是 `Token`（account → flow → mfa → cooldown → **token** → provider → identity）。
- **其余操作**：`revoke_in`（删一个用途的 token，不论是否还有效）、`delete_account_in`（删账号时删掉它所有用途的 token，替代以前的外键级联；冷却也要删，见「发送冷却」）、`delete_expired(limit)`（每批最多 256 行，总数不超过 `limit`，最旧的先删；删除按 select 时读到的 `issue_id` 匹配，select 与 delete 之间被重新签发的行不会被删，即使重新签发的实例时钟落后超过有效期、新过期时间按删除方时钟也已过去）。表的行数上限是不同的（用途, 主体）对数，过期行直到 `delete_expired` 才删。
- **同一个数据库**：所有 `*_in` 调用拿到的 `AuthTxn` 必须来自 store 验证过的那个数据库上的事务（连接或连接池不限）。写入落在事务所在的数据库，`find_link` 和 `delete_expired` 读的是验证过的那个；事务开在另一个（哪怕迁移相同的）数据库上时，写入会落到它们永远看不到的地方，而且不会报错。
- **取消与超时**：出错时把错误从回调返回，事务回滚。取消整个事务调用时，看它进行到哪一步：回调还在运行，事务回滚；正在提交，结果未知；`with_transaction_effects` 已提交、正在执行副作用，数据库写入已经生效，剩下的副作用中断。所以不能把取消一律当成没有提交。只取消回调里某个方法的 future（比如外面套了 `timeout`）不会结束事务：锁之后被取消的签发可能留下已失效的占位行，验证码检查可能已经扣了次数。超时必须作为错误从回调返回，不能吞掉后返回 `Ok`。
- **错误**：`VerificationStoreError::{InvalidEntry { field, problem }, AccountNotHeld, Clock, Database}`，`Display` 固定，不带 secret、码、目标或驱动文本，`Database` 的 `source()` 是 `DbError`。
- **旧数据**：产品现有的 `contact_verification_tokens`（以及 Drive 的 `mfa_email_codes`）在接入时丢弃，不导入：有效期短，hash 和 secret 格式也不同；release notes 写明未用的链接需要重新申请。

## 发送额度（`verification`）

同一个 `verification` 模块还提供发送额度：表 `aster_forge_auth_verification_cooldowns`，同一个 domain（`com.astercosm.forge.auth`），是 `verification::migrations()` 的第二个条目 `com.astercosm.forge.auth/m20261203_000002_verification_cooldowns`。它决定"这个用途对这个主体现在还能不能再发一次"，在签发 token 之前、同一个事务里调用；按地址的额度不需要账号，也不需要 token。额度多少、哪些主体参与、用完时怎么回答（匿名请求和已发送时回答一样）都归产品。

额度（`Allowance`）是 1 到 4 个窗口（`AllowanceWindow::new(count, period)`：每 `period` 最多 `count` 次，`count` 1 到 16，`period` 1 秒到 1 天），在加载配置时构造（没有窗口、超过 4 个、两个窗口周期相同都返回 `InvalidEntry { Windows, … }`，启动失败）。普通冷却是 `Allowance::one_per(period)`。

```rust
use aster_forge_auth::stage::{Cooldown, Token};
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceDecision, AllowanceWindow, CooldownKey, CooldownPeriod,
    CooldownStore, CooldownSubject, VerificationSubject,
};

// 启动时：与 token store 来自同一个 ForgeReady；窗口在加载配置时校验（不合法直接拒绝启动）
let cooldowns = CooldownStore::connect(&ready, CooldownKey::derive(&master_key))?;
let reset_allowance = Allowance::new(&[
    AllowanceWindow::new(AllowanceCount::new::<1>(), CooldownPeriod::secs::<60>()),
    AllowanceWindow::new(AllowanceCount::new::<4>(), CooldownPeriod::secs::<3600>()),
])?;

// 申请：锁账号 → 额度 → 签发，同一个事务。回调的错误类型是产品自己的 `AppError`：它要能从
// `CooldownStoreError`、`VerificationStoreError` 和 `DbError` 转换，一个 `?` 才能同时用于两个 store
// （完整的可编译示例见 `aster_forge_auth::verification` 的模块文档）。
let issued = with_transaction(&AuthConnection::new(&db), async |auth| -> Result<_, AppError> {
    let AccountLock::Held(held) = accounts.lock(auth, account).await? else { return Ok(None) };
    let subject = VerificationSubject::account_of(held.auth())?;
    let plan = tokens.plan_link_in(held.auth(), &RESET, &subject, None).await?;
    let cooling = held.advance::<Cooldown>();
    let decision = cooldowns
        .try_take_in(cooling.auth(), &RESET, &[CooldownSubject::Address(&email)], &reset_allowance)
        .await?;
    if let AllowanceDecision::UsedUp { .. } = decision {
        return Ok(None); // 什么都不签发、不发送；匿名请求照常回答"已发送"
    }
    let token = cooling.advance::<Token>();
    let lifetime = Lifetime::new(TokenTtl::secs::<3600>());
    Ok(Some(tokens.mail_link_in(token.auth(), plan, lifetime).await?))
})
.await?;
```

- **表**：每个窗口的每个名额（slot）一行，主键 `(subject_digest, purpose, period_secs, slot)`，另有 `available_at` 索引用于清理；`subject_digest`、`purpose` 是 `binary_key`。窗口按周期命名：同一用途、同一主体、周期相同的窗口共用名额，不管是哪个 `Allowance` 里的（比如"新链接"和"同一链接再发一次"共用每分钟一次的名额）。调低 `count` 后多出的名额不再使用，调高后新增的名额是空闲的；改了周期就是另一个窗口，名额从空闲开始，旧窗口占着的名额照样等到它的周期结束。两个额度用同一个周期、不同的 `count` 时共用低编号的名额：`count` 小的只看自己的前 `count` 个，`count` 大的可能把它们用完，反过来不会；共用的窗口应当处处用同一个 `count`。表的大小约为两次清理之间用过的主体数 × 各窗口 `count` 之和：每次占用都确保这么多行，其中多数是空闲占位行，由 `delete_expired` 清掉。
- **主体**：`CooldownSubject::Subject(&VerificationSubject)` 复用 token 的主体（账号只能从持有该账号的见证构造，事务没持有那个账号时返回 `AccountNotHeld`、什么都不写；`flow:`；产品 flow），`CooldownSubject::Address(&NormalizedEmail)` 是任何规范化地址（注册与否都行），编码为 `address:<地址>`；`CooldownSubject::Pair(&VerificationSubject, &NormalizedEmail)` 是一个请求方对一个地址（"同一地址每天 3 次"），编码为 `<主体>|address:<地址>`，主体是账号时同样要求事务持有它。只有地址以 `address:` 开头（token 主体以 `account:`、`flow:` 或不含 `:` 的反向 DNS 名开头），其余只有 pair 含 `|`，几种编码不会撞。
- **不存主体**：表里只有编码后主体的 HMAC-SHA-256，key 是 `CooldownKey::derive(&MasterKey)`（HKDF 标签 `aster-forge/verification-cooldown/v1`）。没注册的地址不会以明文或可被字典反查的无 key 哈希出现在表里。换主密钥只会让已占用的名额提前释放。`CooldownKey` 的 `Debug` 隐藏 key。
- **判定**：`try_take_in(&AuthTxn<'_, Cooldown, H>, &purpose, &[subjects], &allowance)`。每个主体的每个窗口都有空闲名额（`available_at` 不晚于现在）时，各自最早空闲的那个名额被占到 `now + 该窗口的 period`，返回 `Taken`；任何一个窗口没有空闲名额时什么都不改，返回 `UsedUp { retry_after }`（用完的窗口里最长的等待，向上取整为整秒，各自钳制在 1 秒到该窗口的周期）。每小时 `count` 次的窗口，在 `t0` 起用完之后，第 `count + 1` 次在 `t0 + period - 1` 拒绝、在 `t0 + period` 放行。拒绝从不挪动任何名额（不延长、不部分占用）。同一主体列两次只算一次；空列表返回 `InvalidEntry { Subjects, Empty }`。
- **清空**：`clear_in(&AuthTxn<'_, Cooldown, H>, &purpose, &[subjects])` 删掉这个用途下这些主体的所有名额，下一次立即放行（"用过链接或换了账号地址，就清空这个用途的额度"），返回删掉的行数。它先读出这些名额行，再像占用一样按主键顺序逐个锁住（按完整主键查找，锁这一行，等持有它的占用结束），只按主键删掉锁住的行，所以不会和占用循环等待；之后的占用等它，然后看到空闲名额。它排在哪些占用之后取决于主体：账号（单独或在 pair 里）要求事务持有该账号，该账号的所有占用都持有它，所以都排好序；flow 由产品为它拿的锁排序（`Flow` 阶段，在 `Cooldown` 之前）；单独的地址只靠行锁，一个并发占用新加的、读的时候还没看到的名额行会留下。
- **事务**：占用名额是调用方事务里的写入：回调返回 `Err` 回滚时什么都没占（发送失败不留记录），实例之间精确一致（没有缓存、没有降级）。没有用 GCRA：它无法随签发事务回滚，`Fallback::Local` 也会破坏多实例精确性。
- **加锁与时钟**：按 (digest, 周期, 名额编号) 排序，逐行 ensure-and-lock 这次调用的全部名额（主体数 × 各窗口 `count` 之和；`INSERT … ON CONFLICT DO UPDATE` 插入一个 `available_at` 为 epoch 的空闲占位行或什么都不改，拿到排他锁；SQLite 的写事务以 `BEGIN IMMEDIATE` 开始，一开始就持有写锁），每行在自己的锁下读出（`SELECT … FOR UPDATE`），最后一行锁住之后才读时钟（store 的 `Clock`，#286，凭最后一行的 ensure 见证读，存储形式，微秒）。所以并发的两次调用即使主体集合重叠、列出顺序相反，也会排队而不是死锁，等过锁的那次按等待之后的时间判定。**这个顺序只覆盖一次调用**：行锁一直持有到事务结束，同一事务里的第二次调用在第一次之后加锁。一个决定的所有主体放进一次调用；流程需要分开的决定时，每个事务都按同一顺序调用。邮箱变更分三次：账号的额度，然后账号和新地址的 pair（这两次用完都从回调返回错误拒绝，同时回滚第一次的占用），最后是新地址的额度（用完只是不发邮件）。两个事务跨调用以相反顺序锁住重叠的行会死锁：PostgreSQL 和 MySQL 会中止其中一个，它的调用返回 `CooldownStoreError::Database`，`DbError` 是可重试的死锁，重试整个事务调用即可；SQLite 串行化写事务，不会在这里死锁。锁序阶段是 `Cooldown`（account → flow → mfa → **cooldown** → token → provider → identity）；匿名请求在 `NoAccount` 下用，方法对 holder 泛型。
- **删账号**（#476）：`CooldownStore::delete_account_in(&AuthTxn<'_, Cooldown>)` 在删账号的事务里删掉它所有用途的名额，否则以后复用同一 id 的账号会继承它们。按地址的名额属于地址，不删；这个账号的 pair 的 digest 不单独指向账号，也不删：它们随周期（最多一天）结束，由 `delete_expired` 清掉，而账号 id 不会复用。每个持有账号行的 store（`MfaStore`、`CooldownStore`、crate 私有的 token store、external_auth 的 `ExternalIdentityStore`）都有同名方法，账号流程的删除按锁序各调一次。
- **清理与上限**：`AccountFlows::upkeep`（#706）运行 `delete_expired(limit)`（`ExpiredRows` trait，只在 `test-support` 下导出给测试），删除已经重新空闲的名额行（周期已过的占用，以及占用时留下的空闲占位行），每批最多 256 行，每批一个事务，总数不超过 `limit`，最旧的先删。每批先不加锁读出候选，再在事务里按主键顺序逐个锁住没人持有的候选（按完整主键查找，只锁这一行，`SKIP LOCKED`），只按主键删掉 `available_at` 仍是选中时那个值的行。所以它不等任何占用，加锁顺序也和占用一致，不会和占用死锁：被占用持有的行留到下一次；期间被重新占用的行不会被删，即使占用它的实例时钟比清理慢了超过一个周期也一样。表里只留还被占着的名额和上次清理之后的占位行，不会一直增长；定期运行它。
- **测试读取**（feature `test-support`）：`slots(purpose, CooldownSubject)` 按周期和编号列出这个用途和主体用过的名额（`AllowanceSlotSnapshot { period_secs, slot, available_at }`），空闲占位行（`available_at` 为 Unix epoch）和被 `delete_expired` 清掉的行不列。重新空闲之后仍然读得到，测试据此断言占用时按锁后读数盖上的时间。主体按同一个 key 摘要后查找，表里仍然没有明文主体。
- **同一个数据库与取消**：和 token 一样，`try_take_in` 和 `clear_in` 拿到的 `AuthTxn` 必须来自 store 验证过的那个数据库上的事务，否则名额写到 `delete_expired` 看不到的地方且不报错。出错时把错误从回调返回让事务回滚；只取消回调里 `try_take_in` 的 future（外面套 `timeout`）不会结束事务，可能留下空闲占位行，或占了一个调用方没看到的名额，所以超时必须作为错误从回调返回。
- **错误**：`CooldownStoreError::{InvalidEntry { field, problem }, AccountNotHeld, Clock, Database}`，`Display` 固定，不带主体、digest 或驱动文本，`Database` 的 `source()` 是 `DbError`。读数早于 epoch、落在闰秒内（违反 `Clock` 契约），或名额的空闲时间会超过 `LATEST_STORABLE`（9999-12-31T23:59:59.499999），返回 `Clock`。
- **旧数据**：产品以前从最新 token 的 `created_at` 推算冷却，不导入；token 在接入时丢弃，额度也从空开始。

## 寄链接的账号流程（`flows`）

`flows` 模块（feature `accounts`）提供密码重置（申请和确认）和"再发一次激活邮件"。

- **请求路径不碰数据库**：`AccountFlows::request_password_reset(email, &RequestOrigin, ctx)` 和 `request_activation(identifier, &RequestOrigin, ctx)` 不是 `async`，只解析输入、选定链接的公开源站、入队、返回，对任何地址（存在与否）都一样。可能的拒绝是 `RequestRefused::{Disabled, NoPublicOrigin, Malformed, WorkerStopped, Full}`：密码登录关闭时重置直接 `Disabled`（不解析地址），没有配置公开源站是 `NoPublicOrigin`（产品照自己的“需要配置公开站点地址”回答），输入不合法是 `Malformed`，worker 没在运行是 `WorkerStopped`、队列已满（`DEFERRED_QUEUE_CAPACITY` 条在等）是 `Full`（两者对所有人都是 503，什么都不入队，每个时段各记一次 ERROR / WARN）。
- **队列**：最多 `DEFERRED_QUEUE_CAPACITY`（1024）个等待中的请求，每个（流程, 地址或用户名）只占一项。队列满时请求被拒绝（`RequestRefused::Full`，对所有人都是 503），不入队，这一段只记一条 WARN。worker 没在运行时的拒绝也是这一段只记一条 ERROR，worker 启动时记一条 INFO 带上之前拒绝的次数。
- **worker**：`DeferredMailWorker::run(shutdown)` 调用时就开始接受请求，返回的 future 要立刻 spawn。两个请求并发，每个一个任务、一个事务；死锁或可重试的 hook 错误重试三次后丢弃；panic 被隔离、记录，worker 继续；收到 shutdown 后拒绝新请求、把排着的送完再结束；future 被丢弃也会停止。
- **一个请求一个事务**：事务外按地址或用户名查账号，事务里第一条语句锁账号；确认仍叫这个名字、状态适合这个流程；`lock_profile_in`、`admits_in`；规划链接（还有效的再发一次或新签）；按 `is_repeat` 取重发或新链接的额度；写链接；产品用 `flow_mail`、`flow_audit` 组好发件箱草稿（`MailOutboxDraft`）和审计草稿（`AuditLogDraft`），Forge 填上幂等 key、收件地址和 `supersede`，在同一个事务里用 `aster_forge_mail`、`aster_forge_audit` 的 `create_in` 写入。要么全部提交，要么什么都没有。
- **事务边界与 wake 参数（#1035）**：调用方事务的寄信流程（`administer_in`、`issue_invitation_in`、`send_email_code_in`）收 `&mut MailOutboxWake`，由持有事务边界的调用方把 wake 放进事务的 effects（直接作为 effects，或嵌在产品自己的收集器里）；Forge 内部的 deferred 流程在 `with_transaction_effects_retrying` 的 effects factory 里为每次尝试新建 wake。两种形状同一条规则：持有事务边界的一方建立 wake，流程只 arm 被交给它的那一个；`&mut MailOutboxWake` 是定形，不会折进别处。
- **投递时限**：`FlowPolicy::with_delivery_deadline(DeliveryDeadline)`（1–60 秒，默认 `DEFAULT_DELIVERY_DEADLINE` 10 秒）覆盖整个投递事务，从锁账号到提交，产品的 hook 和死锁重试都算在内，经 `aster_forge_db` 的 `RetryConfig::within` 实现。超时时在服务器上取消正在执行的语句（PostgreSQL `pg_cancel_backend`、MySQL `KILL QUERY`），事务回滚，账号行、额度槽、链接行和连接立刻释放，不用等 hook 等待的锁；投递被丢弃，记一条 WARN，写明流程、卡在哪一步（`stage`）和时限，不重试；`stage` 为 `commit` 时提交可能已经生效。只在客户端丢弃 future 不会取消服务器上的语句。邮件和审计由 Forge 自己写，组装它们的两个 hook 是同步的、拿不到事务，不可能在投递里发信；时限兜住的是 `lock_profile_in`、`admits_in` 里的等待（等别的事务持有的行、网络调用）。
- **状态**：重置寄给待激活、未核实、已假定、已证明的账号；激活邮件只寄给待激活的账号；停用、没有 profile、不被接纳、额度用完、已经不叫这个名字的都不寄。
- **会丢什么**：队列满时的请求、重试后被丢弃的请求、超过投递时限的请求、进程被杀时排着的请求。它们都没写任何东西，也没占额度，用户再申请一次即可。注册的邮件在注册事务提交之后才入队，丢了（worker 没在运行、队列满、投递前进程崩溃）时分两种：地址空闲时，账号停在待激活、没收到邮件，在注册窗口内用"重新发送激活邮件"恢复；地址已被占用时没有账号，只有名字的保留，给地址主人的通知就不会再寄出，"重新发送激活邮件"也找不到它（地址主人登录或重置密码不受影响）。
- **配置**：`FlowStores::connect(&ready, TokenKeys, CooldownKey, RuntimeId, &AuditLogStore, SecondFactors)` 从同一个 `ForgeReady` 连账号、链接、额度、发件箱、审计五个 store 和第二因子（`SecondFactors::Mfa(MfaStore)`，或没有第二因子表的产品用 `SecondFactors::None(NoSecondFactors)`，后者在库里有第二因子表时启动就拒绝），flows 自己开的事务和这些 store 不可能落在两个库上；接收产品事务的入口（`register_in`、`administer_in` 等）不检查事务属于哪个库，产品要在同一个 `ready` 的库上开这些事务；`RuntimeId` 是发件箱 store 的进程标识（投递只插行）。审计 store 传产品已经建好的那一个（它的 `AuditWriter` 用的那个）：flows 用它的 handles 在 `ready` 上重新连接，所以缺审计表时启动就被拒绝（`StoreNotReady`），审计行总落在 flows 事务所在的库里（#606）。产品的那个审计 store 也应从同一个 `ready` 连出来，这样 writer 和 flows 记进同一个库；这一点只写在文档里，不做检查。产品的迁移要带上账号、验证、`aster_forge_mail` 和 `aster_forge_audit` 的迁移集。`FlowPolicy::new(usernames, PasswordSignIn, MailPolicies { password_reset, activation, email_change }, email_codes, address_taken_notices, PublicSiteOrigins)`（`email_codes` 只在 feature `mfa` 下有），重置和改邮箱各一个 `MailPolicy::new(lifetime, LinkAllowances::new(new_links, repeats))`，激活只给 `LinkAllowances`（链接寿命来自注册窗口，见“从未激活的账号被删除”，#827），按字段名传，不会互相传错（#737），`address_taken_notices` 是地址被占用通知的额度（`Allowance`），`PublicSiteOrigins`（`aster_forge_utils::url`，产品运行时配置里的 `public_site_url`，有序、已规范化）是邮件链接可以指向的公开源站，可以是空的（新装的实例在首个管理员完成设置前还没有），策略照样能建（#737）。每个寄链接的入口（重置、激活、注册待激活、改邮箱、邀请、外部登录的邮件步骤）都收请求的 `&RequestOrigin`：由 `aster_forge_middleware::client_ip` 的客户端地址中间件按可信代理解析一次（连接自己的 scheme 和 `Host`，转发头 `X-Forwarded-Proto` / `X-Forwarded-Host` 只认可信代理），handler 用 `web::ReqData<RequestOrigin>` / `Extension<RequestOrigin>` 取，产品不要从请求头自己拼（Actix 的 `ConnectionInfo` 对任何客户端都信转发头）。Forge 取它命中的那个已配置源站（默认端口和不写端口视为相同），没命中就取第一个，伪造的 `Host` 不会出现在链接里；一个都没配置时这次请求被拒绝（`RequestRefused::NoPublicOrigin` / `FlowError::NoPublicOrigin`），什么都不写，产品照自己的“需要配置公开站点地址”回答。选定的源站在请求时就固定下来，跟着排队的请求走，链接 URL 写进发件箱的 payload，之后换策略也不改已经排队的邮件。产品在保存配置时，开着寄链接的功能却没有公开站点地址就拒绝（和没配邮件就不能开邮件功能是同一个规矩）。`http://` 源站也接受，是运维的部署选择（比如局域网）：落地页的 POST 这时明文传 token，风险由部署承担；`with_delivery_deadline` 设投递时限（1–60 秒，默认 10 秒），激活和清理未激活账号的每个事务也受它限制；`with_registration_window` 设注册窗口（默认一天）；`AccountFlows::set_policy` 运行时替换，策略的每一部分从下一个请求（注册、投递）起生效，已经排队的重置在密码登录关闭后被丢弃，签发时写进行里的值（`registration_expires_at`、链接的过期时间）不变，链接再寄一次时过期时间只会提前、不会延后。用途是 Forge 的 `PASSWORD_RESET`、`ACTIVATION`、`ADDRESS_TAKEN_NOTICE`。
- **hook**（`AccountHooks`，没有默认实现，出错整个事务回滚；每个异步 hook 在产品的 impl 里都能直接写成 `async fn`，签名从不出现阶段类型或锁序泛型，拿事务的 hook 只拿 `TransactionRef`，#690、#704）：`lock_profile_in`、`admits_in`（异步，账号锁下，在事务里读产品自己的行）；`has_passkey(account)`（异步、不带事务：产品报这个账号有没有 passkey，给 `AccountFlows::reverify_methods` 用，Forge 不持 passkey 行）；`may_administer_in(txn: TransactionRef, AdminActor, AdminRequest)`（异步，只给产品自己 SQL 用的事务，管理员的每一种请求都问它一次：建号、变更、删除、释放名字，见下面的管理员操作和"删除账号"，#721）；`admits_new_address_in`（异步，账号锁下，改邮箱时产品的地址策略）；`account_recovered_in`（异步，Forge 的锁都拿完之后，每次重置后产品清掉自己的待办）；`email_code_factor_in`（异步，账号锁下，feature `mfa`：邮件验证码是不是这个账号的第二因子）；`account_deleted_in`（异步，Forge 的锁都拿完之后，删除账号时关掉公开访问；清理任务由 Forge 在同一事务里入队）；`purge_effects()` 和 `purge_deleted_in(txn, &DeletedAccount, &mut Self::PurgeEffects) -> PurgeStep::{More, Done}`（异步，删除第二步的一批，见"删除账号"）；`flow_mail(&FlowMail, Option<&Profile>, &Context) -> MailOutboxDraft`（`FlowMail::Link(LinkMail)`、`FlowMail::AddressTaken(NoticeMail)`、重置完成或设临时密码后的 `FlowMail::PasswordChanged(NoticeMail)`，移除第二因子后的 `FlowMail::SecondFactorRemoved(NoticeMail)`，改邮箱时给被占用地址主人的 `FlowMail::AddressInUse(AddressNotice)` 和给旧地址的 `FlowMail::EmailChanged(AddressNotice)`；`profile` 是这次投递的 `lock_profile_in` 锁到的产品 profile 行（重发的链接和地址被占用的通知有它，注册的激活邮件也走投递这条线，一样有），投递线之外组出的信都是 `None`，产品这时按用户名落款。草稿只有 `template_code`、`to_name` 和 `payload_json`；幂等 key、收件地址和 `supersede` 不是钩子的字段，Forge 自己填（收件地址由 Forge 从流程和锁下读到的账号地址决定）。**链接的 URL 由 Forge 生成**（#737）：`LinkMail::url(page)`、`ExternalStepMail::url(page)`、`InvitationMail::url(page)` 是请求时选定的公开源站 + 产品选的页面路径（`LinkPage::new("/…")`，声明成 `const`，编译期检查：一个开头的 `/`、只含 RFC 3986 路径字符，不含 `?`、`#`、`%`）+ 片段里的 secret（`#token=…`，外部登录的邮件步骤再加 `&pending=…`）。邮件里没有别的办法拿到 secret：片段不会随请求发给服务器，邮件扫描器预取 URL 也消费不了链接。落地页用脚本读片段、用 `POST` 提交（`GET` 绝不能消费链接，预取走的就是 `GET`，RFC 9110 §9.2.1）；浏览器不会把片段放进 `Referer`）、`flow_audit(&FlowAudit, &Context) -> Option<AuditLogDraft>`（`FlowAudit::event()` 是 `AccountEvent`：寄出的链接、地址被占用的通知、激活、被拒绝的激活、错误密码、密码已重置、凭据已移除、被拒绝的重置、管理员变更 `Administered(action)` 和被拒绝的管理员变更 `AdministrationRefused(action)`；`FlowAudit::actor()` 是操作者；`FlowAudit::identity()` 是 `IdentityLinked` 和 `IdentityUnlinked` 命名外部身份的 `IdentityAudit`（provider id、namespace、subject），其他事件是 `None`；`FlowAudit::account()` 是 `AuditedAccount::{Live, Deleted, NotCreated}`，`id()` 在前两者是账号 id、被拒的建号（`NotCreated`）是 `None`，只有释放已删除账号的名字时是 `Deleted`）：同步，不拿事务，只组草稿（不带幂等 key）；产品按自己的审计范围配置（总开关和动作掩码）拒绝记录时返回 `None`，Forge 不写审计行、事务照常进行，这是返回 `None` 的唯一理由。幂等键归 Forge：每封信、每条审计 Forge 都新生成一个（`FlowMail::idempotency_key()` / `FlowAudit::idempotency_key()`、`FlowMail::recipient()` / `FlowMail::supersede()` 在 #1011 后都是 crate 私有的），重发的链接也是单独一封信、一条审计；产品钩子无法覆盖 key、收件地址或 `supersede`。信的 `supersede` 由 Forge 决定（#149）：链接和地址被占用的通知是 `MailSupersede::Unsent`，同一流程发给同一账号的新信取代还没发出的旧信；变更通知（密码已修改、第二因子已移除）是 `Never`，每一封报告一次变更。收件地址由 Forge 填成锁下读到的账号地址。在事务里写的 hook 只有两个，都是异步、拿事务，因为只有产品知道自己的行：`remove_unactivated_in`（账号锁下）在删除未激活账号前删掉或解除指向账号的行；`remove_credentials_in`（Forge 的锁都拿完之后，锁序的最后一段）在地址既未证明也未假定的账号重置密码时删掉不用登录就能进来的东西（产品自己的会话类凭据、passkey、应用或 WebDAV 密码，以及用 `aster_forge_external_auth` 的 `delete_account_in` 删外部身份），第二因子保留。`is_retryable`。`MailFlow` 不是 `non_exhaustive`：产品的 match 覆盖每个流程，加流程时是编译错误而不是套错模板。

产品要实现的 hook 和要处理的 `FlowMail` 变体只取决于它开的 feature（#696）：没开的 feature 不会调用的 hook 和信件，产品既看不到也不用写。

| feature | `AccountHooks` 方法 | 其他 trait | `FlowMail` 变体 |
| --- | --- | --- | --- |
| `accounts` | `lock_profile_in`、`admits_in`、`has_passkey`、`flow_mail`、`flow_audit`、`remove_unactivated_in`、`remove_credentials_in`、`account_deleted_in`、`purge_effects`、`purge_deleted_in`、`admits_new_address_in`、`account_recovered_in`、`may_administer_in`、`is_retryable`（14 个，另有关联类型 `Error`、`Profile`、`Context`、`PurgeEffects`） | | `Link`、`AddressTaken`、`PasswordChanged`、`AddressInUse`、`EmailChanged` |
| `+ mfa` | `email_code_factor_in` | | `SecondFactorRemoved`、`EmailCode` |
| `+ external` | `account_created_in`（只有外部登录建号时调用） | `ExternalHooks::{lock_provider_in, delete_provider_row_in}` | `ExternalMailStep`、`SignInMethodAdded` |
| `+ invitations` | （`may_administer_in` 多一个 `AdminRequest::Invite` 分支） | | `Invitation` |

AsterYggdrasil（`accounts` + `external` + `invitations`，#828）实现 15 个方法和 `ExternalHooks`，`flow_mail` 处理 8 个变体（含 `Invitation`）；它原来为 `mfa` 的两封信写的恒返回错误的分支不再需要，邀请的信件和 `AdminRequest::Invite` 要真正处理。AsterDrive（`accounts` + `mfa` + `invitations` + `external`）实现 16 个方法和 `ExternalHooks`，处理 10 个变体。`account_recovered_in` 仍然必须实现、没有默认值：重置之后产品要不要清掉自己的待定改动只有产品知道（47 2026-12-12）。

### 注册与激活（`flows`）

- **注册（开启激活）**：地址空闲和已被占用时回答一样，两条路径的事务形状也一样。`AccountFlows::register_in(auth, NewRegistration { username, email, password, standing, request })`（`request` 是请求的 `RequestOrigin`，待激活的注册按它选定链接的源站；没配置源站时，地址空闲和被占用都一样在写任何东西之前回答 `FlowError::NoPublicOrigin`）（`password` 是 `hash_new_password` 给出的 `&NewPasswordHash`）先认领用户名（用户名保留表 `aster_forge_auth_username_holds` 里一次 upsert，锁住这一行：同名的并发注册要等它）；仍被保留的用户名回答 `Registration::UsernameTaken`。地址空闲时按策略当时的窗口插入账号，回答 `Registration::Created { created, then }`，产品用 `created.auth()` 插入自己的 profile 行；`then` 按新账号的生命周期状态给出下一步：待激活时是 `AfterRegistration::Activation(mail)`，可以立即登录（`Assumed`）时是 `AfterRegistration::SignIn(first_factor)`，即注册时的密码作为第一因子，和密码登录给出的一样，不用再哈希一次密码，提交后照常 `lock_first_factor` 再走第二因子（#682）。这个第一因子只在注册事务提交之后有效：从事务的结果里拿出来，不要留住回滚或重试掉的那次尝试给出的：它按账号 id 和会话版本认账号，SQLite 会把回滚掉的插入的 id 再分给下一个账号（版本同样是 1），留下的因子就会让那个账号登录；地址已被占用时把用户名保留同一个窗口（一次 update），回答 `Registration::AddressTaken(notice)`，给出给地址主人的通知。`Assumed` 的注册不保留名字，地址被占用时回答 `Registration::EmailTaken`（不隐藏）。事务提交后 `queue_registration_mail(mail, ctx) -> Result<(), RequestRefused>` 入队：`Err(WorkerStopped)` 或 `Err(Full)` 表示没入队（注册已经提交，回答照旧，产品照实记下这次没寄出去，用户在窗口内通过“重发激活邮件”恢复），`Ok(())` 由 worker 写链接、额度、邮件和审计，或在通知自己的额度里（`ADDRESS_TAKEN_NOTICE`，按地址，比如每小时 1 次、每天 3 次）通知主人（"有人想用你的地址注册，请登录或重置密码"），不占用主人自己的激活邮件额度。保留期内再注册这个用户名，两种情况都回答"用户名已被占用"。仍可能区分两者的只剩时间：一次小写入对另一次小写入（插入账号对更新保留）。窗口过后两者也在同一轮、同一位置释放（见下一条）。用户名被占用时照旧立即回答。
- **审计行不随账号删除**：审计只追加，有自己的保留期；从未激活的账号被删除时，Forge 不删它的审计行（`flow_audit` 的文档提醒产品别把明文邮箱放进 details）。
- **从未激活的账号被删除**（47，2026-12-09；导入的账号除外，2026-12-10）：`register_in` 给待激活的新账号记一个窗口截止时间（认领时间加策略当时的 `RegistrationWindow`，`Account::registration_expires_at`，账号表的可空列 `registration_expires_at`，在尚未发布的 `m20261208_000001_accounts` 条目里），名字也保留到这个时间；其他账号（包括导入的）没有截止时间，永远不会被这样删除。截止时间只表示从此可以删除：删除发生在 `AccountFlows::upkeep`（#706）运行的 `AccountFlows::delete_unactivated(limit)` 在它之后的下一轮，产品的 hook 也可以保留账号。`delete_unactivated(limit)` 是产品唯一的注册维护任务：先删占位行（不释放任何名字），再按 `(held_until, username)` 的顺序逐页读出本轮开始时已过期的保留，每个名字一个事务，直到释放了 `limit` 个名字或没有剩下的。所以 `limit`、积压或中断只会在这个顺序上的一个位置截断，同一个名字无论地址空闲还是被占用都在同一轮释放。一个事务里：用 `SKIP LOCKED` 锁住保留（被注册认领中就跳过），锁下再判断（仍是读到的那一行、按锁后的时钟已过期）；查这个名字的存活账号并锁住它，持有它的事务（激活、投递、管理员）要等：跳过的话，账号主人（探测者）可以用持有账号锁的办法让地址空闲的名字比地址被占用的名字晚一轮释放，等待则让两者在同一轮释放；有几条路径会在持有账号锁时认领保留（管理员建号、管理员改名、外部登录建号的下一个候选名，完整清单见“账号与锁序”里的“锁序之外的等待”），名字正好是它们锁住的账号的名字（比如管理员用自己的名字建号）时会和释放成环。数据库打破这个环：被选中的一方得到可重试的死锁错误（`FlowError::is_retryable`）；释放在投递时限内重试；重试时保留被占就跳过，重试用完就结束这一轮（和其他错误一样），两种情况保留都还在，下一轮会重新读到并释放它；建号或改名由产品重试（名字反正已被占用）。每次释放受投递时限（`DeliveryDeadline`）限制，超时时服务器端取消正在执行的语句，这一轮以 `DbError::PastDeadline` 结束；为了让这种结束也不取决于账号主人，注册者能触达的路径都不会持有已过窗口账号的锁：每个流程的投递都在锁账号之前就拒绝，激活链接随窗口失效、在锁之前就拒绝，登录根本找不到待激活的账号。锁下再判断；仍待激活且窗口已过的，经产品的 `AccountHooks::remove_unactivated_in` 删掉或解除所有指向该账号的行（返回 `ExpiredRegistration::Keep` 保留账号，事务整体回滚，保留也留下），再删它的额度槽和链接，然后彻底删除账号行；已激活的账号保留名字，只删保留；产品保留的账号仍然在顺序最前面，每一轮都会再问一次 hook，直到管理员激活或删除它；最后删除保留，用户名（和被删账号的地址）从提交起重新可用。结果是 `Removed { holds, accounts, placeholders, kept, skipped }`；`limit` 计的是释放的保留数（`holds` 加 `accounts`），`holds` 里也包括已激活账号的保留（名字仍归账号）。**跳过、继续这一轮**（计入 `skipped`，每个记一条 WARN，下一轮重试）：产品 hook 失败，或数据库以完整性错误拒绝删除账号行（产品留下的指向账号表的键，或抛出完整性错误的产品触发器；SQLite 把 `RESTRICT` 键报成触发器错误）。**中止这一轮**（返回错误，之前已提交的释放保留）：其他所有错误，包括数据库或 Forge 自己的 store 出错（删额度槽或链接、读或锁保留和账号、时钟），以及抛出其他类别错误的触发器（PostgreSQL 的普通 `RAISE EXCEPTION`，`P0001`）。激活链接没有自己的有效期（#827）：它活一个注册窗口（寄出时策略里的 `RegistrationWindow`），且不超过账号自己的窗口截止时间，所以窗口内晚寄的链接随窗口一起失效，窗口改了之后寄出的链接按新窗口算（账号已有的截止时间不变）；导入的待激活账号没有自己的截止时间，链接活一个窗口。窗口过后不再寄激活邮件；被保留的账号从此只能由管理员激活或删除。发布说明：升级后注册、窗口内没有激活的账号会被删除；导入的待激活账号保留，直到激活、重置密码或管理员开通。
- **激活（D1：激活需要密码）**：`confirm_activation(link, password, source, ctx)`。链接无效时不做哈希直接拒绝；密码经产品的 `CredentialVerifier` 校验（一次哈希，带退避，按账号的用户名分桶，和登录一样）；然后在一个事务里锁账号，要求仍在等待激活、状态正常、地址仍是链接上的、会话版本和密码校验时一致，产品的 `lock_profile_in`、`admits_in` 通过，才把地址标记为已证明、清空激活额度、消费链接并记审计。回答是 `Activation::Activated(FirstFactor)`（继续走登录和第二因子）、`LinkNotValid`、`WrongPassword`、`Backoff`；被拒绝的有效链接记 `ActivationRefused`，其他什么都不写；有效链接配错误密码记 `ActivationFailed`（单独一个短事务，锁账号后记录）。验证器的用户名规则解析不了账号存储的用户名时回答 `LinkNotValid` 并记 WARN。需要更强哈希的密码不在这里重新哈希，下一次密码登录时处理。
- **关闭密码登录时**：没有本地注册（`register_in` 返回 `FlowError::Disabled`，什么都不写），也不能再申请激活邮件（`RequestRefused::Disabled`）。之前寄出的链接仍然要密码才能激活，回答 `ActivatedSignInAnotherWay`（地址已证明，但不发第一因子，用户通过关联的登录方式或在重新开启密码登录后登录）。只用第三方登录的实例通过登录提供方创建账号，由提供方自己的邮件步骤证明地址，不走激活链接。

### 邀请（`invitations`，#683）

管理员邀请一个地址，Forge 把链接寄到这个地址，接受邀请时建账号，地址算已证明：链接只经邮件离开 Forge（47 定的方案 A，2026-12-11：没有 `invitation_url`，产品的列表和管理接口里也拿不到链接）。邀请存在账号领域的 `aster_forge_auth_invitations` 表里（条目 `m20261212_000001_invitations`），链接是账号流程的验证 token（crate 私有的目的 `com.astercosm.forge.auth.invitation`，主体 `com.astercosm.forge.auth.invitation#<id>`）。谁能邀请由产品的 `may_administer_in` 决定（`AdminRequest::Invite`，和 `create_account_in` 的 `AdminRequest::Create` 一样）；撤销只收回访问，不问 hook，是产品路由的规则，新账号的 profile 行由产品在接受的事务里写，地址规则由产品在签发和接受之前检查。

- **签发**：`issue_invitation_in(auth, &by, &email, &RequestOrigin, ctx, wake: &mut MailOutboxWake) -> InvitationIssue::{Issued(Invitation), EmailTaken, AllowanceUsedUp { retry_after }, SignInAgain, Refused}`，在产品的事务里。`wake` 是产品事务的 `MailOutboxWake`，邀请的 `create_in` 会 arm 它，提交后由事务边界的 `TransactionEffects` 唤醒发件箱 dispatcher。依次：锁住 `by` 并按锁下的会话判断；在这个锁下问产品的 `may_administer_in`（`AdminRequest::Invite`），拒绝时回答 `Refused`，只写一条 `AdministrationRefused(Invite)` 审计（`AuditedAccount::NotInvited` 带上地址），不占额度；地址的额度（每分钟 1 封、每天 5 封，用完 `AllowanceUsedUp`，什么都不写；额度行也让同一地址的两次签发互相等待。每分钟一封的窗口按锁后读的时钟判断，等过另一个签发的那一个会被拒绝（`AllowanceUsedUp`）。超过一分钟时同一地址可能同时有两条待定邀请，接受时在锁下判断（`EmailTaken`））；读谁有这个地址（任何存活账号，包括停用和待激活的，都是 `EmailTaken`，只留下额度名额：对已有账号的地址签发也算一次）；读出这个地址仍是待定的邀请，逐个按主键锁住，按邀请生命周期撤销（连同链接）；插入新邀请，寿命取策略当时的 `FlowPolicy::with_invitation_lifetime`（默认 7 天），铸链接、寄 `FlowMail::Invitation`。密码登录关闭时 `FlowError::Disabled`（受邀者要设密码），什么都不读。
- **列表**：`AccountStore::invitation_page(limit, cursor: Option<&DateTimeIdCursor>) -> CursorPage<Invitation, DateTimeIdCursor>`，按签发时间、id 降序，总数和这一页在同一个只读快照里读出，每个邀请按读到时的时钟判断状态（过期的待定邀请显示为 `Expired`）。已接受的邀请不再有地址（账号有它），`issued_by` 是 `Option`（命令行签发为 `None`）。
- **撤销**：`revoke_invitation_in(auth, &by, id) -> InvitationRevoke::{Revoked, NotPending(Invitation), NotFound, SignInAgain}`，在邀请行的锁下由生命周期决定，撤销链接。
- **查看和接受**：受邀者的页面先用 `find_invitation(token) -> Option<FoundInvitation>`（事务之外的普通读）显示地址和截止时间，未知、格式不对、过期、已接受、已撤销一律 `None`（链接随邀请一起失效）。接受是 `accept_invitation_in(auth, found, &username, &password, ctx) -> InvitationAcceptance::{Accepted(NewlyCreated), UsernameTaken, EmailTaken}`：密码先用产品的 verifier 哈希（`hash_new_password`）；账号生命周期的 `Event::AcceptInvitation` 决定账号（认领名字、插入，再证明地址），然后在邀请行的锁下由邀请生命周期接受它、消费链接，最后记 `CreatedThroughInvitation` 审计。期间邀请被撤销、接受或过期是 `FlowError::InvitationEndedMeanwhile`（账号已经插入，返回错误让事务回滚）。不受产品的开放注册开关影响：邀请就是为此。产品用返回的见证写自己的 profile 行。

邀请生命周期（`accounts::lifecycle::invitation::next`，纯函数，下表由测试生成，`ASTER_FORGE_UPDATE_INVITATION_TABLE=1` 重写）：

<!-- invitation-table:start -->

| State | Issue | Issue, refused by the product | Issue, allowed | Issue, allowed (Nobody) | Issue, allowed (LiveAccount) | Supersede | Revoke | Accept |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Absent | needs: the product's decision | refused: ProductRefused; audit admin_invited_refused | needs: who has the address | → Pending; Insert, MailLink | refused: EmailTaken | refused: NotPending | refused: NotPending | refused: NotPending |
| Pending | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: Exists | → Revoked; End, RevokeLink | → Revoked; End, RevokeLink | → Accepted; End, ConsumeLink |
| Expired | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: NotPending | refused: NotPending | refused: NotPending |
| Accepted | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: NotPending | refused: NotPending | refused: NotPending |
| Revoked | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: Exists | refused: NotPending | refused: NotPending | refused: NotPending |

<!-- invitation-table:end -->

### 密码重置确认（`flows`）

- **打开页面**：`preview_password_reset(link)` 只读，做和确认一样的检查（链接、账号状态、地址、窗口、密码登录开关），回答 `ResetPreview::KeepsCredentials`（地址已证明或已假定）、`RemovesCredentials`（地址既未证明也未假定：重置会移除 passkey、关联登录、应用密码，第二因子保留，页面在设新密码之前就说明）或 `LinkNotValid`。产品的 `lock_profile_in`、`admits_in` 只在确认时问。
- **确认**：`confirm_password_reset(link, new_password, ctx)` 是重置链接设密码的唯一入口。无效、过期、已用的链接，以及账号已不接受的链接（停用、地址已变、注册窗口已过、密码登录关闭），在哈希之前就回答 `LinkNotValid`；新密码不满足验证器的密码策略回答 `PasswordRejected(PasswordRejected)`，也不哈希。新密码经 `hash_new_password` 检查策略后在锁外哈希一次。然后在一个受投递时限限制的事务里锁账号，再检查一次：密码登录开关从当前策略读，所以策略关掉之后之前寄出的链接立刻失效、什么都不写（`set_policy` 不删任何东西），重新打开后仍有效的链接又能用；窗口已过的待激活账号锁前锁后都拒绝；产品的 `lock_profile_in`、`admits_in` 不通过时只记一条 `ResetRefused` 审计。通过后：设密码、清掉 `must_change_password`、地址标记为已证明（窗口内的待激活账号由此离开窗口，清理不再删除它）、访问复查到期、会话版本加一（所有会话结束）；清掉待确认的新地址；清空重置额度、消费链接（期间被别人用掉则整体回滚，回答 `LinkNotValid`），并删掉这个账号的其他所有链接和验证码（待确认的改邮箱、激活，任何用途）：重置之前签发的东西在重置之后一律失效；地址既未证明也未假定的账号在锁序最后一段经 `remove_credentials_in` 移除凭据（已假定的账号和已证明的一样保留凭据）；最后写"密码已修改"通知和审计（`PasswordReset`，移除了凭据时另加 `CredentialsRemoved`），提交后唤醒发件箱 consumer。回答 `PasswordReset::Reset(ResetDone)`：`first_factor()` 是一个和密码登录一样的第一因子（继续走第二因子，重置不删第二因子），`credentials()` 说明凭据是保留（`ResetCredentials::Kept`）还是移除（`ResetCredentials::Removed`）。
- **访问复查**：重置后账号的新会话限制为 `ReviewAccess`（如果同时要改密码，`MustChangePassword` 优先），bearer 会话（启动器）被拒绝；复查页面上的删除（不认识的 passkey、应用密码等）各自在自己的请求里用 `AccessReviewProof` 加锁。结束复查见下一节。

### 结束访问复查（`flows`，#689）

- **唯一入口**：`AccountFlows::finish_access_review(&Sessions, &AccessReviewProof, lifetimes, ctx) -> AccessReviewFinish`，在重置打开的那个会话里调用（产品的 `POST /auth/access-review/finish`）。`AccountStore` 上不再有结束复查的公开方法：只清标记、不换会话的话，复查会话（refresh 照抄行上的 restriction）会一直受限，用户只能登出再登录。
- **一个事务**：`lock_session(proof, Recency::Any)` 锁住账号和会话行：会话已结束、账号不能登录、会话版本已经变了，回答 `SignInAgain`，什么都不写。然后按账号生命周期判断（`Event::FinishAccessReview`）：账号不能登录（停用、待激活）时生命周期拒绝（`Reason::MayNotSignIn`，`lock_session` 已经排除，流程回答 `SignInAgain`）；没有到期的复查回答 `NothingToDo`，什么都不写，会话照旧；**主人只能在重置打开的会话里结束复查**（47，#689）：复查期间不存在别的会话（见下一条），所以会话不是用 `ResetDone::first_factor()` 登录的（`HeldSession::origin()` 是 `SessionOrigin::SignIn`）时生命周期回答 `AccessReviewInProgress`，流程当作 Forge 的 bug 返回 `FlowError::LifecycleMismatch`，什么都不写；否则清掉 `access_review_due`，**会话版本加一**，结束其他所有会话（它们也都受复查限制）和还在等第二因子的登录，当前会话**接续到新版本**（`Sessions::CarryOver`：行上换版本、按账号现在的状态重算限制、发一对新 token，旧的一对和旧 refresh token 随旧版本失效，登录时间不变），回答 `Finished(IssuedSession)`；记 `AccountEvent::AccessReviewFinished` 审计（主人自己操作，`actor()` 是 `None`），不寄信。
- **复查期间只有重置的登录**（47，2026-12-11）：复查到期时，`lock_first_factor` 对重置以外的第一因子（密码、passkey、外部 provider；邮件验证码只是第二因子）回答 `SignInLock::AccessReviewInProgress`，由生命周期的 `Event::SignIn` 决定，什么都不写。产品提示「请在重置密码的那个会话里完成复查，或者重新重置」。重置让会话版本加一，之前的会话和等第二因子的待定登录都已结束，所以复查期间账号只有重置打开的会话；`continue_sign_in` 遇到不是重置开始的待定登录（只有直接改库才会有）时返回 `AccountStoreError::LifecycleMismatch`，什么都不写（事务回滚，该行到期后清理）。复查结束后别的登录照常。
- **管理员的临时密码或要求改密码也结束复查**（47，#689、#1013）：`AdminChange::TemporaryPassword` 和 `AdminChange::PasswordChange(PasswordChangeDue::Required)` 在复查到期时同时清掉 `access_review_due`（管理员为账号担保），和其他审计一起记 `AccountEvent::AccessReviewFinished`，`actor()` 是管理员；会话版本照常加一，重置打开的会话也结束（之后回答 `SignInAgain`）。账号用临时密码登录，受限于必须改密码（`MustChangePassword`），不再受复查限制；同一批里还免除了改密码（`PasswordChange(Waived)`，#720）时，登录不受任何限制，这是预期的（47），不想要的产品在 `may_administer_in` 里看到 `target.access_review_due()` 时拒绝这项免除。只允许部分管理员担保的产品，在 `may_administer_in` 里看到 `target.access_review_due()` 时对其他管理员拒绝这项变更。管理员的其他会结束会话的变更（停用、结束会话、移除第二因子、改邮箱）不结束复查，重置打开的会话随之结束，别的登录仍被拒绝：主人要重新重置。
- **限制按账号重算**：还要改密码（`must_change_password`）时新会话是 `MustChangePassword`，改完密码（`change_password`）才不受限；否则不受限。
- **完整会话也能造 `AccessReviewProof`**：没有到期的复查时回答 `NothingToDo`。复查到期和不受限的会话不会同时存在：重置让会话版本加一，之后签发的会话都受复查限制。
- **哪个会话是重置的**：重置的第一因子（`FirstFactor` 里带着来源）打开的会话在会话行上记 `opened_by_reset`；账号要第二因子、登录分两次请求完成时，待定登录行也记它，完成时带到会话上。refresh 和改密码的接续都保留它，bearer 会话从不是（CHECK 约束）。再次重置让会话版本加一，之前重置打开的会话结束，新一次重置打开的会话成为唯一能结束复查的会话。
- **同一个会话结束两次**：第二次用的证明还是旧版本，锁下发现版本已变，回答 `SignInAgain`（新的一对是第一次回答里的那一对）；用新的一对再调用回答 `NothingToDo`。并发的两次只有一次 `Finished`。
- **出错**：store 或 hook 出错、在提交之前超过投递时限（`DbError::PastDeadline`，`commit_in_flight` 为假），什么都没写；`FlowError::Database(error)` 且 `error.kind() == DbErrorKind::OutcomeUnknown`（包括截止时间打断了正在执行的 `COMMIT`）时复查可能已经结束，旧的一对可能已经失效，让用户重新登录。

### 管理员操作（`flows`）

- **唯一入口**：`AccountFlows::administer_in(held, &[AdminChange], ctx, wake: &mut MailOutboxWake)`，一批变更全有或全无（47，2026-12-10）：产品原来一次请求改多个字段（Drive 和 Ygg 的管理员 PATCH），现在一次调用。`wake` 是产品事务的 `MailOutboxWake`：批里写的通知会 arm 它，事务边界在提交成功或结果未知时唤醒发件箱 dispatcher。`held` 来自 `AccountStore::lock_for_admin`（操作者和目标按 id 顺序加锁，操作者的会话在锁下判断；产品为这批变更选 recency，比如含临时密码时用 `Recent`），在产品自己的事务里执行，由产品提交。同一种变更出现两次，或停用和临时密码同在一批，或 prove/unprove 与激活、改邮箱同在一批（一次保存里对同一个 standing 的两个决定），在做任何事之前就拒绝（`FlowError::ConflictingChanges`，产品的 bug）。先对每项变更问 `may_administer_in`，有一项被拒就整批拒绝；然后按固定顺序（状态、激活、email standing、改名、改邮箱、临时密码、是否要求改密码 `PasswordChange`、第二因子、结束会话）在任何写入之前做完所有检查，每项检查读的是前面变更之后的账号（所以同一批里可以先激活再改名），被拒、名字被占用或待激活时什么都不写；最后按这个顺序写入，会话版本只加一次，每项变更各自写通知和审计。返回 `Administered`：锁推进到锁序的最后一段、整批的结果（`AdminOutcome::{Done, NothingToDo, UsernameTaken, AwaitsActivation, Refused}`）、写入了哪些变更（`done()`）、是否写了通知邮件（`mailed()`）。产品自己的列（角色、配额）在同一把锁下写，只在结果不是拒绝时写；Drive 的"不能把最后一个管理员降级"不是 `AdminChange`，也在这里、同一把锁下判断。没有别的公开写入口。
- **产品的决定**：`may_administer_in(txn, actor, request)`（异步，没有默认实现，#721：一个 hook 代替原来的三个）对管理员的每一种请求问一次：`AdminRequest::{Create { new }, Change { target, change }, Delete { target }, ReleaseName { target }, Invite { email }}`，产品用一个 `match` 写一次自己的规则（撤销邀请不问：它只收回访问）。它在操作者的锁下运行（会话已在锁下判断过；命令行没有锁），变更、删除和释放名字时也在目标的锁下（两者按 id 升序）。`txn` 是 `TransactionRef`，只给产品自己的 SQL：按 id 读操作者和目标的 profile 行（角色），按 id 升序加锁，做产品自己的守卫：最后一个有效管理员（管理员哨兵锁，再加锁计数）、团队、配额；账号行只经 `AccountStore` 的普通读（`find_many_in`）读，不加锁。`actor` 是 `AdminActor::{Account(id), Offline}`（服务器命令行是 `Offline`）。每项变更在任何写入之前各问一次，`target` 是加锁时的账号，不是批里前面变更之后的样子。批里任何一项返回 `Permission::Refused`，整批拒绝：每个被拒的变更记一条 `AdministrationRefused(action)` 审计，其他什么都不写。两个产品原来按 `id == 1` 特判，改由这个 hook 判断。
- **各项变更**：
  - `PasswordChange(PasswordChangeDue::Required)`：设"必须改密码"并让会话版本加一，所有会话结束（47，2026-12-09）；新会话限制为 `MustChangePassword`，只有 `PasswordChangeProof` 能用，启动器拿不到 bearer 会话。已经要求改密码时照样写一次、照样结束会话。复查到期时同时结束复查并记 `AccessReviewFinished`（管理员是 actor；47，#1013），和临时密码一样。
  - `PasswordChange(PasswordChangeDue::Waived)`：管理员免除改密码（47，2026-12-12，#720：无条件，是管理员的决定，不是 Forge 的）。要求改密码时清掉标记、会话版本加一，所有会话结束，下一个会话不再受改密码限制（复查到期时仍受复查限制 `ReviewAccess`）；密码本身不动（没有密码的账号仍然没有）。没有要求时 `NothingToDo`，什么都不写。紧跟在 `TemporaryPassword` 之后（同一批或下一批）也照样免除：临时密码继续有效、登录不受改密码限制；复查到期时同一批的临时密码结束复查，于是登录不受任何限制。这是预期行为（47）；不想要的产品在 `may_administer_in` 里看到 `target.access_review_due()` 时拒绝这项免除。审计是自己的 `admin_password_change_waived`，不寄信。产品的 `may_administer_in` 照样能拒绝它（比如只让部分管理员免除）。两者是同一种变更（一批里只能出现一次，`AdminAction` 分成 `RequirePasswordChange` 和 `WaivePasswordChange`）；产品把 PATCH 的 `must_change_password: Option<bool>` 映射成这一个变更。
  - `TemporaryPassword(&NewPasswordHash, OtherWaysIn)`（哈希由 `CredentialVerifier::hash_new_password` 在锁外算：先查登录用的字节上限，再查密码策略，所以不会因为过长的临时密码把账号锁死；重置、改密、注册、建号用的也是这一个入口）：写哈希、必须改密码、会话版本加一、结束未用的重置链接、寄"密码已修改"通知；地址状态不变（待激活的账号仍然不能登录，要能用就在同一批里加 `Activate`）；`OtherWaysIn::Remove` 同时经 `remove_credentials_in` 移除不用登录就能进来的东西（第二因子保留）。停用的账号拒绝（同一批里先 `Status(Active)` 就可以）。
  - `Status(Active | Disabled)`：会话版本加一；停用时结束重置链接，重新启用后之前的链接也不会复活。状态不变时什么都不做。
  - `EndSessions`：会话版本加一（"登出所有设备"）。
  - `Activate`：待激活的账号变成已假定（`Assumed`：管理员可以免掉地址证明，但不能代为证明，设计 §1.3），并离开注册窗口，清理不再删除它。其他账号什么都不做。
  - `Prove`（#891）：管理员断言地址已证明，任何 standing 都可以（待激活的离开等待和窗口，清理也不再删它；未核实、已假定的照常登录），`email_proven_at` 盖章为现在。已证明时什么都不做。不结束会话，不结束链接，不寄信；证明的后果从写入起生效：此后重置保留免登录的凭据（`reset_credentials`）。断言是产品的判断（`may_administer_in`），Forge 照写。
  - `Unprove`（#891）：撤回地址的证明，只对已证明的账号（其他什么都不做），落回显式目标 `Unchecked`——绝不是 `AwaitingActivation`（那会把真实账号放进注册窗口清理的删除之下），`email_proven_at` 清掉。建立在被撤回证明上的访问随它停止：会话版本加一、所有会话结束，未用的重置链接和改邮箱链接也结束（还活着的链接会重新证明刚被撤回的地址）。撤回后登录和重置的后果由 standing 的既有单一规则决定（`Unchecked` 可以登录，要停用就在同一批里加 `Status(Disabled)`——但注意 prove/unprove 和激活、改邮箱不能同批，和 `Status` 可以；重置仍可走，会清掉免登录的凭据、再由邮寄的链接重新证明地址）。不寄信。
  - `RemoveSecondFactor`：经 `SecondFactors` 删除 TOTP 和恢复码，会话版本加一，并寄通知。没有第二因子时什么都不做。
  - `Rename(&Username)`：和注册一样先认领新名字（保留也算），再用加锁的读确认别的账号（包括已删除的）没在用；占用时回答 `UsernameTaken`。旧名字从提交起空出，但窗口内激活的账号的保留还在，要到窗口结束才空出。窗口内的待激活账号不改名（它的名字被保留到窗口结束），回答 `AwaitsActivation`，同一批里先 `Activate` 就可以改。
  - `Email(&NormalizedEmail)`（K6）：先用加锁的读确认别的存活账号没在用这个地址，在用时回答 `AdminOutcome::EmailTaken`，什么都不写；否则写新地址，状态变成已假定（`Assumed`：管理员可以免掉证明，不能代为证明；待激活的保持原状），清掉待确认的改邮箱，会话版本加一，结束重置链接和改邮箱链接，给旧地址寄 `FlowMail::EmailChanged` 通知。检查和写入之间被别人抢先写进这个地址（唯一索引拒绝）时整批回滚，回答 `FlowError::AddressTakenMeanwhile`。
- **审计**：每项成功的变更记一条 `Administered(action)`（`AdminAction::as_str`，例如 `admin_temporary_password_set`），`FlowAudit::actor()` 是操作者。
- **建号**（#709）：`AccountFlows::create_account_in(auth, &Actor, NewAccount { username, email, password, must_change_password, status }, Recency, ctx) -> Created`（`password` 是 `hash_new_password` 给出的 `&NewPasswordHash`），是管理员和服务器命令行建号的唯一入口，在产品的事务里执行，由产品提交。密码登录关闭时在做任何事之前拒绝（`FlowError::Disabled`，和 `register_in` 一样）。然后锁操作者并在锁下判断它的会话（和 `lock_for_admin` 一样，登录要多新由产品传入的 `Recency` 决定：建号设置一个管理员知道的密码，和临时密码同一类风险，路由一般要 `Recent`；会话已结束或不够新回答 `Created::SignInAgain`，什么都不写）；`Actor::Offline` 是服务器命令行（首个管理员、恢复），能访问服务器的数据库就是授权，和删除、管理员变更里的 `Actor::Offline` 一样。新账号的 id 通常比操作者大，但 PostgreSQL 落后的序列或插入换新键重试可能让它更小；这无害：新行是本事务自己的插入，提交前别的事务拿不到它。建号在操作者的锁下真正会等的是锁序之外的两样：新名字的保留，以及插入前（被拒后再一次）对占着名字或地址的账号加的共享锁；那个账号的 id 可能更小、被一个正在等操作者的事务锁着（比如对两者的 `lock_for_admin`），这时由数据库打破环，一方得到可重试的错误（见“账号与锁序”里的“锁序之外的等待”）。接着经 `lifecycle::next` 从 `Absent` 决定 `Event::Create`（唯一的写入是插入：名字或地址被占由插入前的共享锁读或插入本身回答），认领名字、插入账号（`UsernameTaken`、`EmailTaken`），再由执行器记 `Administered(AdminAction::Create)`（`admin_created`，`FlowAudit::actor()` 是操作者，命令行是 `None`），核对新账号就是 `next` 给的状态（`status`、`Assumed`、密码 `Set` 或要求修改时 `Temporary`）。`status` 由 `NewAccount.status` 决定，可以直接创建 `disabled` 账号。返回的 `Created::Held` 锁在锁序最后一段，产品用它的 `auth().transaction()` 在同一个事务里写自己的行（profile、角色）。**谁能建号是产品的规则**，由产品唯一的管理员 hook 决定（#721，47 批准）：在操作者的锁下、认领名字之前问 `may_administer_in(txn, actor, AdminRequest::Create { new })`；拒绝回答 `Created::Refused`，记 `AdministrationRefused(AdminAction::Create)`（`admin_created_refused`），审计的账号是 `AuditedAccount::NotCreated(&NewAccount)`（没有 id，`id()` 是 `None`，产品用用户名命名它），别的什么都不写，名字也不认领。审计写在产品的事务里，只有产品提交才留下：先提交，再回答拒绝（`403`），和管理员变更被拒时一样。
- **不在这里**："重置登录方式"放在 K9（预建账号）。

#### 删除账号（`flows`，设计 §2.9 两步删除）

- **第一步，一个短事务**：`AccountFlows::delete_account_in(held, NameAfterDeletion::{Reserve, Release}, ctx) -> AccountDeletion::{Deleted(DeletedAccount), Refused}`，`held` 来自 `lock_for_admin`；删除是自己的入口，不在 `administer_in` 的批里。产品先由 `may_administer_in(txn, actor, AdminRequest::Delete { target })` 判断（最后一个管理员、管理员不能被删），拒绝时只记 `AdministrationRefused(Delete)` 审计。然后按锁序：账号阶段删掉它的会话和 pending sign-in；`Mfa` 删 TOTP 和恢复码；`Cooldown` 删它的发送名额（地址的名额属于地址，留着）；`Token` 删它所有用途的链接和验证码（未用的重置链接随之失效）；`Identity` 先删账号的外部身份（feature `external`，Forge 自己删），再跑 `remove_credentials_in`（产品的凭据），再跑 `account_deleted_in(txn, account)`；记 `Administered(Delete)` 审计（`AuditedAccount::Live`，删除前的账号：记下删的是谁）；最后把账号行标记为已删除（地址、地址状态、证明时间、待改地址、hash 清空，状态 `disabled`，必须改密码、注册窗口、访问复查清掉，`deleted_at`），名字保留（`Reserve`）或立即释放成 `~<id>`（`Release`）。不寄信。返回的是剩下的 `DeletedAccount`，不再交出存活账号的锁，所以之后的写入读不到一个看起来还活着的账号。
- **`account_deleted_in` 只关掉公开访问**（Drive 的分享、Ygg 的公开材质 URL）。**不做内容工作**。产品自己的锁（例如 Drive 的命名空间守卫）在这里拿，排在账号锁之后；它出错整个删除回滚。清理任务由 Forge 入队：状态机的删除转移带 `Purge::Queue` effect，执行器在产品的 hook 之后、审计之前把 `AccountPurge`（kind `com.astercosm.forge.auth.account_purge`，payload `{"account_id": …}`）放进产品的任务队列（`AccountFlows::new` 的 `tasks` 参数），和 `deleted_at` 一起提交，或者都不提交。提交后由产品 `wake()` 队列。
- **第二步，Forge 的清理任务**（`AccountPurge`，#706）：产品把 `flows.account_purge()` 注册到自己的 consumer 上（`TaskLaneName::MAINTENANCE` lane）。任务名带账号（`Account purge #<id>`），target 是 `account:<id>`。任务分批跑，每批一个事务（`with_transaction_effects`，effects 由 `purge_effects()` 每批新建）：先锁住已删除的账号（`DeletedHeld` 是唯一的证明，存活账号拿不到），再调产品的 `purge_deleted_in`，它删产品的内容（最后删自己的 profile 行），把提交后才做的事（释放存储对象）记进 effects，回答 `PurgeStep::More`（下一批在新事务里跑；回答 `More` 的批次必须删掉了东西，否则任务不会结束）或 `Done`。回答 `Done` 的那一批在同一个事务里给账号行写 `purged_at`：内容的最后一次删除和"清理做完"的记录一起提交或一起回滚，中间没有可以崩溃的缝。账号是存活的（从没删过）或不存在时一批都不跑，任务直接成功；输出是 `AccountPurged { batches }`（最后一次尝试跑了几批），每批删了什么由产品自己记日志。数据库错误和产品 `is_retryable` 认可的错误自动重试（最多 5 次），其余等运维重试；失败文本带产品错误的整条 source 链。一批可能跑不止一次（丢失 lease、崩溃）：产品每批都按剩下的找，不假设上一批停在哪里。Forge 的账号行永远留着，指向它的键（审计、作者）不会悬空。
- **清理一定会做完**（reconcile）：账号流程的 upkeep 每次运行都有一步 reconcile：按 id 顺序、从上次停下的地方往后（读到末尾就回到开头），看至多 64 个已删除、没有 `purged_at` 的账号，对每个用任务队列的 `ensure`（target 是账号）保证有一个活的清理任务：已有活的就不动，没有的（或上一个被取消了）就入队，上一个最终失败了就用 `retry_in` 重试。所以最终失败的清理会被下一次 upkeep 重新排上，**运维取消清理只是暂停**，下一次 upkeep 又会排上：删除账号就意味着内容一定会删掉，没有"放弃"状态。写了 `purged_at` 的账号不再被看。
- **释放保留的名字**：`AccountFlows::release_deleted_name_in(held, ctx) -> NameRelease::{Released, AlreadyReleased, Refused}`，`held` 来自 `lock_deleted_for_admin(auth, &Actor, id, Recency)`（操作者和已删除的目标按 id 升序加锁，操作者的会话和 `lock_for_admin` 一样在锁下判断，存活或不存在的目标是 `NotDeleted`）。产品由 `may_administer_in(txn, actor, AdminRequest::ReleaseName { target })` 判断；释放把名字改成 `~<id>`（任何用户名策略都解析不了），记 `Administered(ReleaseName)` 审计（`AuditedAccount::Deleted`）；已经释放过的回答 `AlreadyReleased`，什么都不写。
- **完整性**：测试读出所有 crate 的 schema 快照里的每一张表，每张都必须显式归类，没归类的新表直接失败：账号自己的数据（列出列和去向：会话、pending sign-in、TOTP、恢复码、链接和验证码（`subject`）、账号的发送名额（`subject_digest`）由第一步删除；外部身份在 feature `external` 下由 Forge 同一步删除（`external::store::delete_account_identities_in`，由 external 的删除测试检查）；账号行本身标记保留；发件箱按地址记录投递、里面的链接已随 token 失效，保留）；把账号当作操作者引用的（审计日志的 `user_id`、`entity_id`，配置的 `updated_by`：历史，保留）；不含账号数据的（首个账号标记、用户名保留、外部登录流程和待定流程、运行时租约、定时任务）。归类里的列改名或删掉也会失败。
- **不会自己删除或转交账号**：Forge 没有任何定时任务删除存活、停用或已删除的账号行，只有从未激活、过了注册窗口的账号会被 `delete_unactivated` 删除（见上）。id 和公开 id 不复用；已删除账号的地址可以注册新账号，得到的是新 id，旧账号保持已删除；保留的用户名只有管理员经 `release_deleted_name_in` 才释放。


### 修改自己的密码（`flows`，K5f，47 2026-12-10）

- **唯一入口**：`AccountFlows::change_password(&Sessions, PasswordChangeRequest { proof, current, new, source, second_factor, budget }, lifetimes, ctx)`（`second_factor: Option<ReverifyInput>` 和 `budget: &SecondFactorBudget` 只在 feature `mfa` 下有）。`proof` 是 `PasswordChangeProof`：完整会话，或者被限制为必须改密码的会话（管理员要求改密码或设了临时密码之后），改完之后这个会话不再受限。`current` 是 `Option<&str>`：有密码的账号给当前密码；没有密码的账号（外部 provider 建的号）给 `None`，设它的第一个密码。有密码的账号给 `None` 回答 `CurrentPasswordRequired`（什么都没检查、没写）；没有密码的账号给了值，经 `CredentialVerifier` 对 dummy 哈希校验，回答 `WrongPassword`（不是该账号的密码）。
- **锁之前**：新密码和 `current`（输入的原文）相同回答 `SamePassword`（`current` 是 `None` 时不比较）；`current` 经产品的 `CredentialVerifier` 校验（一次哈希、带退避、按用户名分桶，和登录一样），错误回答 `WrongPassword`，退避中回答 `Backoff`；有 TOTP 的账号接着检查第二因子（见下）；新密码经 `hash_new_password` 在锁外哈希（和重置、临时密码同一个入口，同一个密码策略），不满足策略回答 `PasswordRejected(PasswordRejected)`。这些都不写任何东西。
- **设第一个密码**（`current: None`，47 2026-12-26）：没有密码的账号由有效会话本身证明请求，和"增加一种进入方式"同一个门槛：锁用 `Recency::Recent`（登录超过 10 分钟回答 `SignInAgain`；纯外置账号按 `reverify_methods` 引导重走 provider 登录），`lock_session` 下重读账号，若会话版本未变而账号此时已有密码，回答 `CurrentPasswordRequired`，什么都不写（并发的改密、重置或管理员设密会推进会话版本，旧证明先在版本检查上得到 `SignInAgain`）。事务里的其余行为和改密码相同；改完的会话是完整会话（不再受"必须改密码"限制，`must_change_password` 清掉）。`FlowPolicy::with_external_password_change(PasswordChangeDue::Required)` 让外部 provider 新建的账号起始就带 `NoneMustChange`（会话限制为 `MustChangePassword`，产品把用户送到改密表单），`Waived`（默认）是不强制。
- **有当前密码时不要求近期登录，在同一个请求里给出确认要的东西**（#861，47 2026-12-16）：有效的会话算一个因子，和 `reverify` 一样。没有第二因子的账号用当前密码证明另一个；有生效 TOTP 的账号（feature `mfa`）还要在同一个请求里给第二因子：`ReverifyInput::Totp(验证码)` 或带用户验证的 passkey（`ReverifyInput::FirstFactor`），就是 `reverify` 对这种账号接受的东西，恢复码不接受。所以登录超过 10 分钟的会话直接改，不用先弹"确认是你"，用户只填一个表单。产品的改密码表单在账号有 TOTP 时显示验证码输入框（产品从 `MfaStore::status` 知道）；没给或只给了密码、只验证在场的 passkey 时回答 `SecondFactorNeeded`（密码是对的，什么都没写，不扣额度），产品显示验证码输入框让用户再提交。第二因子在改密码事务之前、自己的事务里检查：`lock_session(proof, Recency::Any)` 之后到 `Mfa` 阶段，在 TOTP 行的锁下判断账号有没有 TOTP，验证码先扣 `budget` 一次尝试（产品传给 `reverify` 第二因子步骤的同一个额度），错误回答 `WrongSecondFactor`（验证码扣一次额度；别的账号或旧版本的 passkey 也是这个回答，不扣额度），额度用完回答 `Backoff`。验证码的时间步检查通过就算用掉（重放保护），之后改密码即使没成功也要等下一个码；刚登录时输过的码在同一个 30 秒里再输也会被拒，产品提示用户等下一个码。改密码的事务在账号锁下再读一次账号有没有 TOTP（运行时写 TOTP 密钥都要先持有账号锁，所以这次普通读在事务结束前不会变；`TotpImport` 是服务开始前的产品迁移，不在其列）：两个事务之间刚开启的 TOTP 照样要验证码。被盗的会话猜错的密码和登录一样计入退避（谁都能在登录页这样试）。受限为必须改密码的会话不能 reverify，现在任何时候都能改。改密码不记作一次登录：会话的登录时间不变，其他要求 `Recent` 的操作照旧要先确认。
- **一个事务**：`lock_session(proof, Recency::Any)` 锁住账号和会话行（没有密码的账号用 `Recency::Recent`，见"设第一个密码"）：会话已结束、账号不能登录、会话版本已经变了（期间有人改了密码、重置、"登出所有设备"），回答 `SignInAgain`，什么都不写；产品让用户重新登录。然后：写新哈希、清掉"必须改密码"；**会话版本加一**，结束其他所有会话（两种都算）和还在等第二因子的登录，当前会话**接续到新版本**（行上换版本、按账号现在的状态重算限制、发一对新 token，旧的一对随旧版本失效，旧 refresh token 回答"已结束"而不是"重放"，登录时间不变）；按用途结束未用的**重置链接**（邮箱变更等其他用途的链接保留）；寄"密码已修改"通知（`supersede` 是 `Never`）；记 `AccountEvent::PasswordChanged` 审计（账号主人自己操作，`actor()` 是 `None`，和其他主人自己引起的事件一样）。第二因子和 passkey 保留。提交后唤醒发件箱 consumer。
- **为什么用版本而不是按 key 结束其他会话**：会话版本是唯一的"其他都结束"机制，产品自己绑定版本的凭据（WOPI token、启动器 token）和等第二因子的登录也看它；按 key 只撤销会话行会让这些继续有效。

### 修改邮箱（`flows`，K6，设计 §3.4）

- **申请**：`request_email_change(&SessionProof, new, &RequestOrigin, ctx) -> EmailChangeRequest`。新地址要求近期登录（10 分钟内，否则 `SignInAgain`，产品按 `reverify_methods` 让用户原地确认或重走 provider 登录）；自己当前的地址不限登录时间：已证明的回答 `SameAddress`，未证明的给自己寄一条确认链接。产品的 `admits_new_address_in(txn, account, address)`（异步，账号锁下）先判断（拒绝的域名等），拒绝时只记 `EmailChangeRefused` 审计。然后在账号锁下：账号的额度（用完回答 `Limited`，什么都不写）、新地址的额度、写待确认地址、写一条链接（目标是新地址，带绑定：签发时账号的已确认地址）。新地址空闲时把链接寄给新地址；被别的账号占用时只给地址主人寄 `FlowMail::AddressInUse` 通知（不提任何账号，链接的秘密永远不寄出）；新地址的额度用完时什么都不寄。三种情况回答一样（`Sent`），写入也一样，记 `EmailChangeRequested` 审计。待确认的地址不占用任何东西：确认之前别的账号仍可以拿走它。
- **重发、取消**：`resend_email_change(&SessionProof, &RequestOrigin, ctx)` 在锁下读出待确认的地址，按申请的规则再寄一次（半个生命周期内是同一条链接，过期后是额度内的新链接），不限登录时间，没有待确认的回答 `NothingPending`。重发读的是链接记录本身（存活与否都算）带的绑定：绑定仍是账号现在的地址才进重发路径（额度、supersede 照常约束）；绑定缺失或已是别的地址（这条变更的确认地址被别的路径移走了，链接证明不了任何事）由生命周期回答 `NothingPending`，什么都不写——变更留着，等主人取消或发起新请求替换；`cancel_email_change` 清掉待确认地址和它的链接，记 `EmailChangeCancelled`。
- **确认**：`confirm_email_change(link, &SessionProof, ctx) -> EmailChangeConfirmation`，必须在同一个账号的会话里打开（D1：别处打开什么都不改，回答 `LinkNotValid`）。锁下要求链接的目标就是待确认地址、它带的绑定仍是账号现在的地址（确认地址被别的路径移走时回答 `LinkNotValid`，不消费链接，主人重新发起）、产品仍然接受它、别的存活账号没在用（加锁的读）。然后写新地址，状态变成已证明，清掉待确认地址和改邮箱额度，消费链接，给旧地址寄 `FlowMail::EmailChanged` 通知，记 `EmailChanged` 审计。会话版本不变（密码没变，旧地址收到通知，确认需要账号自己的会话）；寄到旧地址的重置链接因为地址不再相符而失效。链接确认的就是账号当前地址时（用来证明这个地址，例如 setup 之后状态为已假定的第一个管理员），地址不变，状态变成已证明，同样清掉待确认地址和额度、消费链接，但回答 `EmailChangeConfirmation::Proven`，记 `ProvenByEmailChange` 审计，不寄任何通知；地址没变，所以发给这个地址的重置链接仍然有效（#865）。确认时地址已被占用：消费链接、清掉待确认地址，回答 `ChooseAnother`；检查和写入之间被抢先写入时（唯一索引拒绝）整个事务回滚并重试，重试的加锁读看到已提交的行，走上面的路径。如果在投递期限内每次重试都被唯一索引拒绝，仍然回答 `ChooseAnother`，但什么都没写：链接仍然有效、待确认地址还在，下次打开链接时会发现地址已被占用并把这些补完。
- **重置**：每次重置在 `remove_credentials_in` 之后调用产品的 `account_recovered_in(txn, account, ResetCredentials::{Kept, Removed})`（异步，Forge 的锁都拿完之后），产品清掉自己在重置之前开始的待办变更；Forge 自己的待确认地址和所有链接重置时已经清掉，所以入侵者开始的改邮箱活不过主人的重置。
- **地址的额度**：改邮箱时新地址的额度不论地址空闲（寄链接）还是被别的账号占用（给主人寄通知）都占同一种槽，所以两种情况写入的行数和种类相同，只有邮件内容不同。注册撞上已占用地址的通知有自己的额度（`ADDRESS_TAKEN_NOTICE`）。申请时判断地址是否被占用用的是不加锁的普通读，不会等主人账号行上的锁；确认时再用加锁的读检查。

### 邮件验证码（第二因子，`mfa`，K6b，设计 §3.4）

- **谁有**：`AccountFlows::email_codes_in(&pending, &context) -> EmailCodes`（按产品手里的登录接收）在账号锁下判断：只对新会话和继续的登录（在原地确认身份不提供，47 待定的默认）、只对地址已假定（`Assumed`）或已证明（`Proven`）的账号（R10：未核实或待激活的地址永远不寄验证码）、并且产品的 `email_code_factor_in(txn, account)` 说是。`EmailCodes` 绑定到算出它的账号和那次待完成登录（不论提供与否），第二因子步骤拿到别的账号或更早那次登录的回答时报错（`EmailCodeError::AnotherSignIn`），不会当成"不提供"；它只能由 `email_codes_in` 得到（crate 外构造不了，`compile_fail` 文档测试为证），所以第二因子步骤总是带着产品自己的回答：没有邮件验证码的产品让 hook 返回 `false`，照样调用 `email_codes_in`，得到"不提供"。`mfa` 因此蕴含 `flows`。只测 TOTP 和恢复码的测试也走这条路：测试产品的 hook 返回 `false`（`tests/no_email_codes_support`），生产类型上没有给测试用的构造函数。
- **第二因子步骤**：`MfaStore::second_factor_in(pending, input, &budget, &email_codes)` 仍是唯一的步骤。邮件验证码可用时：没有 TOTP 的新登录给 `None` 会被要求验证码（`SecondFactorNeeded`），不再直接完成；继续的登录没有 TOTP 也不会被要求重新登录。`SecondFactorInput::EmailCode(code)` 先扣共享的 `SecondFactorBudget` 一次（`Limited` 时什么都不读），再查 `EMAIL_CODE` 目的的有效验证码（令牌表里的带密钥 HMAC）：错了扣这条验证码自己的一次尝试并回答 `Rejected`，**提交事务**；对了，但验证码不是为这次待完成登录寄的（新登录还没有待完成的行，所以从不接受验证码），或寄去的地址已经不是账号现在的地址，也拒绝；对了而且地址是已假定的，就把它记为已证明（验证码到了那个邮箱）。邮件验证码不可用时，`EmailCode` 扣一次尝试后拒绝，和没有 TOTP 时给 TOTP 验证码一样。
- **寄验证码**：`AccountFlows::send_email_code_in(PendingSignIn<Flow, Continued>, ctx, wake: &mut MailOutboxWake) -> EmailCodeSend::{Sent { expires_at }, Limited { retry_after }, NotOffered, SignInAgain}`，在产品的事务里，只接受继续的登录：客户端要带着待完成登录的 token（`__Host-` cookie），新的第一因子本身不会触发寄验证码。`wake` 是产品事务的 `MailOutboxWake`，验证码的 `create_in` 会 arm 它，提交后由事务边界的 `TransactionEffects` 唤醒发件箱 dispatcher。账号和它的地址的额度（`EmailCodePolicy`，同一次判断，任何一个用完都什么不写），一条新的验证码（目标是这个地址和这次待完成登录，替换旧的，且和旧的不同；同一次登录重寄时沿用旧验证码剩下的尝试次数，用完回答 `SignInAgain`，不寄，这次请求的额度槽照样占用），邮件 `FlowMail::EmailCode(CodeMail)`（`supersede: Unsent`，替换还没寄出的旧验证码邮件），记 `EmailCodeSent` 审计。
- **锁顺序**：验证码在 `Mfa` 阶段检查，然后在同一阶段完成登录（`SignedIn` 持有 `Held<Mfa>`）。账号主体的令牌行只会在持有这个账号锁时被锁（每个 store 都检查持有者），所以它在锁顺序里的位置不会让两个事务死锁。
- **配置**：`FlowPolicy::new` 多一个 `EmailCodePolicy::new(CodePolicy, Allowance)`（位数、尝试次数、有效期；每分钟一条，账号和地址各算）。

## 外部登录（`external`，#230）

`external` feature（包含 `accounts`）在 `aster_forge_external_auth` 的 provider driver 之上做外部登录：内核在 `external::sign_in`，表在 `external::store`。它不启用任何 driver，产品在 `aster_forge_external_auth` 上选自己用的。`aster_forge_external_auth` 只做协议，不依赖本 crate。

### 外部身份表和登录流程表（`external`）

`external` feature 按 RFC 0001 拥有三张表（表名保持 `aster_forge_external_auth_*`），领域是 `com.astercosm.forge.external_auth`，迁移集是 `external::store::migrations()`：快照和本 crate 其他表一起在 `schema/<backend>/`：

| 表 | 内容 | 可见性 |
| --- | --- | --- |
| `aster_forge_external_auth_identities` | 外部身份（namespace + subject）关联到哪个产品账号（`account_id`）、经由哪个 provider（`provider_id`） | `ExternalIdentityStore`：读公开（`find`、`find_for_account`、`list_for_account`），解绑经 `ExternalFlows::unlink_in`；关联和登录只在 crate 内（内核用） |
| `aster_forge_external_auth_login_flows` | 已开始的登录：`state` 的哈希、浏览器绑定、PKCE、nonce、回跳地址 | crate 内（登录 kernel 专用） |
| `aster_forge_external_auth_pending_flows` | 回调后还需要一步（邮件步骤、登录后关联）的身份；不指向任何账号 | crate 内（登录 kernel 专用） |

- 身份按 (namespace, subject) 唯一，也按 (provider, subject) 唯一，每个账号每个 provider 最多一个身份。三个键在 MySQL 上都按字节比较（`utf8mb4_0900_bin`），大小写和尾部空格都区分。
- provider 栅栏：身份只能经由关联它的 provider 登录。同 issuer 的第二个 provider 配置不能冒用它。
- 所有写操作都接收 `AuthTxn` 加锁顺序见证（流程在 `Flow` 阶段，身份在 `Identity` 阶段），先锁行再读时钟。新建流程时先插入行（拿到键上的锁，等完挡住插入的锁），再读时钟写入创建与到期时间，等锁不会吃掉流程的有效期。插入之后的失败是 `AfterInsert(StampError)`（时钟读数不可存、到期时间超出 `LATEST_STORABLE` 即 9999-12-31T23:59:59.499999，或更新时间失败）：行已经写入，调用方的事务必须回滚（事务边界遇到 `Err` 会回滚）；若仍被提交，这行的时间停在 epoch，已经过期。`InvalidEntry` 和插入本身的 `Database` 错误保证什么都没写；`Clock` 只来自加锁读之后的读数，那一步什么都没写。时钟是 store 构造时从 `ForgeReady` 得到的 `Clock`（#286），只能凭锁见证读（`Locked` 行、`Inserted::stamp`），方法不接收时钟参数；读数和由它推出的到期时间都经过共享校验，存储的时间精确到微秒，与 Forge 其他表一致。
- `ExternalStores::upkeep(&settings)`（#706，产品注册进 leased group 的 scheduled task，每次最多 10,000 行）运行 `ExternalStores::delete_expired_flows(limit)`：先删过期的登录流程并提交，再用剩下的额度删待关联流程；删待关联表失败时返回错误，但已删除的登录流程不会恢复。两张表都走 `aster_forge_db::retention::delete_in_batches`：每批最多 256 行、一个事务，最旧的先删，按主键顺序逐行删（`lock::KeyOrdered`，`SKIP LOCKED`，锁下再比一次 `expires_at <= now`）；一批一行都没删掉时这张表就结束。登录步骤或另一轮清理持有的流程留到下一轮，不等它（#543）。
- 没有指向产品账号表和 provider 表的外键。账号的凭据被删时（删除、未证明账号的重置、管理员带 `OtherWaysIn::Remove` 的临时密码），Forge 在同一步里、产品的 `remove_credentials_in` 之前自己删掉它的外部身份（待定流程不指向任何账号，没有要删的）；产品删除 provider 只经 `ExternalFlows::delete_provider_in(held, provider)`，参数是 `lock_session` 给的 `HeldSession`（操作者的账号和活会话已锁好；裸 `Held` 或 `AuthTxn` 编译不过）：它先调产品的 `ExternalHooks::delete_provider_row_in`（`Provider` 阶段排他删 provider 行，等持共享锁的登录做完），再删经它关联的身份，顺序和登录一样（行，然后身份），所以并发登录关联的身份也一起删掉，不会留下来让同 id 重建的 provider 把旧账号登进去。替代原来的外键级联。被删 provider 的登录流程和待关联流程留到过期，kernel 拒绝其后的每一步。
- 产品通过 `list_for_account(account, limit, cursor) -> CursorPage<ExternalIdentity, IdentityCursor>`（按关联时间和 id 的游标分页，`limit: PageLimit` 超过 `MAX_IDENTITY_PAGE`（100）时截到 100，`total` 是这个账号的全部身份数，和这一页在同一个只读快照里读出，不随游标变化）、`find`、`find_for_account(account, id)`（按 id 只读本账号的身份，别的账号的或不存在的是 `None`）和 `ExternalFlows::unlink_in(held, id, ctx)`（`lock_session` 给的 `HeldSession`，账号和活会话锁好后传入；回答 `Unlink::Unlinked` 或 `Unlink::NotLinked`：身份不存在、属于别的账号或已解除；解除时删行并记 `IdentityUnlinked` 审计，`FlowAudit::identity()` 带 provider、namespace、subject，不发邮件）实现"已关联账号"页面。至少保留一种登录方式由产品自己判断。

接入：

```rust
// 身份表的 `account_id` 对账号表有 `ON DELETE RESTRICT` 外键，集合 `requires` 账号的 domain。
let forge = ForgeMigrations::new()
    .extend(aster_forge_auth::accounts::migrations())
    .extend(aster_forge_auth::external::store::migrations());
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
let identities = ExternalIdentityStore::connect(&ready, ())?;

// 账号的外部身份由 Forge 删（删除、未证明账号的重置、带 `OtherWaysIn::Remove` 的临时密码），`remove_credentials_in` 只删产品自己的凭据：
async fn remove_credentials_in(&self, txn: TransactionRef<'_>, account: &Account) -> Result<(), Error> {
    delete_passkeys(&txn, account.id()).await
}

// 删除 provider：产品的 hook 删自己的行，Forge 接着删经它关联的身份。
async fn delete_provider_row_in(&self, txn: TransactionRef<'_>, provider: ProviderId) -> Result<bool, Error> {
    Ok(external_auth_provider_repo::delete(&txn, provider.get()).await? == 1)
}
let existed = with_transaction(&AuthConnection::new(&db), async |auth| {
    // 管理员路由先按 route 要的 recency 用 lock_session 锁住操作者的账号和活会话；会话已结束
    // 时按产品自己的 SignInAgain 回答，不调用 Forge。
    let SessionLock::Held(held) = accounts.lock_session(auth, proof, Recency::Any).await? else {
        return Ok::<_, Error>(None);
    };
    external_flows.delete_provider_in(held, provider).await.map(Some)
})
.await?;
```

旧表迁移（产品追加一个普通迁移，排在 Forge 迁移之后）：

- 身份引用账号，所以产品的迁移先导入账号，再导入身份。顺序反了的话，PostgreSQL 和 MySQL 在插入第一条找不到账号的身份时就拒绝，迁移失败；SQLite 在产品迁移结束时检查外键，同样失败。
- `external::store::legacy::identities().run(manager)` 把 `external_auth_identities` 的行带 id 复制过来（`user_id` 变成 `account_id`，PostgreSQL 的序列跟着前移），然后删除旧表。目标表里已有不同的行占用了同一个唯一键时，在任何修改之前拒绝。
- `external::store::legacy::login_flows().discard(manager)` 和 `external::store::legacy::pending_flows().discard(manager)` 直接删除短期流程表，升级时进行中的登录需要重新开始。

### 外部登录内核（`external`，K7）

`external::sign_in::ExternalFlows<H: ExternalHooks>`，`ExternalHooks: AccountHooks`，产品只有一份 hook 实现。`ExternalFlows::new(ExternalStores::connect(&ready)?, account_flows)` 建在产品唯一的 `AccountFlows` 上：hook、账号/链接/额度 store、用户名策略和发信唤醒都用它的，不再传第二遍。`ExternalFlows` 和 `ExternalStores` 实现 `Debug`，和 `AccountFlows` 一样只写各部分的类型名，不写 hook、密钥或连接（`H` 不需要 `Debug`），产品持有它们的类型可以直接 derive。`lock_provider_in(txn: TransactionRef, provider)` 在 `Provider` 阶段共享锁住（`FOR SHARE`：并发登录互不等待，修改 provider 的事务等它们）并重读产品的 provider 行（锁序由 Forge 守到这一阶段，有没有持有账号都一样；hook 只拿事务，不拿见证，签名里没有阶段或持有者泛型，#690），`delete_provider_row_in(txn, provider) -> bool` 在同一阶段删产品的 provider 行，只由 `ExternalFlows::delete_provider_in` 调用（之后 Forge 删经它关联的身份，见下文）。`lock_provider_in` 返回 `ProviderPolicy`（开关、类型、`AccountCreation::{Immediate, AfterMailConfirmation}`、是否开放注册、实例能否发信 `mail: MailAvailability::{Available, Unavailable}`、域名列表、权威域名、受信任的 Microsoft 租户 `trusted_tenant: Option<MicrosoftTenantId>`）。`mail` 不可用时，需要邮件步骤的登录在写入待定流程行之前就以 `ExternalRejection::MailUnavailable` 拒绝，邮件步骤也以 `MailStepRejection::MailUnavailable` 拒绝、什么都不寄；注册关闭时同样在待定流程行之前拒绝（`RegistrationClosed`）。provider 建的账号没有本地密码，要不要让它在首登时设一个由产品的 `FlowPolicy::with_external_password_change(PasswordChangeDue::{Waived, Required})` 决定（默认 `Waived`，不强制）；`Required` 时 `Event::CreateThroughProvider` 的 `password_change` 是 `Required`，账号起始 `Password::NoneMustChange`，首个会话受 `Restriction::MustChangePassword` 限制，走 `change_password` 的 `current: None` 设第一个密码（见"修改自己的密码"）。受信任租户只来自 `aster_forge_external_auth::provider::microsoft::trusted_tenant(&config, tenant)`：只给 Microsoft provider，租户必须是 UUID 并等于 provider 配置的单租户（`common`、`organizations`、`consumers`、别的 kind、不一致都拒绝，错误说明怎么改）；产品在保存 provider 时调用它拒绝错误的设置，建 `ProviderPolicy` 时再调用一次。回调时只有这个租户签发的 token（driver 从已验签的 token 读 `tid`，要求等于 issuer 的租户，放进 `ExternalAuthProfile::tenant()`）才让权威域名里的地址算权威，而且只对这个租户自己的成员（没有别的 `idp`，`acct` 不存在或为 0：B2B 访客不算）、`xms_edov` 为 `true` 的 token（`ExternalAuthProfile::domain_owner_verified()`）。**产品必须在 Entra 应用注册里开启 `xms_edov` 可选声明**，否则没有地址算权威（fail closed）。运行时建 policy 时 `trusted_tenant` 报错（provider 行在保存检查之外被改了）：当作不受信任（`None`）并记一条警告，登录照常、只是没有权威。

- **开始**：`start_login(config, driver, redirect_uri, return_path) -> Answered<LoginStart>`：驱动给出授权 URL（`LoginStart` 只剩 `authorization_url`），Forge 存登录流程（state 的哈希、浏览器绑定、nonce、PKCE、10 分钟）。浏览器绑定的 cookie 在 `Answered::cookies` 里，是一个 `CookieIntent`（#729）：名字 `[__Host-]<前缀>-external-sign-in-<随机后缀>`，每个登录一个名字，由 Forge 选；`HttpOnly`、`SameSite=Lax`、`Path=/`，HTTPS 下加 `Secure`；`Max-Age` 70 分钟，覆盖所有比对这个 cookie 的步骤：回调（登录流程等 10 分钟）和回调之后的待定流程（邮件步骤、邮件里的链接、关联页，最多到回调后 60 分钟），更短的 cookie 会让后面的步骤回答“重新开始”（#708）。产品不自己拼 cookie：`CookieTransport::render(&intent)` 得到 `Set-Cookie` 头，原样写进响应，不管回答是什么。`CookieTransport` 每个请求按它的 `RequestOrigin` 算一次（`CookieTransport::for_request`，见“浏览器会话传输”）：HTTPS 来的请求带 `Secure` 和 `__Host-`，纯 HTTP 来的（由部署方选择，比如局域网安装）都不带，失去这层保证。回调在 10 分钟内被接收、但和驱动交换（事务之外，Forge 不限时）之后才决定时，要留下待定流程的回调回答 `Rejected(ExternalRejection::LoginExpired)`（"重新开始"，什么都不写：插入待定流程后、按插入锁之后读到的时钟判断，已过登录流程的截止就回滚），所以待定流程一定在截止之前开始，cookie 覆盖它的整个寿命；当场登录（已关联、新建账号）之后不再比对 cookie，不受影响。
- **回调**：`begin_callback(state, CookieHeaders) -> Answered<Option<LoginCallback>>`（`None` 时，这个浏览器那次登录的流程行还在（已用或过期）就清掉它的 cookie；行已被清理则 cookie 等到 `Max-Age` 自己过期）：`CookieHeaders::new(&cookie_headers, transport)` 是请求原样的 `Cookie` 头，Forge 自己挑出这种 cookie（最多比对最新的 8 个）；在发起的浏览器里消费一次；产品在没有事务的情况下用 `LoginCallback::exchange(code)` 和驱动交换。
- **决定**：`finish_callback(callback, profile, ctx) -> Answered<ExternalSignIn>`，`answer` 是 `ExternalSignIn::{SignedIn { first_factor, how: Linked | Created, return_path, checked }, SignInToLink, VerificationRequired, Rejected(ExternalRejection)}`；登录了或被拒时，这次登录结束，`cookies` 里是清掉它的 cookie 的 intent（`Max-Age=0`），待定流程（关联页、邮件步骤）还要比对它，所以那两种回答不清。先在事务外按 (namespace, subject) 找身份。
  - **已关联**：锁账号 → 锁并重读 provider（关闭、地址不在域名列表里：拒绝；没有地址：照常登录，m9）→ 身份行的 provider 栅栏（经别的 provider：拒绝）、刷新快照 → 这次声明里 provider 权威、且等于锁下账号地址的地址被证明（静默证明）。已删除、停用、待激活：`AccountUnavailable`。
  - **新身份**：在 provider 锁下判断。没有地址或 provider 不担保（Microsoft、QQ 的"已核实"不算）：注册关闭时直接拒绝 `RegistrationClosed`，`mail` 不可用时直接拒绝 `MailUnavailable`，两者都不写待定流程行，否则邮件步骤（K8）；地址已有账号（任何状态，在 provider 锁之后读）：登录再关联，什么都不关联（不需要邮件步骤，注册关闭时也行）；待定流程只记 provider 担保的地址；地址空闲：注册关闭时拒绝 `RegistrationClosed`，`Immediate` 时建账号（provider 权威：已证明，否则已假定；没有密码；用户名从声明来，最多 5 个；产品的 `account_created_in` 写 profile），`AfterMailConfirmation` 时 `mail` 可用则邮件步骤、不可用则拒绝 `MailUnavailable`。建账号的事务再锁一次 provider 并重新判断；地址这时已被占用，用同一个判断重新回答（主人登录再关联）；两个首次回调同时到，一个建账号，另一个回答登录再关联；身份在建账号期间被关联了，回滚并经那个关联登录。
- `SignedIn` 的 `first_factor`（只有内核能造，`FirstFactor::provider` 是 crate 内的），产品接着走 `lock_first_factor` 和第二因子，和其他登录一样。`checked` 是 `BrowserSessions::issue` 要的 `SourceChecked`（#845）：回调请求本身过不了来源校验，产品在回调路由上不调 `check_source`，签发会话时传 `checked`；只有 `SignedIn` 带它，待定流程、拒绝和错误都没有（编译期保证），只在登录的事务提交之后给出。要等第二因子时丢掉它，第二因子那一步自己做来源校验。
- 待定流程（登录再关联、邮件步骤）写一行（15 分钟），返回 `PendingLink`，它的值是放进 URL 的公开 id，本身不授权任何东西：每一步都同时比对发起浏览器的 cookie。这些入口都收 `CookieHeaders`（`describe_link`、`request_email_verification`、`complete_link`、`decline_link`、`confirm_email_verification`）；清 cookie 的规则只有一条：流程被消费或已经结束（过期、已用）时清。提交了的那一步（关联完成、拒绝关联、邮件步骤登录）从事务里自己那一行取绑定来清，提交之后不再读；没写任何东西的回答（“重新开始”、流程已结束的“没关联”、“去开始的窗口粘贴”）在流程行还在且已结束时清；回滚的拒绝让流程保持存活，cookie 也保留。

### 邮件步骤、关联页、邮箱快照（`external`，K8）

邮件步骤的链接和额度用 `AccountFlows` 的 `VerificationTokenStore`、`CooldownStore`，提交后唤醒它的发信 consumer。`PendingLink::parse(value)` 读回浏览器带回来的 id。

- **请求邮件**：`request_email_verification(link, CookieHeaders, email, &RequestOrigin, ctx) -> Answered<MailStepRequest>`，`answer` 是 `MailStepRequest::{Sent, Limited { retry_after }, StartAgain, InvalidAddress, Refused(MailStepRejection)}`。**不读账号**。一个事务里：待定流程（这个浏览器的、存活的）延长到现在 + 15 分钟，最多到回调后 60 分钟，从不缩短；身份的额度（每分钟 1 次、每天 3 次，用完 `Limited`，什么都不写）；地址的额度（同样的窗口，用完照样回答 `Sent`，不铸链接、不寄信）；一条链接（目的 `EXTERNAL_MAIL_STEP`，主体是待定流程，目标是地址并绑定流程，寿命不超过流程）；锁并重读 provider（关闭、地址不在域名列表里、注册关闭、`mail` 不可用：拒绝，整个事务回滚，流程、额度和链接都不变，什么都不写）；`FlowMail::ExternalMailStep`（写着 provider 名字和外部账号、待定流程 id）寄到这个地址。不记审计（没有人登录）；一条 INFO 日志写 provider 和结果，从不写地址。
- **确认**：`confirm_email_verification(secret, link, CookieHeaders, ctx) -> Answered<MailStepConfirmation>`，`answer` 是 `MailStepConfirmation::{SignedIn { first_factor, return_path }, SignInToLink { return_path }, PasteInStartingWindow, Rejected(MailStepRejection)}`。链接必须是为这个流程寄的、流程在这个浏览器里存活；别处打开（另一个浏览器、邮件扫描器）、流程已拒绝或已过期：`PasteInStartingWindow`，什么都不写。地址没有账号：注册开放时（不管 `AccountCreation` 是哪个）建账号（已证明：邮箱确认了它；没有密码）、关联身份、消费链接和流程，provider 在建账号的事务里再锁一次并重新判断（关闭、注册关闭、不在域名列表里：回滚）；地址已有账号：`SignInToLink`，链接不消费，**邮箱从不关联**；身份在这期间被关联：`SignInWithProviderAgain`。
- **关联页**：`describe_link(&SessionProof, link, CookieHeaders) -> Option<LinkDescription>`（provider、外部账号，以及 `email: ReportedAddress::{None, NoOtherAccount(地址), AnotherAccount(地址)}`：provider 没有报告核实过的地址、报告的地址不属于别的账号（关联者自己的、没人用的，或根本不是合法地址），或属于另一个账号（页面提示，用户仍可继续）；什么都不预选）。`complete_link(&SessionProof, link, CookieHeaders, ctx) -> Answered<LinkCompletion>`，`answer` 是 `LinkCompletion::{Linked, AlreadyLinked, SignInAgain, NotLinked(NotLinked)}`：会话要在 10 分钟内登录过（否则 `SignInAgain`，产品让用户 reverify）；账号要能登录（停用、待激活的会话锁不住，也回答 `SignInAgain`：与登录同一准入）；流程在这个浏览器里存活；锁并重读 provider（关闭、provider 的地址或账号自己的地址不在域名列表里：拒绝）；写身份（已被别的账号关联、账号已有这个 provider 的身份：拒绝）；消费流程；（crate 内的）`AccountFlows::identity_linked_in` 寄"新的登录方式"通知（`FlowMail::SignInMethodAdded`）并记 `IdentityLinked` 审计（`FlowAudit::identity()` 带 provider、namespace、subject）。丢了响应后重复请求回答 `AlreadyLinked`，不再写、不再寄（G2）。`decline_link(link, CookieHeaders) -> Answered<()>` 消费流程（并清掉这个浏览器的 cookie），以后什么都关联不了。完成和拒绝在产品里只接 POST（带 CSRF token），查看可以是 GET。
- **邮箱快照**：已关联身份每次登录把快照刷新成 provider 这次报告的地址，没有报告就是 `NULL`。快照只用于显示，从不比较、从不按它找账号或关联。

**产品要删掉的**：`link_with_password`（Drive `services/auth/external/password_link.rs:22`、Ygg `password_link.rs:24` 和它们的路由）：关联只在登录后的关联页做；关联页的准入就是登录的准入，两个产品今天都没有专门针对关联的规则。

**产品要删掉的配置**：`auto_link_verified_email_enabled`（Drive、Ygg 的 provider 表）删除，不再按地址自动关联；`auto_provision_enabled` 改名为 `account_creation`（`true` → `Immediate`，`false` → `AfterMailConfirmation`）；`require_email_verified` 不再需要（是否担保由 Forge 按声明和权威域名判断）。

## 账号生命周期（`accounts::lifecycle`，#676）

账号的状态（`State`：不存在、存活、已删除；存活账号的 status、standing 和注册窗口、密码、待确认邮箱 `EmailChange`、访问复核 `AccessReview`）和改变它的事件（`Event`）由一个纯函数 `lifecycle::next(state, &mut event)` 决定，它是这些事件转移表唯一的一份。所有账号流程都走 `next`（#676）：管理员建号（`create_account_in`）、注册（`register_in`）、邀请的接受和外部 provider 建号（从 `Absent` 出发，第一个写入 `Write::Create` 是插入，由流程交给 store 的建号写入，它给出后面写入要的锁）、管理员变更（`administer_in`）、删除账号、释放已删除账号的名字、清理未激活账号、完成访问复核（#689）、自己改密码、重置、激活（包括激活时输错密码的审计 `Event::FailActivation`，和确认激活是同一条规则）、投递排队的邮件、自己改邮箱（请求、取消、确认），以及地址的两种证明：provider 的声明（`Event::ProveThroughProvider`，只证明未核实或已假定的地址，不证明待激活的：结束等待只能靠激活链接、重置、管理员激活或管理员证明）和邮件验证码（`Event::ProveByEmailCode`，写 `ProvenByEmailCode` 审计）。流程只做四件事：加锁、读状态（`Live::of(&account, locked_at)`）、调用 `next`（它要的事实，如产品的回答、名字是否被占，用 `Decision::Need` 一次问一个，按流程必须得知的顺序）、把 `Transition` 交给执行器。`Need` 带着事件里存答案那一格的可变借用（`Ask`），`ask.answer(值)` 只能写进被问的那一格、只能是那一种类型（`Permission`、`NameClaim`、`AddressCheck`、`SecondFactorsRemoval`、`ExpiredRegistration`）：答到别的变更、别的事件或答错类型在编译期就写不出来，没有下标，也没有运行时的"答错了"错误。所以 `next` 拿 `&mut Event`，但除了被问的那一格什么都不改。除了学事实时的两处写入（`Need::ClaimName` 先认领名字的保留行，`Need::RemoveSecondFactors` 删除二次因子并回答删了没有，都与旧代码相同），执行器是唯一的写入者；它执行完后核对账号的状态就是 `next` 给的状态，不是就 `LifecycleMismatch` 回滚。它按锁序（账号行、会话、二次因子、旧恢复码（feature `legacy-recovery-codes`）、额度、链接、产品的行、审计、结束）执行 `Effects`；`Effects` 的字段就是这个顺序，转移写不出乱序。拒绝（`Refusal`）只写审计。流程的锁序和执行器的完整执行对不上时（改邮箱请求先占额度、再写待确认地址；静默证明时账号已经在 identity 阶段；provider 建号在插入之后、还要再拿 provider 的锁和流程，完整执行会越过它们），用执行器的 `execute_at` 在流程当前持有的阶段执行：只允许账号行的写入、产品的 hook 和不带通知的审计，任何属于别的阶段的效果（会话、二次因子、旧恢复码、额度、链接、清理任务、结束行、`Hook::RemoveCredentials`）在写任何东西之前就是 `LifecycleMismatch`（`Effects::stay_at_stage`）。邮件验证码的第二因子步骤没有执行器（产品直接调用 `MfaStore::second_factor_in`），它先做同一个检查，再按 `next` 写 `Write::Prove`，审计行由 `email_codes_in(&pending, &context)` 在提供验证码时预先让产品组好，只有验证码真的证明了地址才写，时间是写入时审计库的时钟。产品可以读这台机器（比如管理页问某个操作是否可行），只有执行器写；预览得到的 `Decision`（包括 `Need`，以及在锁外读的状态上得到的 `Next`）不是授权：只有流程在自己的锁下、问过产品之后的决定才算。

测试 `invariants_hold_for_every_state_and_event` 对上面这些事件检查不变量（不是表的第二份）：每个状态（存活状态的每个维度取每个值），每个没有批的事件，每批一到三项不同变更的每种顺序，每个事实取每种回答。它检查的是这些组合上的性质（拒绝不寄信、只审计批里被拒的变更；只有建号让账号从不存在变成存活，建出的账号可以登录、地址已假定、没有待办，唯一的写入是插入、唯一的审计是 `Administered(Create)`，产品拒绝时只审计 `AdministrationRefused(Create)`；已删除的账号不会复活，只有删除让账号变成已删除；结束方式和新状态一致；限制变严、停用或新密码时结束所有会话，撤回证明（批里有 `Unprove` 的写入）同样结束所有会话并结束重置链接；写入和新状态一致；除批里管理员证明的写入外，没有事件证明地址），不证明没接入 `next` 的流程。

管理员对 email standing 的两个变更（#891，照其它 `AdminChange` 的通道，产品的 `may_administer_in` 在 `AdminRequest::Change` 里逐个决定）：`Prove` 断言地址已证明——任何 standing（待激活的离开等待和窗口），`email_proven_at` 盖章，已证明的没有可做；它不结束会话，也不结束任何链接，只让证明的后果跟着生效（此后重置保留免登录的凭据）。`Unprove` 撤回证明——只对已证明的账号，落回 `Unchecked`（显式目标，绝不是 `AwaitingActivation`：那会把真实账号放进注册窗口清理的删除之下），清掉 `email_proven_at`，结束所有会话（建立在被撤回证明上的访问在下一次登录前停止，会话版本移动）并结束未完成的重置链接和改邮箱链接（还活着的链接会重新证明刚被撤回的地址：重置靠邮寄、确认靠自己的确认动作；待确认的改邮箱本身留着，主人可以取消，或寄一条新链接、由现在的 standing 重新判定）；`Unchecked` 的登录和重置后果由 `Standing`/`may_sign_in`/`reset_credentials` 的既有单一规则决定：账号可以再登录（要在同一批里停用就再加 `Status(Disabled)`），密码重置仍然可走但会清掉免登录的凭据、然后由邮寄链接重新证明地址。一批里同时给出 prove/unprove 与激活或改地址，在问产品之前就以 `ConflictingChanges` 拒绝（一次保存里对同一个 standing 的两个决定；prove 和 unprove 也同一 rank 互斥）。谁是第一个管理员、哪些管理员可以改 standing，由产品在 `may_administer_in` 里按 `AdminRequest::Change` 的 `target` 自己拒绝（Drive 的 initial-admin guard 先例），Forge 不写死"第一个账号"规则。

下表由 `next` 生成（`ASTER_FORGE_UPDATE_LIFECYCLE_TABLE=1` 重新生成；测试 `the_table_in_the_docs_is_the_code_s` 比对），不手写。表里的状态、事件和效果都是代码里的标识符，所以保留英文：每节是一个事件（事实已回答），每行是代码不区分的一组状态和它们得到的结果。

<!-- lifecycle-table:start -->

#### Create

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Assumed, Set, email change None, access review Done; write Create(Assumed, must_change_password: false, status: Active); audit admin_created |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create, a password change due

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Assumed, Temporary, email change None, access review Done; write Create(Assumed, must_change_password: true, status: Active); audit admin_created |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create, disabled

| State | Outcome |
| --- | --- |
| Absent | → live: Disabled, Assumed, Set, email change None, access review Done; write Create(Assumed, must_change_password: false, status: Disabled); audit admin_created |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create, disabled, a password change due

| State | Outcome |
| --- | --- |
| Absent | → live: Disabled, Assumed, Temporary, email change None, access review Done; write Create(Assumed, must_change_password: true, status: Disabled); audit admin_created |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Accept an invitation

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Proven, Set, email change None, access review Done; write Create(Assumed, must_change_password: false, status: Active), Prove; audit created_through_invitation |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create through a provider authoritative for the address

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Proven, None, email change None, access review Done; write Create(Assumed, must_change_password: false, status: Active), Prove; hooks [AccountCreated { display_name: None }]; audit created_through_provider |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create through a provider authoritative for the address, a password change due

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Proven, NoneMustChange, email change None, access review Done; write Create(Assumed, must_change_password: true, status: Active), Prove; hooks [AccountCreated { display_name: None }]; audit created_through_provider |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create through a provider that reports the address verified

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Assumed, None, email change None, access review Done; write Create(Assumed, must_change_password: false, status: Active); hooks [AccountCreated { display_name: None }]; audit created_through_provider |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Create through a provider that reports the address verified, a password change due

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Assumed, NoneMustChange, email change None, access review Done; write Create(Assumed, must_change_password: true, status: Active); hooks [AccountCreated { display_name: None }]; audit created_through_provider |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Prove the address through a provider

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: AwaitsActivation |
| live: Proven | refused: NothingToDo |
| live: Unchecked / Assumed | → Proven; write Prove; audit proven_through_provider |

#### Prove the address by an email code

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Assumed | → Proven; write Prove; audit proven_by_email_code |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) / Unchecked / Proven | refused: NothingToDo |

#### Create, declined by the product

| State | Outcome |
| --- | --- |
| Absent | refused: ProductRefused; audit admin_created_refused |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Change own password

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, None / Temporary / NoneMustChange | → password Set; write Password; sessions CarryOver; links [PasswordReset]; audit password_changed with notice PasswordChanged |
| live: Active, Unchecked / Assumed / Proven, Set | state unchanged; write Password; sessions CarryOver; links [PasswordReset]; audit password_changed with notice PasswordChanged |
| live: Disabled | refused: MayNotSignIn |

#### Confirm a reset, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, Assumed, None / Temporary / NoneMustChange, email change None, access review Done | → Proven, → password Set, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, None / Temporary / NoneMustChange, email change None, access review Due | → Proven, → password Set; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, None / Temporary / NoneMustChange, email change Pending, access review Done | → Proven, → password Set, → email change None, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, None / Temporary / NoneMustChange, email change Pending, access review Due | → Proven, → password Set, → email change None; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, Set, email change None, access review Done | → Proven, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, Set, email change None, access review Due | → Proven; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, Set, email change Pending, access review Done | → Proven, → email change None, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Assumed, Set, email change Pending, access review Due | → Proven, → email change None; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, AwaitingActivation(Ended) | refused: LinkNotValid; audit reset_refused |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, None / Temporary / NoneMustChange, email change None, access review Done | → Proven, → password Set, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, None / Temporary / NoneMustChange, email change None, access review Due | → Proven, → password Set; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, None / Temporary / NoneMustChange, email change Pending, access review Done | → Proven, → password Set, → email change None, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, None / Temporary / NoneMustChange, email change Pending, access review Due | → Proven, → password Set, → email change None; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, Set, email change None, access review Done | → Proven, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, Set, email change None, access review Due | → Proven; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, Set, email change Pending, access review Done | → Proven, → email change None, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked, Set, email change Pending, access review Due | → Proven, → email change None; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [RemoveCredentials, AccountRecovered(Removed)]; audit password_reset with notice PasswordChanged; audit credentials_removed |
| live: Active, Proven, None / Temporary / NoneMustChange, email change None, access review Done | → password Set, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, None / Temporary / NoneMustChange, email change None, access review Due | → password Set; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, None / Temporary / NoneMustChange, email change Pending, access review Done | → password Set, → email change None, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, None / Temporary / NoneMustChange, email change Pending, access review Due | → password Set, → email change None; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, Set, email change None, access review Done | → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, Set, email change None, access review Due | state unchanged; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, Set, email change Pending, access review Done | → email change None, → access review Due; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Active, Proven, Set, email change Pending, access review Due | → email change None; write Reset; sessions Every; allowance PasswordReset cleared; link spent; links [All]; hooks [AccountRecovered(Kept)]; audit password_reset with notice PasswordChanged |
| live: Disabled | refused: LinkNotValid; audit reset_refused |

#### Confirm a reset, not admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) | refused: LinkNotValid; audit reset_refused |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked / Assumed / Proven | refused: ProductRefused; audit reset_refused |
| live: Disabled | refused: LinkNotValid; audit reset_refused |

#### Confirm a reset, the link's address not the account's

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: LinkNotValid; audit reset_refused |

#### Confirm a reset, password sign-in off

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: LinkNotValid; audit reset_refused |

#### Confirm an activation, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) / Unchecked / Assumed / Proven | refused: LinkNotValid; audit activation_refused |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) | → Proven; write Prove; allowance Activation cleared; link spent; audit activated |
| live: Disabled | refused: LinkNotValid; audit activation_refused |

#### Confirm an activation, not admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) / Unchecked / Assumed / Proven | refused: LinkNotValid; audit activation_refused |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) | refused: ProductRefused; audit activation_refused |
| live: Disabled | refused: LinkNotValid; audit activation_refused |

#### Confirm an activation, the link's address not the account's

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: LinkNotValid; audit activation_refused |

#### Confirm an activation, the session version moved

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: LinkNotValid; audit activation_refused |

#### A wrong password on an activation link

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) / Unchecked / Assumed / Proven | refused: LinkNotValid |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) | state unchanged; audit activation_failed |
| live: Disabled | refused: LinkNotValid |

#### A wrong password on an activation link, the link's address not the account's

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: LinkNotValid |

#### Register, awaiting activation

| State | Outcome |
| --- | --- |
| Absent | → live: Active, AwaitingActivation(Open), Set, email change None, access review Done; write Create(AwaitingActivation(Open), must_change_password: false, status: Active) |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Register, assumed

| State | Outcome |
| --- | --- |
| Absent | → live: Active, Assumed, Set, email change None, access review Done; write Create(Assumed, must_change_password: false, status: Active) |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Register, password sign-in off

| State | Outcome |
| --- | --- |
| Absent | refused: PasswordSignInOff |
| Deleted(Released) | refused: AccountExists |
| Deleted(Reserved) | refused: AccountExists |
| any live | refused: AccountExists |

#### Deliver a reset link, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) | refused: NotEligible |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked / Assumed / Proven | state unchanged |
| live: Disabled | refused: NotEligible |

#### Deliver a reset link, not admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) | refused: NotEligible |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked / Assumed / Proven | refused: ProductRefused |
| live: Disabled | refused: NotEligible |

#### Deliver an activation link, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Ended) / Unchecked / Assumed / Proven | refused: NotEligible |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(None) | state unchanged |
| live: Disabled | refused: NotEligible |

#### Deliver an address-taken notice, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(Ended) | refused: NotEligible |
| live: AwaitingActivation(Open) / AwaitingActivation(None) / Unchecked / Assumed / Proven | state unchanged |

#### Request an email change, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, email change None | → email change Pending; write PendingEmail(the new address) |
| live: Active, Unchecked / Assumed / Proven, email change Pending | state unchanged; write PendingEmail(the new address) |
| live: Disabled | refused: MayNotSignIn |

#### Request an email change, not admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven | refused: ProductRefused; audit email_change_refused |
| live: Disabled | refused: MayNotSignIn |

#### Request an email change to the own address, admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Proven | refused: NothingToDo |
| live: Active, Unchecked / Assumed, email change None | → email change Pending; write PendingEmail(the new address) |
| live: Active, Unchecked / Assumed, email change Pending | state unchanged; write PendingEmail(the new address) |
| live: Disabled | refused: MayNotSignIn |

#### Resend an email change, its link still bound

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, email change None | → email change Pending; write PendingEmail(the new address) |
| live: Active, Unchecked / Assumed / Proven, email change Pending | state unchanged; write PendingEmail(the new address) |
| live: Disabled | refused: MayNotSignIn |

#### Resend an email change, its link unbound or bound elsewhere

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven | refused: NothingToMail |
| live: Disabled | refused: MayNotSignIn |

#### Cancel an email change

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, email change None | refused: NothingToDo |
| live: Active, Unchecked / Assumed / Proven, email change Pending | → email change None; write PendingEmail(none); links [EmailChange]; audit email_change_cancelled |
| live: Disabled | refused: MayNotSignIn |

#### Confirm an email change, admitted, the address free

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Proven, email change Pending | → email change None; write Email(Proven); allowance EmailChange cleared; link spent; audit email_changed with notice EmailChanged |
| live: Active, Unchecked / Assumed / Proven, email change None | refused: LinkNotValid; audit email_change_refused |
| live: Active, Unchecked / Assumed, email change Pending | → Proven, → email change None; write Email(Proven); allowance EmailChange cleared; link spent; audit email_changed with notice EmailChanged |
| live: Disabled | refused: MayNotSignIn |

#### Confirm an email change, admitted, the address the account's own

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Proven, email change Pending | → email change None; write PendingEmail(none), Prove; allowance EmailChange cleared; link spent; audit proven_by_email_change |
| live: Active, Unchecked / Assumed / Proven, email change None | refused: LinkNotValid; audit email_change_refused |
| live: Active, Unchecked / Assumed, email change Pending | → Proven, → email change None; write PendingEmail(none), Prove; allowance EmailChange cleared; link spent; audit proven_by_email_change |
| live: Disabled | refused: MayNotSignIn |

#### Confirm an email change, admitted, the address taken meanwhile

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, email change None | refused: LinkNotValid; audit email_change_refused |
| live: Active, Unchecked / Assumed / Proven, email change Pending | → email change None; write PendingEmail(none); link spent; audit email_change_refused |
| live: Disabled | refused: MayNotSignIn |

#### Confirm an email change, not admitted

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, email change None | refused: LinkNotValid; audit email_change_refused |
| live: Active, Unchecked / Assumed / Proven, email change Pending | refused: ProductRefused; audit email_change_refused |
| live: Disabled | refused: MayNotSignIn |

#### Confirm an email change, the link's address not the pending one

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven | refused: LinkNotValid; audit email_change_refused |
| live: Disabled | refused: MayNotSignIn |

#### Administer: PasswordChange(Required)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: None, access review Done | → password NoneMustChange; write PasswordDue { to: NoneMustChange }; sessions Every; audit admin_password_change_required |
| live: None, access review Due | → password NoneMustChange, → access review Done; write PasswordDue { to: NoneMustChange }, FinishAccessReview; sessions Every; audit admin_password_change_required; audit access_review_finished |
| live: NoneMustChange, access review Done | state unchanged; write PasswordDue { to: NoneMustChange }; sessions Every; audit admin_password_change_required |
| live: NoneMustChange, access review Due | → access review Done; write PasswordDue { to: NoneMustChange }, FinishAccessReview; sessions Every; audit admin_password_change_required; audit access_review_finished |
| live: Set, access review Done | → password Temporary; write PasswordDue { to: Temporary }; sessions Every; audit admin_password_change_required |
| live: Set, access review Due | → password Temporary, → access review Done; write PasswordDue { to: Temporary }, FinishAccessReview; sessions Every; audit admin_password_change_required; audit access_review_finished |
| live: Temporary, access review Done | state unchanged; write PasswordDue { to: Temporary }; sessions Every; audit admin_password_change_required |
| live: Temporary, access review Due | → access review Done; write PasswordDue { to: Temporary }, FinishAccessReview; sessions Every; audit admin_password_change_required; audit access_review_finished |

#### Administer: PasswordChange(Waived)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: None / Set | refused: NothingToDo |
| live: NoneMustChange | → password None; write PasswordDue { to: None }; sessions Every; audit admin_password_change_waived |
| live: Temporary | → password Set; write PasswordDue { to: Set }; sessions Every; audit admin_password_change_waived |

#### Administer: TemporaryPassword(Keep)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, None / Set / NoneMustChange, access review Done | → password Temporary; write TemporaryPassword; sessions Every; links [PasswordReset]; audit admin_temporary_password_set with notice PasswordChanged |
| live: Active, None / Set / NoneMustChange, access review Due | → password Temporary, → access review Done; write TemporaryPassword, FinishAccessReview; sessions Every; links [PasswordReset]; audit admin_temporary_password_set with notice PasswordChanged; audit access_review_finished |
| live: Active, Temporary, access review Done | state unchanged; write TemporaryPassword; sessions Every; links [PasswordReset]; audit admin_temporary_password_set with notice PasswordChanged |
| live: Active, Temporary, access review Due | → access review Done; write TemporaryPassword, FinishAccessReview; sessions Every; links [PasswordReset]; audit admin_temporary_password_set with notice PasswordChanged; audit access_review_finished |
| live: Disabled | refused: NotForThisAccount; audit admin_temporary_password_set_refused |

#### Administer: TemporaryPassword(Remove)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, None / Set / NoneMustChange, access review Done | → password Temporary; write TemporaryPassword; sessions Every; legacy recovery codes removed; links [PasswordReset]; hooks [RemoveCredentials]; audit admin_temporary_password_set with notice PasswordChanged |
| live: Active, None / Set / NoneMustChange, access review Due | → password Temporary, → access review Done; write TemporaryPassword, FinishAccessReview; sessions Every; legacy recovery codes removed; links [PasswordReset]; hooks [RemoveCredentials]; audit admin_temporary_password_set with notice PasswordChanged; audit access_review_finished |
| live: Active, Temporary, access review Done | state unchanged; write TemporaryPassword; sessions Every; legacy recovery codes removed; links [PasswordReset]; hooks [RemoveCredentials]; audit admin_temporary_password_set with notice PasswordChanged |
| live: Active, Temporary, access review Due | → access review Done; write TemporaryPassword, FinishAccessReview; sessions Every; legacy recovery codes removed; links [PasswordReset]; hooks [RemoveCredentials]; audit admin_temporary_password_set with notice PasswordChanged; audit access_review_finished |
| live: Disabled | refused: NotForThisAccount; audit admin_temporary_password_set_refused |

#### Administer: Status(Active)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active | refused: NothingToDo |
| live: Disabled | → Active; write Status(Active); sessions Every; audit admin_enabled |

#### Administer: Status(Disabled)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active | → Disabled; write Status(Disabled); sessions Every; links [PasswordReset]; audit admin_disabled |
| live: Disabled | refused: NothingToDo |

#### Administer: EndSessions

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | state unchanged; sessions Every; audit admin_sessions_ended |

#### Administer: Activate

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | → Assumed; write Activate; audit admin_activated |
| live: Unchecked / Assumed / Proven | refused: NothingToDo |

#### Administer: Prove

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) / Unchecked / Assumed | → Proven; write Prove; audit admin_email_proven |
| live: Proven | refused: NothingToDo |

#### Administer: Unprove

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) / Unchecked / Assumed | refused: NothingToDo |
| live: Proven | → Unchecked; write Unprove; sessions Every; links [PasswordReset, EmailChange]; audit admin_email_unproven |

#### Administer: RemoveSecondFactor (some removed)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | state unchanged; sessions Every; second factors removed (as asked); audit admin_second_factor_removed with notice SecondFactorRemoved |

#### Administer: RemoveSecondFactor (none there)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: NothingToDo |

#### Administer: Rename (the name is free)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(None) / Unchecked / Assumed / Proven | state unchanged; write Rename; audit admin_renamed |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) | refused: AwaitsActivation |

#### Administer: Rename (the name is the account's)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(None) / Unchecked / Assumed / Proven | refused: NothingToDo |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) | refused: AwaitsActivation |

#### Administer: Rename (the name is taken)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: AwaitingActivation(None) / Unchecked / Assumed / Proven | refused: UsernameTaken |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) | refused: AwaitsActivation |

#### Administer: Email (the address is free)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Assumed, email change None | state unchanged; write Email(Assumed); sessions Every; links [PasswordReset, EmailChange]; audit admin_email_changed with notice EmailChanged |
| live: Assumed, email change Pending | → email change None; write Email(Assumed); sessions Every; links [PasswordReset, EmailChange]; audit admin_email_changed with notice EmailChanged |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None), email change None | state unchanged; write Email(KeepAwaiting); sessions Every; links [PasswordReset, EmailChange]; audit admin_email_changed with notice EmailChanged |
| live: AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None), email change Pending | → email change None; write Email(KeepAwaiting); sessions Every; links [PasswordReset, EmailChange]; audit admin_email_changed with notice EmailChanged |
| live: Unchecked / Proven, email change None | → Assumed; write Email(Assumed); sessions Every; links [PasswordReset, EmailChange]; audit admin_email_changed with notice EmailChanged |
| live: Unchecked / Proven, email change Pending | → Assumed, → email change None; write Email(Assumed); sessions Every; links [PasswordReset, EmailChange]; audit admin_email_changed with notice EmailChanged |

#### Administer: Email (the address is the account's)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: NothingToDo |

#### Administer: Email (the address is taken)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: EmailTaken |

#### Administer: PasswordChange(Required), declined by the product (any declined change is refused the same way, audited as itself)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: ProductRefused; audit admin_password_change_required_refused |

#### Delete, the name reserved

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | → Deleted(Reserved); sessions Delete; second factors removed; allowances cleared; links [All]; hooks [RemoveCredentials, AccountDeleted]; purge queued; audit admin_deleted; end MarkDeleted(Reserved) |

#### Delete, the name released

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | → Deleted(Released); sessions Delete; second factors removed; allowances cleared; links [All]; hooks [RemoveCredentials, AccountDeleted]; purge queued; audit admin_deleted; end MarkDeleted(Released) |

#### Delete, declined by the product

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| any live | refused: ProductRefused; audit admin_deleted_refused |

#### ReleaseName

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: AlreadyReleased |
| Deleted(Reserved) | → Deleted(Released); audit admin_name_released; end ReleaseName |
| any live | refused: NoAccount |

#### ReleaseName, declined by the product

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: ProductRefused; audit admin_name_released_refused |
| Deleted(Reserved) | refused: ProductRefused; audit admin_name_released_refused |
| any live | refused: NoAccount |

#### RemoveUnactivated: no live account has the name

| State | Outcome |
| --- | --- |
| Absent | state unchanged; end ReleaseHold |
| Deleted(Released) | refused: Skipped |
| Deleted(Reserved) | refused: Skipped |
| any live | refused: Skipped |

#### RemoveUnactivated: the account named, its window over, removal asked

| State | Outcome |
| --- | --- |
| Absent | refused: Skipped |
| Deleted(Released) | refused: Skipped |
| Deleted(Reserved) | refused: Skipped |
| live: AwaitingActivation(Ended) | needs RemoveUnactivated |
| live: AwaitingActivation(None) / Unchecked / Assumed / Proven | state unchanged; end ReleaseHold |
| live: AwaitingActivation(Open) | refused: Skipped |

#### RemoveUnactivated: the product removes it

| State | Outcome |
| --- | --- |
| Absent | refused: Skipped |
| Deleted(Released) | refused: Skipped |
| Deleted(Reserved) | refused: Skipped |
| live: AwaitingActivation(Ended) | → Absent; allowances cleared; links [All]; end Remove |
| live: AwaitingActivation(None) / Unchecked / Assumed / Proven | state unchanged; end ReleaseHold |
| live: AwaitingActivation(Open) | refused: Skipped |

#### RemoveUnactivated: the product keeps it

| State | Outcome |
| --- | --- |
| Absent | refused: Skipped |
| Deleted(Released) | refused: Skipped |
| Deleted(Reserved) | refused: Skipped |
| live: AwaitingActivation(Ended) | refused: Kept |
| live: AwaitingActivation(None) / Unchecked / Assumed / Proven | state unchanged; end ReleaseHold |
| live: AwaitingActivation(Open) | refused: Skipped |

#### RemoveUnactivated: the account was renamed meanwhile

| State | Outcome |
| --- | --- |
| Absent | refused: Skipped |
| Deleted(Released) | refused: Skipped |
| Deleted(Reserved) | refused: Skipped |
| any live | refused: Skipped |

#### FinishAccessReview (in a session opened by PasswordReset)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, access review Done | refused: NothingToDo |
| live: Active, Unchecked / Assumed / Proven, access review Due | → access review Done; write FinishAccessReview; sessions CarryOver; audit access_review_finished |
| live: Disabled | refused: MayNotSignIn |

#### FinishAccessReview (in a session opened by SignIn)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, access review Done | refused: NothingToDo |
| live: Active, Unchecked / Assumed / Proven, access review Due | refused: AccessReviewInProgress |
| live: Disabled | refused: MayNotSignIn |

#### SignIn (started by PasswordReset)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven | state unchanged |
| live: Disabled | refused: MayNotSignIn |

#### SignIn (started by SignIn)

| State | Outcome |
| --- | --- |
| Absent | refused: NoAccount |
| Deleted(Released) | refused: NoAccount |
| Deleted(Reserved) | refused: NoAccount |
| live: Active, AwaitingActivation(Open) / AwaitingActivation(Ended) / AwaitingActivation(None) | refused: MayNotSignIn |
| live: Active, Unchecked / Assumed / Proven, access review Done | state unchanged |
| live: Active, Unchecked / Assumed / Proven, access review Due | refused: AccessReviewInProgress |
| live: Disabled | refused: MayNotSignIn |

<!-- lifecycle-table:end -->

## CAPTCHA（`captcha`，#1007）

- **形态**：驱动在 L1 的 `aster_forge_captcha`（`ImageProvider`，`TurnstileProvider`），内核在这里。`Captcha::new(cache, limiter, clock, namespace, provider, policy)` 一次建好；`set_policy` 热更新策略（下一个请求生效，已签发挑战保留签发时的预算周期）。
- **产品调用点**：路由入口在登录退避、凭证和事务之前调用 `Captcha::verify_if_required(requirement, CaptchaProof)`，不需要 captcha 的流程直接放行、不读缓存；`challenge()` 出题；`public_policy()` 投影给前端；管理端 `preview(&policy)` 用待保存配置渲染一张不入缓存的图。
- **服务端挑战**：挑战记录在缓存键 `{namespace}:challenge:{id}` 下，只存答案规范化后的 `TokenHash`（SHA-256）、`expires_at`（Unix 秒）和签发时钉死的 `budget_period_secs`；答案规范化=trim、去空白、ASCII 大写。正确答案用 `take` 原子消费记录：两个并发的正确答案只有一个被接受，另一个得到 `Expired`（修复 Yggdrasil 先 get 后 delete 的竞态）。
- **尝试预算**：每个挑战一个 GCRA 桶 `{namespace}:attempts:{id}`，周期=签发时 TTL、burst=当前策略的 `max_attempts`，`fallback` 由策略给出。比较答案之前先扣一次尝试（正确和错误答案都扣）：预算用完（`Spent`）答 `Expired`，正确答案也不例外，但不删记录（拿到最后一个名额的并发请求仍可能用 `take` 消费它，稍后的尝试读到的都是耗尽的桶，同样答 `Expired`）；`Allowed { remaining: 0 }`（`Last`）对错误答案答 `Invalid`、记录保留，对正确答案接受并消费记录；`Allowed { remaining > 0 }`（`More`）对错误答案答 `Invalid`、记录保留，对正确答案接受并消费记录。`Limited`/`Refused`/GCRA 错误当作耗尽。TTL 改动不重新武装在途挑战的预算；收紧 `max_attempts` 对在途挑战立即生效。`take` 之后再读一次时钟，超过 `expires_at` 的消费答 `Expired`。
- **Token 提供方**：`challenge()` 只返回 `Widget { kind, site_key }`，不写缓存；`verify_if_required` 校验非空与 `MAX_CAPTCHA_TOKEN_BYTES`（2048）上限后调用 `TokenVerifier::verify(token, source)`：`Accepted` 通过，`Rejected` → `Invalid`，提供方错误 → `Unavailable`（不静默放行）。Turnstile 的 `error-codes` 里 `internal-error`、`invalid-input-secret`、`missing-input-secret`、`bad-request`、`sitekey-secret-mismatch` 或未知码归为提供方错误（`CaptchaProviderError::ProviderRefused`），只有 `invalid-input-response`/`missing-input-response`/`timeout-or-duplicate` 才是用户 token 的 `Rejected`。
- **错误**：`CaptchaError::{Required, Invalid, Expired, Unavailable, Clock}`；产品把前三者映射为客户端错误，后两者映射为服务端错误。
- **测试**：后端无关的场景在 `tests/captcha_support/contract.rs`，内存缓存（`captcha` 集）与真实 Redis（`captcha-redis` 集，需 Docker）各跑一遍；内存特有的包装（计数缓存、读屏障交错、推进时钟的缓存）在 `tests/captcha.rs`。
- **挑战生命周期**（`captcha::lifecycle::next`，纯函数，下表由测试生成，`ASTER_FORGE_UPDATE_CAPTCHA_TABLE=1` 重写）：

<!-- captcha-table:start -->
| State | Correct (More) | Correct (Last) | Correct (Spent) | Wrong (More) | Wrong (Last) | Wrong (Spent) |
| --- | --- | --- | --- | --- | --- | --- |
| Absent | → Absent; Expired | → Absent; Expired | → Absent; Expired | → Absent; Expired | → Absent; Expired | → Absent; Expired |
| Open | → Absent; Accepted | → Absent; Accepted | → Open; Expired | → Open; Invalid | → Open; Invalid | → Open; Expired |
| Elapsed | → Absent; Expired | → Absent; Expired | → Absent; Expired | → Absent; Expired | → Absent; Expired | → Absent; Expired |

<!-- captcha-table:end -->


## 威胁模型

本节划定 auth 防什么、不防什么，是审查 auth 的边界。"依据"一列指向实现或测试；改动机制时同步更新对应的行。

### 1. 保护什么

| 资产 | 说明 |
|---|---|
| **邮箱是否注册过** | 首要保护对象：给一个邮箱，外人无法判断它在本实例有没有账号 |
| 凭据 | 密码（argon2）、TOTP secret（密封）、恢复码、验证链接 secret（keyed hash） |
| 会话 | access/refresh、会话撤销立即生效 |
| 实例归属 | 首装只能发生一次（first_account），不能被重新打开 |
| 受害者邮箱 | 不能被用来轰炸别人的邮箱（额度） |

**注册路径不保护用户名是否存在**（47，2026-12-09）。这是结构决定的：用户名被占用时，"已被占用"这个答案必须交给注册者本人，否则他换不了名字；而邮箱被占用时，答案只交给邮箱主人（提醒信）。即使用户名冲突也改成"请查收邮件"，信也是寄到注册者自己的邮箱，照样会说出来。要防，只能让用户名不再唯一或不再由用户选，这属于产品语义。登录路径照样保护用户名：不存在的用户名和密码错误回答一样、耗时一样，见 O1–O3。只靠注册路径或产品公开页面（例如 Ygg 的角色名）就能得到的用户名信息不算漏洞；但通过用户名推出邮箱是否注册，仍然算。

### 2. 攻击者

| 编号 | 能力 | 在范围内 |
|---|---|---|
| A1 匿名远程 | 只能发 HTTP 请求，能精确测响应时间，能并发，受产品限流约束 | 是 |
| A2 注册者 | A1 的能力，加上能用自己的邮箱注册，并收到发给自己的邮件 | 是 |
| A3 已登录用户 | 有自己的会话 | 是 |
| A4 持有泄漏物 | 拿到别人的一条链接、一个 refresh token 或 cookie | 是（限于撤销和过期） |
| A5 数据库只读 | 拿到备份或快照 | 部分（见 §4） |
| A6 运维 / 服务器权限 / master key / JWT key | 拿到整台机器或其上的密钥 | 否：属于运维边界，不是应用的问题（47，2026-12-09） |
| A7 观察受害者邮箱或 SMTP 路径 | — | 否 |
| A8 TLS 中间人 | — | 否（交给 TLS） |

### 3. 探测途径：防 / 接受 / 不防

"判别对象"都是"这个邮箱有没有账号"，另有注明的除外。

| # | 途径 | 状态 | 机制 | 钉住它的地方 |
|---|---|---|---|---|
| O1 | 登录：响应内容 | 防 | 不存在、已删除、不可登录的账号一律按"不存在"回答 | verifier 测试 |
| O2 | 登录：响应耗时 | 防 | 不存在的账号照样算一次 dummy hash，和真账号共用同一个排队许可；`verify_password` 用等待语义，不返回 Busy | `credentials/verifier.rs`，crate 文档 §verifier |
| O2r | 登录：账号还保存着旧哈希参数 | **接受** | 已知的耗时差异，下次登录 rehash 后收敛 | crate 文档"已接受的剩余风险" |
| O3 | 登录：退避计数 | 防 | 未知账号也计入退避 | `CredentialVerifier::verify`（未知账号同样记失败）、`credentials` 的退避测试 |
| O4 | 重置密码、重发激活：响应 | 防 | 请求路径同步入队，不查库，所有地址回答都一样 | `flows.rs` |
| O5 | 重置密码、重发激活：耗时 | 防 | 同上，请求路径上没有数据库操作 | `flows.rs` |
| O6 | 注册：邮箱空闲 vs 已被占用的回答 | 防 | 回答相同，两个事务形状相同（一个 upsert，再加一次写） | `flows.rs` 注册段 |
| O6r | 注册：两种情况各自那"一次小写入"的耗时差 | **接受** | 账号 insert 和占位 update 的差异，已在文档里写明 | `flows.rs:48` |
| O7 | 注册：之后再注册同名时的回答 | 防 | 两种情况都把名字占到窗口结束，都回答"用户名已被占用" | #585 |
| O8 | 清理：名字被释放的时间 | 防 | 只有一条释放路径，按 (held_until, username) 排序，等锁而不是跳过 | #585 第二、三轮审查 |
| O8r | 清理：等账号锁超时，这一轮整体结束，后面的名字留到下一轮 | 防 | 每次释放受 `DeliveryDeadline` 限制，超时由服务器端取消，这一轮以 `PastDeadline` 结束并记一条带阶段的 WARN；注册者够得着的路径都不会持有已过窗口账号的锁（见 O9），所以这种结束不取决于账号主人 | #602：`a_release_waits_no_longer_than_the_deadline` |
| O9 | 注册者能否把这种差别"推"出来（发起请求去占锁、制造积压） | 防 | 每个流程（重置、重发激活、地址被占用的通知）在锁账号之前先预检窗口，窗口已过的账号直接拒绝，锁下再判一次；带过期链接的激活在锁之前拒绝；登录找不到待激活账号；释放时等锁；`limit` 按名字计数。剩余的一处：用已被占用的地址注册时，`register_in` 的插入对地址主人的账号行加共享锁直到注册事务结束，这段时长由产品的注册事务决定，产品必须让它也受同一个 `DeliveryDeadline` 限制（`RetryConfig::within`，见 flows 文档的注册示例） | #585；#602：`a_held_account_delays_the_release_without_skipping` |
| O10 | 邮件轰炸受害者 | 防 | 每个流程一个额度槽；"地址已被占用"提醒走独立额度，不消耗主人的激活邮件额度 | verification cooldowns |
| O11 | 报错里回显输入 | 防 | 报错不带输入（#528），`StrEnumError` | config/macros 测试 |
| O12 | 猜验证链接 | 防 | 高熵 secret，库里只存 keyed hash；失效链接直接拒绝，不算哈希 | `LinkSecret`（`LinkSecret::parse`、`VerificationTokenStore::find_link`） |
| O13 | TOTP 重放 / 猜码 | 防，有剩余风险 | 单调递增的 `last_used_step`；剩余风险等价于一次猜测，受尝试预算约束 | crate 文档 TOTP 段 |
| O14 | 重新打开首装 | 防 | first_account 只写一行、永不删除；第一个账号的 `register_in`、`create_account_in`（或其他建号流程）或导入在同一个事务里写入 | #585 |
| O15 | 会话撤销后仍然可用 | 防 | `Sessions::live` 每次请求都读 session 行 | sessions 测试 |
| O16 | 注册路径和接受邀请时用户名是否存在 | **不防** | 答案必须交给注册者本人（§1）；接受邀请同理：持有有效邀请链接的人可以经 `InvitationAcceptance::UsernameTaken` 试探用户名，和注册一样接受（47，#747）；登录路径由 O1–O3 保护 | `a_taken_name_keeps_the_invitation` |
| O17 | 数据库容量、连接耗尽这类 DoS | **不防（交给产品限流和部署）** | auth 只保证不会因此泄漏账号信息（O2 的等待语义） | — |
| O18 | 重置确认：回答与耗时 | 防 | 失效链接、账号已不接受的链接在哈希之前拒绝（测试用超过长度上限的新密码，回答仍是 `LinkNotValid` 而不是 `PasswordRejected`）；有效链接只在锁外哈希一次；所有拒绝都回答 `LinkNotValid`。差别只有链接持有者（邮箱主人）看得到 | `a_refused_reset_writes_only_its_audit`、`an_unproven_reset_removes_credentials`、`password_sign_in_off_refuses_the_reset`、`a_reset_past_the_window_is_refused` |
| O19 | 重置确认：注册窗口已过的待激活账号 | 防 | 锁前用未加锁的时钟预检、锁下按锁的时间再判，都拒绝，不等账号锁（同 O9） | `a_reset_past_the_window_is_refused` |
| O20 | 关闭密码登录之后的旧重置链接 | 防 | 锁前、锁下都从当前策略读开关：关闭时锁前就拒绝，什么都不写；在等锁期间才关闭的，锁下拒绝，只记一条 `ResetRefused` 审计。重新打开后仍有效的链接恢复可用 | `password_sign_in_off_refuses_the_reset`、`password_sign_in_off_meanwhile_refuses` |
| O21 | 别人注册了你的地址：你重置后对方还能进来（判别对象：账号访问权，不是邮箱） | 防 | 每次重置（不论地址是否已证明）在同一事务的 Token 阶段删掉这个账号的其他所有链接和验证码，并清掉待确认的新地址：注册者事先留着的改邮箱链接失效，拿不回账号；会话版本加一；地址既未证明也未假定的账号再由 `remove_credentials_in` 移除不用登录就能进来的东西（产品在其中清掉自己表里待确认的改动）；访问复查结束前 bearer 会话被拒绝。第二因子保留（只有管理员能移除） | `links_issued_before_a_reset_die_with_it`、`an_unproven_reset_removes_credentials`、bearer 测试 |
| O22 | 同一条重置链接用两次 | 防 | 链接在写入之后消费，被别人先用掉则整体回滚 | `two_confirmations_of_one_link_reset_once` |
| O23 | 管理员变更或建号：操作者的会话已结束、已不能登录，或无权做这项变更、无权建号 | 防 | `lock_for_admin` 在锁下判断操作者的会话（`SignInAgain`）；`may_administer_in` 在同一把锁下读角色；拒绝只记 `AdministrationRefused` 审计，不写别的。建号（#709、#721）：`create_account_in` 同样在锁下判断操作者的会话，什么都不写就回答 `SignInAgain`；谁能建号由产品的 `may_administer_in`（`AdminRequest::Create`）在操作者的锁下、任何写入和认领名字之前判断，拒绝只记 `AdministrationRefused(Create)` 审计，不写别的；密码登录关闭时拒绝，建号记 `Administered(Create)` | `the_product_decides_and_the_actor_is_audited`、`a_refused_batch_writes_nothing`；`tests/accounts/admin.rs` 的 `an_administrator_is_judged_and_the_target_held`、`an_administrator_may_need_a_recent_sign_in`、`an_administrator_whose_sessions_end_while_waiting_signs_in_again`；建号：`the_product_decides_who_may_create`（含命令行被拒）、`the_command_line_creates_an_assumed_account`（命令行也问 hook）、`the_administrator_is_judged_and_audited`、`the_product_chooses_the_recency_of_the_sign_in`、`password_sign_in_off_refuses_a_creation` |
| O24 | 设临时密码、停用之后，之前发出的重置链接 | 防 | 在同一个事务里结束账号的重置链接，重新启用后也不会复活。接受：设临时密码之前已经排队的重置请求仍可能在之后投递一条新链接；链接只寄到账号主人自己的邮箱，而且队列在各实例的进程内存里，跨实例清不掉 | `a_temporary_password_ends_the_reset_links`、`disabling_ends_the_reset_links` |
| O25 | 要求改密码、设临时密码、移除第二因子之后仍在用的会话 | 防 | 会话版本加一，所有会话结束（`PasswordChange(Waived)` 也是）；要求改密码之后，新会话限制为 `MustChangePassword`，bearer 被拒 | `a_required_password_change_signs_out_everywhere`、`an_administrator_waives_a_password_change`、`removing_second_factors_ends_sessions` |
| O26 | 改名改到被保留的名字，或别的账号（包括已删除的）用过的名字 | 防 | 和注册一样先认领名字（保留也算），再用加锁的读确认没有账号用着，已删除账号的名字也算被占用；并发改成同一个名字，后一个等前一个提交后回答 `UsernameTaken`；窗口内的待激活账号不改名 | `a_rename_claims_the_name`（含已删除账号的名字）、`concurrent_renames_to_one_name_answer_taken`（PG、MySQL） |
| O27 | 删除账号之后还能进来：旧会话、pending sign-in、第二因子、重置链接、发送名额、产品凭据、待定的外部链接提议 | 防 | 第一步在一个事务里按锁序删掉 Forge 的这些行（开 external 时由 Forge 一并删掉外部身份），再跑产品的 `remove_credentials_in`；账号行清掉地址和 hash、状态停用。待定的外部链接提议不在这里删：账号已停用，提议到期失效。测试证明：每张表都显式归类，Forge 删除的那些表里不再有这个账号的行，别的账号的行不受影响。剩余：只校验签名、不查库的服务在 access token 过期前仍然接受它（见会话一节） | `every_table_is_classified`、`a_deletion_leaves_nothing_that_reaches_the_account`、`an_unproven_reset_removes_the_external_identities`；external_auth `deletes_replace_the_cascades`、`a_deletion_removes_the_accounts_identities` |
| O28 | 删除提交了但清理任务没记下（内容永远留着），或清理任务记下了但删除回滚 | 防 | Forge 的执行器在 `delete_account_in` 的事务里、产品 hook 之后入队清理任务，出错整个删除回滚 | `the_purge_task_commits_with_the_deletion` |
| O29 | 清理任务删到存活账号的内容 | 防 | 清理每批只能拿 `lock_deleted` 给的 `DeletedHeld`，存活或不存在的 id 是 `NotDeleted`；`deleted_at` 只有删除写，没有地方清掉它 | `a_purge_locks_deleted_accounts_only` |
| O30 | 已删除账号的名字或地址被别人拿去，冒充原来的人（历史、作者） | 防 | 名字默认保留，只有管理员经 `release_deleted_name_in`（产品的 `may_administer_in`（`AdminRequest::ReleaseName`）判断，记审计）才释放成 `~<id>`；地址立即释放，但注册得到新 id，旧账号保持已删除。id 不复用：唯一硬删账号行的是 `delete_unactivated`，SQLite 用 AUTOINCREMENT，PostgreSQL 用序列，MySQL 8.0.19 起自增计数器持久化 | `a_kept_name_is_released_on_demand`、`ids_are_never_reused`、`nothing_deletes_or_hands_over_an_account_by_itself` |
| O31 | 账号被自动删除或转交 | 防 | Forge 没有删除存活、停用或已删除账号的定时任务（只有从未激活、过了窗口的账号）；删除和释放名字都是管理员入口，由产品判断；一年后跑完所有清理，账号不变 | `nothing_deletes_or_hands_over_an_account_by_itself` |
| O32 | 被盗的会话改密码，把主人锁在外面 | 防 | 有当前密码时不要求近期登录，在同一个请求里要 reverify 要的东西：有效会话算一个因子；没有第二因子的账号用当前密码（经验证器，带退避，和登录同一个退避，谁能在登录页这样试）证明另一个；没有密码的账号（外部 provider 建的号）设第一个密码时，有效会话按 `Recency::Recent` 证明（登录超过 10 分钟要重新登录），锁下重读账号，若会话版本未变而账号已有密码回答 `CurrentPasswordRequired`（并发改密、重置、管理员设密推进版本，先得到 `SignInAgain`）；有生效 TOTP 的账号还要验证码（先扣产品的第二因子额度）或带用户验证的 passkey，恢复码不收，没给回答 `SecondFactorNeeded`。第二因子在自己的事务里、TOTP 行的锁下检查，改密码事务在账号锁下再读一次有没有 TOTP。改密码不记作登录，其他 Recent 操作照旧要确认。过不了什么都不写。残余：第二因子在改密前的独立事务里已消费，若随后的改密事务因会话结束、版本推进或管理员动作回答 `SignInAgain`，已花的 TOTP 步与尝试次数不回滚（自伤：本人 30 秒内的码白花；改密的事务形状不为此改动）。残余：知道密码、拿着无 TOTP 账号任意年龄会话的人能改（与 reverify 对这种账号要求的相同） | `a_refused_change_writes_nothing`、`a_stale_session_proves_itself_with_the_current_password`、`a_totp_account_changes_with_its_code`、`a_verifying_passkey_is_the_second_factor` |
| O33 | 改密码之后，之前发出的重置链接还能用 | 防 | 同一个事务里按用途结束重置链接；其他用途的链接保留 | `a_change_keeps_this_session_and_ends_the_rest` |
| O34 | 改密码之后，其他设备仍然登录着 | 防 | 会话版本加一，其他浏览器会话、启动器的 bearer 会话、等第二因子的登录和产品绑定版本的凭据都结束，只有改密码的会话接续到新版本；旧的 refresh token 回答"已结束"，不会被当作重放把接续的会话撤掉；在改之前会话已被结束的证明不能再改 | `a_change_keeps_this_session_and_ends_the_rest`、`a_change_ends_every_other_way_in`、`a_change_after_sessions_ended_is_refused` |
| O35 | 被盗的会话把地址改成攻击者的，再去重置密码 | 防；残余接受 | 新地址要求近期登录；确认要新地址邮箱里的链接，并且在同一个账号的会话里打开；确认后给旧地址寄通知。**残余接受（47，2026-12-10）**：登录 10 分钟内被盗、而且攻击者控制新地址邮箱的会话仍能改，主人从通知里得知。自助改邮箱时让会话版本加一挡不住这个剩余风险（攻击者就在当前会话里），真正起作用的是寄给旧地址的通知 | `a_new_address_needs_a_recent_sign_in`、`only_the_accounts_session_confirms`、`a_change_is_confirmed_in_the_accounts_session` |
| O36 | 用改邮箱探测某个地址是否已注册 | 防 | 空闲和被占用的地址回答一样；写入一样（同一种按地址计的额度槽、待确认地址、一条链接），只有邮件内容不同，地址主人收到的通知不提任何账号；申请时判断是否被占用用不加锁的读，主人账号行被锁着时申请也不会等，耗时与是否被占用无关。这个读可能是旧的：竞争时链接可能寄到一个刚被别人拿走的地址，但链接对那个地址的主人没用（确认需要申请人的会话，并用加锁的读再查一次） | `a_taken_address_answers_alike`、`a_held_owner_row_does_not_delay_a_request` |
| O37 | 待确认的改邮箱占住别人的地址 | 防 | 待确认地址不占用任何东西（没有索引），确认时才用加锁的读检查是否空闲 | `an_address_taken_meanwhile_spends_the_link` |
| O38 | 入侵者开始的改邮箱活过主人的重置 | 防 | 重置清掉待确认地址和所有链接，并调用产品的 `account_recovered_in` 清掉产品自己的待办 | `a_reset_ends_a_pending_change` |
| O39 | 别人确认了改邮箱的链接（邮件扫描器、没有这个账号会话的浏览器、别的账号） | 防 | 确认需要链接所属账号自己的会话 | `only_the_accounts_session_confirms` |
| O40 | 管理员改地址之后，旧会话和旧链接还能用 | 防 | 会话版本加一，重置链接和改邮箱链接结束，状态变成已假定，给旧地址寄通知 | `an_administrator_changes_the_address` |
| O41 | 暴力猜邮件验证码 | 防 | 令牌表里的带密钥 HMAC；验证码绑定到寄出它的那次待完成登录，重寄替换验证码但**沿用这次登录已经用掉的尝试次数**（用完回答 `SignInAgain`，只有重新过第一因子的新登录才有新的次数）；读验证码之前先扣账号共享的第二因子额度；错误的尝试提交。残余：验证码在绑定核验之前消费（消费是令牌行上的一条条件更新），同账号两个并发待完成登录时，先寄出的码可能被另一请求消费后因绑定不符被拒，两条都进不去，重寄即恢复；码只寄给账号主人，安全面不变。按 Drive 现在的配置算最坏情况：8 位验证码（10^8 种）、每次登录 5 次尝试、验证码邮件每账号每分钟一封（所以每小时最多 60 次带验证码的登录，每次都要重新过第一因子）、共享额度每 180 秒一次外加 5 次突发（每小时最多 25 次）：每小时最多 min(60×5=300, 25) = **25** 次尝试，猜中概率每小时 ≤ 2.5×10^-7，每天 ≤ 485/10^8 ≈ 4.9×10^-6；即使额度配置失效，光靠验证码这一层每小时也只有 300 次（≤ 3×10^-6） | `the_allowances_and_attempts_hold`、`a_code_signs_in_and_proves_an_assumed_address` |
| O42 | 寄到没人担保的地址的验证码把它证明了 | 防 | 未核实、待激活的地址既不提供也不寄验证码；接受的验证码只证明它的目标地址，而且目标必须是账号现在的地址 | `codes_go_only_to_vouched_addresses`、`a_code_to_a_former_address_is_refused` |
| O43 | 验证码邮件或改邮箱邮件淹没一个邮箱 | 防 | 验证码按账号和按地址同一次判断额度，用完什么都不写；改邮箱的按地址额度见 O36 | `the_allowances_and_attempts_hold`、`a_taken_address_answers_alike` |
| O44 | 不寄信时注册暴露已被占用的地址 | 接受 | 关闭激活时注册照旧回答"已被使用"（47，2026-12-09） | 文档 |
| O45 | 用没人核实过的地址建账号（D5），或别的目录断言的地址被当成权威（nOAuth） | 防 | 只从 provider 权威的地址（已证明）、报告已核实的地址（已假定）或邮件确认过的地址（K8）建账号；建出的账号没有密码。Microsoft、QQ 的"已核实"从不算。受信任租户只能是 `provider::microsoft::trusted_tenant` 给出的 `MicrosoftTenantId`（Microsoft provider 且配置的就是这个单租户；`common`、`organizations`、`consumers`、别的 kind、不一致都在保存时拒绝），并且只认这个租户签发给自己成员的 token（`tid` 等于 issuer 的租户，且等于受信任的租户；没有别的 `idp`、`acct` 不存在或为 0，B2B 访客不算），还要 `xms_edov` 为 `true`（租户验证过地址的域名）。**产品义务：必须在 Entra 应用注册里开启 `xms_edov` 可选声明；没开启时受信任租户不为任何地址担保**（fail closed）：别的目录或访客断言的地址从不算权威。运行时从 provider 行建 policy 时 `trusted_tenant` 出错（行在保存检查之外被改了），当作不受信任（`None`）并记警告，不让登录失败 | `a_vouched_address_creates_the_account`、`a_new_identity_is_judged`、`a_verified_flag_counts_only_where_it_means_something`、`a_trusted_tenant_vouches_only_for_its_own_tokens`、`a_trusted_tenant_is_the_configured_single_tenant`、`a_token_reports_the_tenant_that_issued_it`、`only_a_member_with_a_verified_domain_vouches` |
| O46 | provider 报告的已核实地址接管已有的本地账号（Drive、Ygg 的 `auto_link_verified_email_enabled`） | 防 | 从不按地址关联：回答"登录你的账号再关联"，什么都不关联；关联在 K8 的关联页、近期登录之后。待定流程只记 provider 担保的地址（锁下判断的证据），不记原始的 verified 标志 | `a_new_identity_is_judged` |
| O47 | 回调期间 provider 被关闭或修改（G1） | 防 | 提交的事务在 `Provider` 阶段共享锁住并重读 provider 行（锁本身是产品 `lock_provider_in` 的 SQL，测试只验证重读）；建账号的事务再锁一次并重新判断，变了就回滚；建账号时地址已被占用，用同一个判断（`vouched`）重新判断，主人登录再关联 | `a_linked_identity_is_judged`、`the_creation_judges_again`、`a_taken_address_is_judged_again` |
| O48 | 通过 provider A 关联的身份经 provider B 登录（同一 namespace 和 subject） | 防 | 身份行的 provider 栅栏：拒绝 | `a_linked_identity_is_judged` |
| O49 | 地址不在 provider 的域名列表里 | 防 | 拒绝，新身份和已关联的身份都一样；没有地址的已关联身份照常登录（m9）。解析不了的 `email` 声明当作没有地址，所以已关联身份报一个畸形地址也照常登录（m9 的同一取舍） | `a_new_identity_is_judged`、`a_linked_identity_is_judged` |
| O50 | 用旧的或别人的声明静默证明地址 | 防 | 只认这次登录的声明里 provider 权威的地址，并且等于锁下读到的账号地址；非权威域名的已核实地址、和账号不同的权威地址都不证明 | `a_linked_identity_is_judged` |
| O51 | 重放回调、CSRF、登录固定 | 防 | state 的哈希加上 `__Host-` 浏览器绑定 cookie，只能消费一次，只在发起的浏览器里。Forge 给每个登录的 cookie 一个随机后缀的名字（`[__Host-]<产品前缀>-external-sign-in-<随机>`），一次登录不会覆盖另一次；产品只渲染 Forge 的 cookie intent。回调是 provider 的跨站顶层导航，来源校验拒绝它；登录成功时 `ExternalSignIn::SignedIn` 带回 `SourceChecked`（#845），这个证明只来自上述绑定，只在登录事务提交后给出，待定流程、拒绝和错误都没有。由部署方选择；纯 HTTP 下 cookie 不能带 `__Host-` 前缀、不带 Secure，失去这层保证 | `the_started_cookie_is_forges_and_each_start_names_its_own`、`a_callback_is_taken_once_in_its_browser`、`a_signed_in_callback_sets_the_session_cookies`、`https_cookies_are_host_prefixed_and_secure` |
| O52 | 通过外部登录得知一个经 provider 核实的地址是否已注册 | 接受 | "登录你的账号再关联"会告诉这个 provider 账号的主人他的地址在这里有账号；他已经向 provider 证明了这个地址（设计 §3.5） | 文档 |
| O53 | 两个首次回调同时建账号，或抢占用户名 | 防 | 唯一索引加重试：后一个等前一个未提交的地址，之后得到"登录再关联"，不会出错；建账号期间身份被别的回调关联了，回滚并经那个关联登录；用户名最多试 5 个，都被占用回答"再试一次"，什么都不写。建号先用共享锁读名字和地址，被占就不插入（MySQL 上被拒的插入会锁住唯一索引的间隙，让无关建号等到事务结束，#663 已修）。仍剩的：MySQL 上新名字或地址恰好等于刚释放、尚未清理的索引项，或者读和插入之间被别人抢先提交时，无关建号会等这个建号事务结束：影响吞吐，不影响正确性 | `two_first_callbacks_create_one_account`、`an_identity_linked_meanwhile_signs_in_through_the_link`（PostgreSQL、MySQL，等待由锁视图确认）、`exhausted_usernames_answer_try_again`、`open_creations_hold_up_no_unrelated_one`（PostgreSQL、MySQL） |
| O54 | 已删除或已停用账号的身份 | 防 | 回答 `AccountUnavailable`，什么都不写 | `a_linked_identity_of_an_unavailable_account_is_refused`（待激活、停用、已删除） |
| O55 | 邮件步骤的链接被别处打开（邮件扫描器、另一个浏览器） | 防 | 链接绑定待定流程，确认还要发起浏览器的 cookie；别处回答"在开始的窗口里粘贴"，什么都不写 | `the_confirmation_is_refused` |
| O56 | 邮件步骤淹没一个邮箱；共享的地址额度被别人用完 | 防；残余接受 | 按身份和按地址各每分钟 1 封、每天 3 封；身份用完回答 429，地址用完回答一样但不铸链接、不寄信。**残余，接受（47，2026-12-10）**：地址额度是所有身份共享的，有三个免费 IdP 账号的人一天内就能让受害者的邮件步骤只回答"已寄出"而收不到信。最坏情况是一条注册路径晚一天，不会接管账号；和 O43、O57 是同一个取舍 | `the_ask_is_refused_and_limited` |
| O57 | 邮件步骤暴露地址是否已注册 | 防 | 请求不读账号，回答只取决于身份和流程；只有打开了寄到这个邮箱的链接的人才得知"登录再关联"。两种"已寄出"写入一样（流程都延长），只在时间上不同，最多透露"这个地址的邮件步骤额度用完了" | `the_ask_is_refused_and_limited`、`an_address_with_an_account_signs_in_to_link`、`the_ask_refuses_without_mail_or_registration` |
| O58 | 邮箱确认把身份关联到已有账号（邮箱即关联） | 防 | 确认只建新账号；地址已有账号时回答登录再关联，链接不消费，什么都不关联 | `an_address_with_an_account_signs_in_to_link` |
| O59 | 关联页把身份关联到别人的或旧的会话的账号 | 防 | 需要 10 分钟内登录过的会话、发起浏览器里存活的待定流程、能登录的账号（与经 provider 登录同一准入）；provider 有域名列表时，provider 的地址和账号自己的地址都必须在列表里（Drive 的规则）；完成和拒绝只接受带产品 CSRF token 的 POST（`Lax` cookie 会跟着顶层 GET）；给账号地址寄"新的登录方式"通知并记审计 | `a_recent_session_links`、`the_link_is_refused`、`the_account_and_the_flow_must_allow_it` |
| O60 | 关联或确认期间 provider 被关闭或修改（G1） | 防 | 两步都在 `Provider` 阶段锁并重读 provider；确认的建账号事务里关闭、注册关闭、不在域名列表里都回滚 | `the_link_is_refused`、`the_confirmation_is_refused` |
| O61 | 邮箱快照被当成关联依据，或显示过时的地址 | 防 | 快照只显示，每次登录跟着 provider 刷新（没有报告就是 `NULL`），从不比较、从不按它找账号 | `the_snapshot_follows_and_never_links` |
| O62 | 关联请求重复（丢了响应）写两次、寄两封 | 防 | 流程已消费且身份已关联到这个账号时回答 `AlreadyLinked`，什么都不写（G2） | `a_recent_session_links` |
| O63 | 待定流程靠反复请求邮件一直活着 | 防 | 每次请求延长到现在 + 15 分钟，但最多到回调后 60 分钟，从不缩短；链接寿命跟着流程，流程结束链接也没用；到上限时 token store 读到的时间已过流程的新期限，回答"重新开始"，什么都不写 | `an_extension_stops_at_the_cap`、`the_ask_at_the_cap_starts_again`、`a_callback_decided_after_the_deadline_starts_again` |
| O64 | 密码重置后的访问复查期间，用别的途径（密码、passkey、关联登录，即重置以外的任何第一因子）登录，结束复查，或借此结束重置者的会话 | 防 | 复查到期期间只有重置给出的第一因子能登录：生命周期的 `Event::SignIn` 对别的第一因子回答 `AccessReviewInProgress`（`lock_first_factor` 回答 `SignInLock::AccessReviewInProgress`），什么都不写；重置让会话版本加一，之前的会话和待定登录都已结束，所以复查期间重置打开的会话是账号唯一的会话。会话行和待定登录行记 `opened_by_reset`；不是重置开始的待定登录或会话在复查期间出现（只有直接改库）时，`continue_sign_in` 返回 `LifecycleMismatch`，`finish_access_review` 返回 `FlowError::LifecycleMismatch`，都什么都不写、不结束复查（该行到期后清理）。复查只在两种操作里结束：主人在重置打开的会话里 `finish_access_review`（会话版本加一），或管理员担保（`AdminChange::TemporaryPassword` 或 `AdminChange::PasswordChange(PasswordChangeDue::Required)`，会话版本加一，审计记管理员；#1013）；再次重置也让版本加一，只有新一次重置打开的会话能结束复查；复查结束后别的登录照常 | `no_other_sign_in_while_the_review_is_due`、`a_sign_in_opened_otherwise_stays_so`、`a_provider_sign_in_waits_for_the_review`、`a_second_reset_moves_the_review_to_its_session`、`a_reset_sign_in_waiting_for_its_code_stays_the_resets`、`a_temporary_password_ends_the_review`、`requiring_a_password_change_ends_the_review`、生命周期不变量 `review_invariants` |
| O65 | 从许多来源（IP、IPv6 /64）分布式猜同一账号的密码 | 接受 | 登录失败退避按「提交的标识符 + 来源」计数，不只按标识符：只按标识符计数时，任何人从一个来源输错几次就能把账号主人锁在外面，这里选了防锁死。分布式猜测的缓解：每次尝试排队取一个哈希许可（argon2，全局吞吐上限，不按账号）、产品的每 IP 限流，以及 `CredentialVerifier` 的按账号（标识符）令牌桶（`LoginBackoffPolicy` 的 `AttemptBucket`，#733）。这个桶本身是接受的锁定：许多来源一起可以在攻击持续期间让这个标识符的密码登录一直被拒绝；主人仍有另一个标识符、passkey、外部登录和已打开的会话，桶空时记 `WARN`；跳过尝试桶的可信网段见 #745。不要改回只按标识符计数（47，2026-12-12） | `sources_and_identifiers_are_isolated`、`keys_are_the_canonical_identifier_and_bucket_sources`、`every_source_takes_from_the_identifiers_one_bucket`、`a_backed_off_attempt_takes_nothing_from_the_bucket`、`empty_buckets_warn_at_most_once_a_minute_with_a_count` |
| O66 | 本地建号不服从密码登录开关（产品把注册建在建号 API 上，密码登录关闭时仍能注册） | 防 | 每个本地建号流程都服从密码登录开关：store 的建号写入 `create_row` 是 crate 私有的，`create_account_in`、`register_in`、`issue_invitation_in` 和 `accept_invitation_in` 在密码登录关闭时都在做任何事之前拒绝（`FlowError::Disabled`），什么都不写。两个例外：账号导入（`accounts::import`）不看开关；开关在流程开头、锁外只读一次，建号进行中关掉开关不会让它停下 | `password_sign_in_off_refuses_a_creation`、`password_sign_in_off_refuses_every_registration`、`password_sign_in_off_refuses_invitations`；`create_account_in` 文档里钉住 `create_row` 私有的 `compile_fail` 文档测试 |
| O67 | 产品代码在请求路径上构造 `Actor::Offline`（让一个请求看起来像服务器命令行） | **不防** | 产品的误用：Forge 分不清真的命令行和它。hook 收到的是 `AdminActor::Offline`，没有命令行的产品可以在自己的 `may_administer_in` 规则里拒绝 Offline 建号；把公开注册建在它上面仍然没有激活，`EmailTaken` 会回答 | `the_command_line_creates_an_assumed_account`、`the_product_decides_who_may_create` |
| O68 | 邀请链接经 Forge 交出（返回值、列表、日志） | 防 | Forge 从不经任何返回值、列表或日志交出链接，只交给 `flow_mail` 去组成邮件（`FlowMail::Invitation`）；`Invitation`、`FoundInvitation` 的 `Debug` 不显示地址；链接随邀请结束（接受时消费，撤销或被新邀请取代时撤销）。邮件在途被截获是 A7，不防 | `an_accepted_invitation_proves_the_address`、`a_new_invitation_supersedes_and_a_revocation_ends` |
| O69 | 用邀请淹没一个地址 | 防 | 每个地址每分钟 1 封、每天 5 封，不管谁签发；产品提交时，回答 `EmailTaken` 的签发也占一个名额 | `five_invitations_a_day`、`taken_expired_and_allowance` |
| O70 | 接受已撤销、已被取代、已过期或已被接受的邀请 | 防 | 在邀请行的锁下由邀请生命周期判断（过期按锁之后读的时钟），并在同一个事务里消费链接；结束了就 `InvitationEndedMeanwhile`，连同新账号回滚；同一链接的两个接受只建一个账号，后一个得到 `EmailTaken` | `a_revocation_meanwhile_rolls_the_acceptance_back`、`an_invitation_expiring_while_awaited_is_not_accepted`、`two_acceptances_of_one_link_create_one_account` |
| O71 | 谁能以哪个操作者签发、撤销、列出邀请（列表暴露受邀地址） | **不防** | 签发由产品的 `may_administer_in`（`AdminRequest::Invite`）在操作者的锁下决定：拒绝只记 `AdministrationRefused(Invite)` 审计（带地址），不占地址额度。规则本身是产品的。撤销只收回访问，列出什么都不改，两者由产品路由决定，不问 hook。`Actor::Session` 证明的是存活的会话，不是管理员；产品在请求路径上构造 `Actor::Offline` 的误用同 O67 | `the_product_decides_who_may_invite`、`an_accepted_invitation_proves_the_address` |
| O72 | 待定登录的 token 被放到 cookie 以外的地方（URL、请求体、非 HttpOnly 的 cookie），或者 cookie 的名字、寿命不对 | 防 | cookie 由 Forge 决定：名字 `[__Host-]<产品前缀>-pending-sign-in-<id>`，值是 token，`HttpOnly`、`SameSite=Lax`、`Path=/`、`Secure`，`Max-Age` = `PENDING_SIGN_IN_LIFETIME`。token 只存在于 `CookieIntent` 里（`Debug` 会隐藏），产品只能经 `CookieTransport::render` 渲染。读取时只看请求原样 `Cookie` 头里这种 cookie 的最新 8 个，从新到旧。是否经纯 HTTP 访问由部署方选择；按请求经纯 HTTP 访问时，cookie 不能带 `__Host-` 前缀、不带 Secure，失去这层保证 | `a_pending_sign_in_completes_once`（渲染真实的待定登录 cookie）、`the_newest_pending_cookie_is_checked_first`、`only_a_suffix_forge_could_write_is_read`、`plain_http_cookies_have_neither` |
| O73 | 攻击者通过请求头（Host、X-Forwarded-*）让别人收到的邮件链接指向攻击者选择的站点（包括配置里的 http 站点） | 防 | 链接只用配置里的站点；请求的站点由 middleware 按可信代理解析一次（转发头只认可信代理），不在配置里就退回第一个；站点在请求时固定，随邮件一起走 | `the_request_origin_resolves_alike`（middleware：伪造的 Host、不可信的转发头、scheme 切换）、`the_request_origin_trusts_forwarded_fields_only_from_a_trusted_peer`、`the_listeners_scheme_names_the_origin_alike`（监听器的 scheme，absolute-form 的 `http://` URI 改不了它）、`for_request_picks_the_named_origin_else_the_first`、`every_link_points_at_the_origin_its_request_named`、`a_queued_link_keeps_its_origin_across_a_policy_change` |

### 4. 数据库只读泄漏（A5）

只承诺"拿到库也拿不到能用的凭据"（哈希、keyed、密封），不承诺"拿到库也看不出谁注册过"（47，2026-12-09）。库和 JWT key 一起泄漏，等同于整台机器失守，会话全部失效，不在防护范围内（A6）。

| 数据 | 拿到之后 |
|---|---|
| 密码 | argon2，只能离线爆破 |
| 验证链接 | token 表里只存 keyed hash，没有 key 就无法从表里枚举出可用的链接。但寄出链接的那封邮件在 mail outbox 的 `payload_json` 里带着完整链接（明文），直到这封邮件发出为止：发出、最终失败或被取代时 payload 清空。正常只有几秒，SMTP 故障期间（邮件在重试）会更久（#749） |
| TOTP secret | 用 master key 密封，没有 key 打不开 |
| 恢复码 | 加固定前缀后做无 key 的 SHA-256，原码有 80 bit 熵，无法反推（`mfa/recovery.rs:15-39, 92-104`） |
| bearer token、待完成登录的 token | 只存 sha256（`sessions/bearer.rs:49`、`sessions/pending.rs:88`） |
| 浏览器会话 | refresh jti **明文**存储（`accounts/entity/session.rs:39-48`）。但单靠表伪造不了：要签出 access 或 refresh token，必须有 JWT 签名密钥（`tokens/jwt.rs:118`，由产品传入，不从 master key 派生）。**真正的边界是 JWT key**，它在产品的 config.toml 里，不在库里 |
| external_auth 登录流程 | `pkce_verifier`、`nonce` 明文存储（`external_auth/store/entity/login_flow.rs:23-26`），只在流程有效期内有用，而且还得另外截获 authorization code；state 和浏览器绑定只存哈希 |
| 邮箱、用户名、外部身份的邮箱快照、待验证邮箱 | 明文：属于隐私泄漏，不能拿来登录 |
| 审计行 | 只追加，按审计日志自己的保留期保存：从未激活的账号被删除后，它的审计行（注册时寄信、通知等）仍然留着，直到保留期结束。产品组装 `flow_audit` 时用账号 id 指代账号，非必要不把明文邮箱写进 details |
| Ygg 签名私钥 | 目前是明文，Ygg #102 改成密封存储 |

### 5. 审查规则

1. 发现先对表：对应到 §3 里"防"的行，在本 PR 修；对应到"接受"或"不防"的行，不修，除非它说明那一行的前提已经不成立。
2. **耗时差异的容忍粒度**（47，2026-12-09）：差异只有"一次小写入"那么大（如 O6r），接受；达到"一次哈希、一次网络往返、一轮清理"这个量级，才算漏洞。
3. 表里没有的新探测途径，在发现里标"新途径"，先开 issue，不默认在当前 PR 修。加行、把"接受"改成"防"，由 47 拍板。
4. 新机制的 PR 正文要写明它新增或改变了表里哪几行。改了机制，同时更新本节对应的行。

## 决策日志

每个决策记一条 `DEBUG` 事件，字段都来自类型的 `as_str()`，从不记录标识符、密码、来源 IP、JTI、session id、验证码、链接 secret 或主体：

| 事件 | 字段 |
| --- | --- |
| `credential verified`（`CredentialVerifier::verify`） | `outcome`（`accepted`、`rejected`、`backoff`、`error`）、`reason`（`CredentialRejectionReason::as_str`）、`needs_rehash`、`retry_after_ms`、`error_kind`（`lookup`、`password_work`） |
| `session issued`（`Sessions::issue_in`） | `restriction` |
| `session refreshed`（`Sessions::refresh`） | `decision`（`rotated`、`grace`） |
| `session refresh refused`（`Sessions::refresh`） | `refusal`（`RefreshRefusal::as_str`）；重用（`reused`）另有一条 WARN |
| `ended sessions deleted`（`Sessions::delete_expired`） | `table`、`deleted`、`limit` |
| `verification token issued` / `verification token checked` | `purpose`、`token_kind`（`link`、`code`）、`verdict`（`CodeVerdict::as_str`） |
| `verification allowance decided` | `purpose`、`decision`（`AllowanceDecision::as_str`：`taken`、`used_up`）、用完时 `retry_after_ms` |
| `verification allowance cleared` | `purpose`、`cleared`（删掉的名额行数） |
| `second factor checked`（`confirm_totp_in`，以及 `second_factor_in` 里的 TOTP 和恢复码检查） | `operation`、`account_id`、`outcome`（`SecondFactorOutcome::as_str`）、限流时 `retry_after_ms` |
| `expired verification rows deleted` | `table`、`deleted`、`limit` |
| `login identifier and source entered failure backoff` | `failures`、`backoff_ms` |

登录退避唯一保留的 `WARN` 是"时钟早于 Unix epoch"（只记一次）；存储的密码 hash 无法验证时记 `WARN`（数据完整性问题，客户端只会看到普通拒绝）。`ClientContext` 与 `VerifiedCredential` 的 `Debug` 不显示 IP、user agent、产品账号和登录标识符。

## 测试要求

- JWT 的必需字段、类型、空/超长/非法 ID、错 key/算法/用途/issuer/audience、未来/过期/nbf/时间溢出、畸形/超大 token、密钥长度和 redaction。
- JWT/refresh 测试在 Forge HMAC 上执行，三种运行时算法验证固定签发向量（与之前 `jsonwebtoken` 签发的字节一致）、旧 token 互验、最小 key 长度和跨算法/算法族拒绝；受保护头必须恰好是 Forge 签发的 `typ`、`alg`，claims 只接受 Forge 签发的字段，header 和 payload 都必须是 JSON 对象，签名在读取任何 claim 之前校验。
- 固定向量覆盖三种算法的旧 access/refresh token 和 RFC 7515 A.1，独立消费端检查 JWT 和非 JWT 组合的依赖边界。
- 会话（`tests/accounts/sessions.rs`，SQLite、PostgreSQL、MySQL）：domain 或 key 不一致的签发器和验证器在启动时被拒；会话在 refresh 到期、版本推进（同时吊销行）或账号被禁用之前有效；refresh 轮换，被换掉的 token 在宽限窗口末尾仍拿到同一对，晚一秒只吊销这个会话、同账号的其他会话不受影响，时钟落后于轮换时也拿到同一对；吊销一台、其他、这台各自只结束那些行；清理只删已结束的行，清理读出候选之后被另一实例刷新的会话（清理时钟走快）留下，`ON DELETE CASCADE` 的附加信息随会话删除，不是 `CASCADE` 的外键让会话 store 拒绝启动并写出表和约束。只在 PostgreSQL 和 MySQL 上跑：同一 token 的两次并发 refresh 拿到同一对、不吊销；清理和版本推进互不等待；清理批次持有事务时，别的账号的 refresh 和新登录不等它（短锁等待）。
- 本地密码验证入口：每种拒绝的公开形态相同、输入上限含边界、已知/未知账号各排队恰好一个哈希许可（含不可用的存储 hash：空、bcrypt、过长、超出上限）、被退避的尝试不做事也不记录、并发失败精确计数（阈值 −1 与阈值）、突发中排队的尝试在退避后拿不到结果、dummy 跟随运行时策略、无法解析的标识符不碰任何桶、恰好在退避截止时刻的成功清空桶、旧参数 hash 的耗时差异（已接受风险）、过时 hash 接受后要求重新哈希、错误 `Display` 不含来源消息。
- 登录失败退避（memory 与真实 Redis 跑同一套场景，注入时钟、无 sleep）：无失败放行且 `check` 只读一次、单次调用的读写次数、阈值边界与每级精确延迟、上限前后（cap−1/cap/cap+1）、截止时间前一秒/恰好/后一秒、`retry_after` 不为 0 且被限制在最大延迟内、被拦截尝试不计数、计数窗口 1 到 2 个 epoch 的四个边界与两个窗口后重置、窗口在退避中途结束、成功只重置本来源且清除全部 key、来源/标识符隔离、IPv6 /64 与 IPv4-mapped、标识符规范化、2 到 24 个并发失败全部精确计数、成功与失败并发后状态一致、较晚的截止时间写入不丢计数、取消的失败仍计数、多实例共享、跨 epoch 时钟偏差、持续失败跨三个窗口保持上限、自定义策略、最长合法时长、时钟回拨与早于 epoch（不读写缓存）、disabled/no-op 缓存、外来值。单元测试覆盖延迟公式的全范围属性循环与策略校验的全部边界。可信代理解析的伪造头测试归 `aster_forge_middleware::client_ip`。
- 锁序见证（`tests/txn.rs`，SQLite，账号由 `AccountStore` 锁住）：`AuthConnection` 上的事务在 `Ok` 时提交回调写入的内容，在 `Err` 时回滚并原样返回错误，语句失败时整个回调回滚，各阶段都带着锁住的账号；compile-fail 文档测试覆盖构造见证、往回走、产品自己声明持有账号、复制、借出事务开 savepoint、拿原始事务、读私有字段和把见证带出回调。
- 账号表（`tests/accounts.rs`，会话在 `tests/sessions.rs`；SQLite、PostgreSQL、MySQL 跑同一套，手动时钟）：set 让 store 就绪，不 extend 时 connect 精确列出表和 domain 且不建表；用户名和地址只差大小写或尾部空格是不同的行，查找只找到完全相同的值；store 从不写入的值（状态、地址状态、没有证明时间的 `proven`、有证明时间的其他状态、公开 id、负的会话版本）对读和锁都是 `CorruptRow` 并指出列，其他账号不受影响；新账号带锁返回、字段与提交的一致、时间是插入后读的时钟；被占的用户名（大小写不同也算）和地址是结果、不写入，两者都占时报告用户名；被拒的创建之后事务仍可执行语句并提交；8 个独立连接并发注册同一用户名、或不同用户名同一地址，都恰好一个成功；比序列靠前的显式 id 不会让注册报成名字或地址被占（PostgreSQL 上先是可重试的 `GeneratedKeyTaken`，再试成功）；锁只找存活账号，返回锁下的行和锁后的时钟；第一因子在版本推进、等待激活或认领、禁用之后被拒，`unchecked` 和 `proven` 可以登录；会话的 `Recent` 在 600 秒（两个方向）内成立、601 秒不成立，`Any` 不看时间，禁用和退出所有设备之后要求重新登录；`live` 给出的 `recent_until` 在同样的边界上和锁的判断一致（窗口内和边界上是 `登录时间 + 600 秒`，601 秒是 `None`）；三种证明按 restriction 的矩阵接受或拒绝，refresh token、别的账号的 token、已结束会话的 token 和已禁用账号都被拒；受限会话只能用自己的证明加锁；刷新一小时后的 token 仍按登录时间判断 `Recent`；密码经过 `CredentialVerifier` 按用户名或地址通过并签发会话，已删除账号视为不存在；推进会话版本在后续阶段也可以，回滚时不变，版本用尽时拒绝且不写入；放行后的换 hash（`LoginStore::replace_hash`）只替换登录时读到的那个 hash，过时的登录、没有密码和已删除的账号都不写；放行规则（`LoginStore::refusal`）就是加锁登录的规则：正常账号放行，access review 待完成的是 `AccessReviewInProgress`；已删除账号对每个查找、锁和 rehash 都不存在，只有 `any_ever_in` 算它，用户名仍被占、地址可以给新账号。只在 PostgreSQL 和 MySQL 上跑（锁等待视图确认在等）：`lock_session` 在等锁之后读时钟判断 `Recent`；等锁期间提交的禁用或版本推进决定结果；换 hash 等改密码的事务提交后什么都不写。迁移测试覆盖名称、标识符长度和三种后端的 schema 与 entity 一致。
- 第二因子（`tests/mfa.rs`，SQLite、PostgreSQL、MySQL 跑同一套，注入时钟、无 sleep）：MFA set 让 store 就绪；不 extend 时 connect 精确列出两张表和 domain，且不建表；auth 与 MFA 两个 domain 一起 extend 时各自以自己的前缀记录、重复运行无变化，去掉任何一个都以 `UnknownHistory` 精确列出该 domain 的条目；TOTP 前后一步接受、两步拒绝，同一步和更早的步重放拒绝，两步同码时记较晚一步、窗口后移后同一串数字被拒，导入时带入产品已用的最大步、导入前已接受的码导入后被拒，确认码不能在登录时重放；注册在 299 秒可确认、300 秒与 301 秒过期；重新注册在确认前保留旧 secret；信封绑定账号与槽位；密钥轮换时重新封装；同一个码 8 个各自独立连接上的并发事务恰好一个通过（PostgreSQL 和 MySQL 上其余都是 `Rejected`，这里能抓住无锁的先读后写；SQLite 上连接真实竞争，但单写锁本身已串行化写入，失败者只会是 `Rejected` 或 busy）；采用 AsterDrive v1 fixture 解密出的 secret；标签与数量边界不写入任何东西；恢复码只能用一次、只属于自己的账号、整组替换、数量 1 到 32、8 个独立连接并发恰好一个成功；回滚的事务不消耗码（预算尝试仍计数）；删除只影响该账号；预算耗尽时返回 `Limited`，回填后同一个码仍然可用，scope 彼此隔离，删掉两张表后被限的尝试仍然照常回答（证明不查询）；bucket 表满返回 `Budget(CapacityExhausted)`。单元测试覆盖 RFC 6238 向量、窗口在步边界的逐秒变化、epoch 前后、输入形态表、错误 secret、secret 长度、URI 与 AsterDrive 一致、最长标签下 URI 不重新分配、恢复码生成与规范化、哈希固定值和脱敏；迁移测试覆盖名称、标识符长度和三种后端的 schema 与 entity 一致。
- 一次性验证 token（`src/verification/store/tests.rs`，store 是 crate 私有的，所以是单元测试；SQLite、PostgreSQL、MySQL 跑同一套，手动时钟）：set 让 store 就绪、重复运行无变化，不 extend 时 connect 精确列出表和 domain 且不建表；任何列里都没有链接 secret，验证码存的不是它的普通 SHA-256；链接和验证码只能用一次；再次签发立即让旧链接和旧码失效（按链接 secret 或存储的 `token_hash` 区分签发），签发前找到的链接不会消费新签发，链接与验证码互相覆盖；消费后可以再签发；用途和主体绑定（别的主体或用途的尝试不扣本主体的次数）；账号主体在别的账号或匿名事务里被拒，验证码的两个入口在别的账号的事务里也被拒（`AccountNotHeld`）；`flow:` 主体可以匿名签发和消费链接，验证码只发给账号主体；`expires_at - 1` 有效、`expires_at` 失效，找到时有效、消费时已过期也拒绝；封顶生效、封顶已过时拒绝且回滚；`max - 1` 次错后正确码通过，`max` 次错后拒绝，格式不对也扣次数，回滚还原次数；8 个独立连接并发消费同一链接、同一验证码恰好一个成功且没有失败者，8 个并发签发全部完成、只剩一个有效链接；等锁的签发读到等待之后的时钟（D1，只在 PostgreSQL 和 MySQL 上跑，用锁等待视图确认确实在等；SQLite 的写事务以 IMMEDIATE 开始，结构上没有行锁等待）；暂停点强制的交错（PostgreSQL 和 MySQL 上用锁等待视图确认对方在等锁）：持锁的消费者让重新签发等待并消费自己找到的那次、持锁的重新签发让等待的消费者什么都不消费；撤销、删账号与 `delete_expired` 的上限（跨批），以及暂停点 `verification_cleanup.expired_selected` 强制的交错：select 之后由时钟落后的实例重新签发，新签发不被删除；删表后的错误 `Display` 不带驱动文本。待确认 token 的种类、剩余次数和目标直接读行断言。验证码部分（只用一次、不存普通 SHA-256、与链接互相覆盖、次数、并发消费、持有检查）只在 `mfa` 下编译和运行（`mfa`、`containers` 两个测试集），`accounts`、`external` 下只跑链接部分。单元测试覆盖主体编码表、`LinkSecret` 解析（42/43/44 字符、填充、空白、标准 base64 字符、非规范尾位）、验证码输入、目标与绑定的 319/320/321 字节和 NUL、策略边界、HMAC 等价与绑定、派生 key 的固定向量、过期计算和错误文本。
- 发送额度（`tests/cooldown.rs`，SQLite、PostgreSQL、MySQL 跑同一套，手动时钟）：每小时 3 次的窗口放行 3 次、第 4 次等到最早的名额空闲（恰好一小时）；每分钟 1 次加每小时 4 次时两个窗口都要有空闲名额，任何一个拒绝都不挪动另一个的名额；两个主体里一个用完时另一个的名额不动；周期相同的窗口跨 `Allowance` 共用名额；调低、调高 `count`；`clear_in` 只清这个用途和这些主体，账号或 pair 主体要求持有账号；pair 限制同一请求方对同一地址，别的地址、别的请求方各自独立；`delete_expired` 删空闲占位行和周期已过的名额，只留还被占着的；只锁住最后一个名额时，读时钟在最后一个锁之后（PostgreSQL 和 MySQL）。普通冷却部分：set 让 store 就绪且声明两张表、重复运行保留数据，不 extend 时 connect 精确列出表和 domain 且不建表；`t0 + 1`、`t0 + period - 1`（剩 1 秒）拒绝，`t0 + period` 重新开始，拒绝不延长；周期改了就是另一个窗口（旧窗口的名额照样计数直到到期）；回滚不留冷却；用途、地址、账号和 flow 互相独立；匿名事务里按地址冷却，不同写法的同一地址共用一个冷却，表里没有地址字节、也不是无 key 的 SHA-256；账号主体在别的账号或匿名事务里返回 `AccountNotHeld` 且不写入；多主体全有或全无（返回最长等待，拒绝只留下已结束的占位行）、重复主体、空列表；时钟早于 epoch、冷却结束恰好在最后可存的一秒与超出一秒；8 个独立连接并发开始同一冷却恰好一个 `Started`、其余 `CoolingDown` 且没有失败者；暂停点强制的交错：顺序相反的两组主体排队而不是死锁（PostgreSQL 和 MySQL 上用锁等待视图确认对方在等锁）；同一事务里分两次调用时，按同一顺序的两个事务排队，按相反顺序的两个事务在 PostgreSQL 和 MySQL 上恰好一个以可重试的死锁中止、另一个完成；等锁的冷却读到等待之后的时钟（D1，只在 PostgreSQL 和 MySQL 上跑）；`delete_expired` 的上限（跨批）；删表后的错误 `Display` 不带驱动文本。单元测试覆盖主体编码表、派生 key 下 digest 的固定向量（Rust 之外交叉核对）、周期边界与 serde、错误文本。去掉排序、先读时钟、拒绝时延长、非全有或全无、去掉持有账号检查、`>=` 边界和去掉封顶这几处变异都会让这套测试失败。
- Drive 的真实 router + SQLite 回归、CAS/audit 触发器与延迟外键 commit 故障注入、缓存删除失败和旧缓存回填；PG/MySQL 接入使用产品测试的 `ASTER_TEST_DATABASE_BACKEND`。SQLite 专用故障注入只在 SQLite 执行，其余适用用例验证三种后端。

```bash
python3 scripts/ci/crate-test-plan.py --run aster_forge_auth password accounts mfa external server-external-invitations server-mfa-invitations
python3 scripts/ci/crate-test-plan.py --run aster_forge_auth containers login-backoff-redis   # 需要 Docker
cargo clippy -p aster_forge_auth --all-targets --all-features -- -D warnings
bash scripts/test-auth-features.sh
```

CI 按 `Cargo.toml` 的测试集（RFC 0002）在 Rust 1.95.0 上执行，每个测试集对应产品选择的一种 feature 组合（#692）：`password`（Linux/macOS/Windows，tests、doctests、Clippy、rustdoc）；`accounts` + `migrations` + `test-support`（Linux/macOS/Windows，账号、会话、锁序见证和登录退避的 tests、example、doctests、Clippy、rustdoc）；`mfa` + `invitations` + `migrations` + `test-support`（Linux/macOS/Windows，MFA、冷却、决策事件、账号导入和账号流程，verification store 的单元测试连同验证码部分在 `lib` 里）；`external` + `invitations` + `migrations` + `test-support`（AsterYggdrasil 的组合：外部登录 kernel 和不带第二因子的账号流程，含邀请流程，#828）；`server-external-invitations`（`external` + `invitations`）和 `server-mfa-invitations`（`mfa` + `invitations` + `external`）是两个产品服务端构建的组合，不带迁移和测试支持，只做 Clippy 和 rustdoc；`login-backoff-redis` 在 Redis 上跑登录退避；`containers` 在 PostgreSQL 和 MySQL 上跑账号、会话、MFA、verification（`lib`）、冷却、账号导入、账号流程和外部登录；`runtime-isolation` 检查 `accounts` 单独和带 `mfa` 时不编译迁移 crate；`feature-consumers` 用隔离的 consumer 分别构建 `password` 和 `accounts` 并检查依赖树；隐式的 `feature-tests` 单独测试每个 feature。docs.rs 构建 `[package.metadata.docs.rs]` 列出的 `accounts` + `mfa` + `external` + `invitations` + `migrations`，CI 用 `scripts/ci/docs-rs-rustdoc.py` 以同样的 feature 编译 rustdoc。

## 参考项目

| 原模块 | Forge 机制 | 产品保留责任 | 行为测试 |
| --- | --- | --- | --- |
| Drive JWT encode/decode | `SessionTokens`（签发）/ `JwtVerifier` / typed claims | key 配置、TTL、`AccountPublicId` 与内部账号 id 的解析、restriction 及实时授权 | namespace/type/时间/旧格式拒绝、登录及受限登录 |
| Drive/Ygg `auth_sessions` 与 refresh 流程 | `sessions::Sessions`（签发、`live`、refresh、吊销、设备列表、清理）和 `browser::BrowserSessions`（cookie、CSRF、来源校验、`no-store`、登出，#734） | 每个会话的附加信息表（按 `sid`）、HTTP 错误与指标 | 宽限窗口两侧、并发 refresh 同一对、只吊销这一族、清理与版本推进不互等 |
| Yggdrasil `services::auth::login_backoff`、Drive `webdav/auth/rate_limit.rs` 的账号失败退避 | `LoginBackoff` / `LoginBackoffKey` / `LoginBackoffPolicy`（WebDAV 账号用 `ExactIdentifier`，#379） | 入口与顺序（验证码、令牌桶之后）、什么算失败、429 渲染（来源由 Forge 的客户端地址中间件解析，`ClientAddress`，#735）、`rate_limit.enabled` 开关、key 命名空间 | 单来源不能锁死其他来源、/64 归组、伪造转发头不改变桶、既有 #96 行为 |
| Drive Cookie 与 session 管理 | JWT 的 sid/version/restriction 契约；会话 cookie、CSRF 与来源校验、`no-store`、登出（`browser::BrowserSessions`，#734） | cookie 名前缀、把 Forge 的 cookie intent 写进响应、会话列表与撤销的路由、access 撤销策略 | router、单会话窗口、账号级撤销；cookie 属性和 CSRF 见 `tests/sessions/browser.rs` |

AsterDrive 的 `services/auth/local/tokens` 保存产品 policy/claims projection，`refresh` 实现事务 port，`db/repository` 保存 SQL 和实体；原始全局 JTI 锁、测试 hook 和重复 refresh 流程已经移除。Drive 旧 JWT 不兼容，升级后用户重新登录；Cookie、DTO 和 HTTP transport 不变，签发与刷新都读取同一份当前产品 TTL。

Drive 账号 generation 使用同事务的原子递增，改密、账号级撤销、MFA 重置、管理员状态修改和 reuse 不再覆盖并发版本。负值或 `i64::MAX` 视为不可继续递增，返回基础设施失败并回滚，不能饱和后仍宣称旧 access 已撤销。持久化的亚秒级 `last_seen_at` 不因秒级 JWT 时间倒退；缺失 UA/IP 保留历史字段，但 replay 决策只使用本次请求证据。

AsterGate 后续同样以 `AccountPublicId` 为 subject，使用独立 issuer/audience/key，保留自己的实体、即时撤销、system permissions、step-up 和 audit；不能照搬 Drive 的 access 到期窗口。

`password` 在 alpha.2 feature 拆分中仅启用 `aster_forge_crypto/password`，不再隐式编译 SHA-256/HMAC/secret-envelope；HMAC 只由 `accounts` 通过 `aster_forge_crypto/hmac` 引入。
