---
title: "aster_forge_auth_account"
---

> API 参考：[docs.rs/aster_forge_auth_account](https://docs.rs/aster_forge_auth_account)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

账号流程内核（#153、#148）：把 Forge 的认证原语组合成两个产品共用的账号流程。

## 用途与所有权边界

分层：

| 层 | crate | 内容 |
| --- | --- | --- |
| 原语 | `aster_forge_auth` | 登录退避、`CredentialVerifier`、MFA；不依赖 SeaORM |
| 存储原语 | `aster_forge_db`（`verification`） | 一次性验证 token 与冷却（`VerificationStore`） |
| 流程内核 | `aster_forge_auth_account`（本 crate） | 激活、密码重置、邮箱变更、邮件验证码；external sign-in 账号流程 |
| 提供商驱动 | `aster_forge_external_auth` | OIDC / OAuth2 / GitHub / Google / Microsoft / QQ 驱动，不含账号逻辑 |

本 crate 负责顺序、统一响应、延后执行、冷却、token 处理和邮箱归属规则。产品通过 `AccountPorts` 提供账号与邮件，保留路由、Cookie、模板与品牌、账号实体与状态策略、会话、审计事件，以及启用哪些流程。

## 适用场景

- 注册激活（注册事务内 `send_activation`，匿名重发 `request_activation`，`confirm_activation`）。
- 密码重置（匿名 `request_password_reset`，`confirm_password_reset`）。
- 邮箱变更（本人 `request_email_change` / `resend_email_change` / `cancel_email_change` / `pending_email_change`，按链接 `confirm_email_change`）。
- 邮件登录验证码（匿名 `request_email_code`，`verify_email_code`；验证码按地址签发，校验对任何地址做相同的账号查找与验证码读写）。

## External sign-in（#148）

`ExternalAccountFlows` 是 provider 驱动之上的账号流程内核。provider I/O（授权 URL、code 交换、profile）由产品通过 `aster_forge_external_auth` 的驱动完成，内核消费驱动类型（`ExternalAuthAuthorizationStart`、`ExternalAuthCallback`、`ExternalAuthProfile`），自身不做 HTTP，因而可确定性测试。流程与身份表由 `aster_forge_db_migration` 的 `external-auth-flows` 交付（Forge 自己的 migration：`aster_forge_external_auth_login_flows`、`aster_forge_external_auth_pending_flows`、`aster_forge_external_auth_identities`）。

```rust
// 开始：驱动生成 state/nonce/PKCE，内核记录一次性、绑定浏览器的流程。
let start = driver.start_authorization(&provider_config, &redirect_uri).await?;
let started = flows.start_login(&policy, start, &redirect_uri, return_path).await??;
set_cookie(binding_cookie(&started.state), started.browser_secret.expose(), started.max_age);
redirect(started.authorization_url)

// 回调：先原子消费流程（错浏览器/过期/重放为 None），再交换 code，再在当前策略下解析。
let Some(callback) = flows.begin_callback(&query.state, &cookie).await? else { return invalid() };
let profile = driver.exchange_callback(&provider_config, callback.driver_callback(code)).await?;
match flows.finish_callback(&current_policy, callback, &profile).await? {
    ExternalSignIn::SignedIn { account, .. } | ExternalSignIn::Provisioned { account, .. } =>
        /* 产品状态检查 + MFA + 会话 */,
    ExternalSignIn::LinkPending { account, pending, .. } => /* 该账号完整认证（含 MFA）后，
        在建会话的事务里 flows.complete_pending_link(txn, &policy, &pending, &cookie, &account) */,
    ExternalSignIn::VerificationRequired { flow_token, .. } => /* 邮箱验证或密码绑定 */,
    ExternalSignIn::Rejected(reason) => /* 一种错误页 */,
}
```

**解析规则**（`ExternalProviderPolicy` 每一步由产品从当前 provider 配置读出；各开关是枚举：`status: ProviderStatus`、`provisioning: AccountProvisioning`、`verified_email_linking: VerifiedEmailLinking`、`email_requirement: EmailRequirement`、`allowed_domains: AllowedDomains`）：

1. 已链接的身份直接登录其账号（`SignedIn`）。
2. provider 验证过、且被某账号**确认**的地址：`VerifiedEmailLinking::OfferLink` 时得到 `LinkPending`，只有在该账号的完整认证（含 MFA）里调用 `complete_pending_link` 才会链接；否则走邮箱验证或密码绑定。
3. provider 验证过、无人拥有的地址：`AccountProvisioning` 三态，每一步都按当前策略判断：`Automatic` 时回调即由产品 `provision_account` 创建账号并链接（`Provisioned`）；`AfterMailVerification` 只在内核按邮件验证过地址之后开户；`Never` 从不开户（邮件验证后得到 `ProvisioningDisabled`，只能用密码链接到已有账号）。地址已被未确认的账号占用时内核先在加锁行上发现它，不开户：回调转为待处理流程，邮件验证后得到 `AddressPendingConfirmation`；产品拒绝开户时回调转为待处理流程，邮件验证后为 `RegistrationClosed`。
4. 已链接的身份只能经由链接时的 provider 登录：同一 issuer 的另一个 provider 得到 `IdentityProviderMismatch`，停用一个 provider 也就停用了它的身份。
5. 其他情况（无地址、未验证、不开户）：`VerificationRequired`，返回一次性 flow token。

内核从不仅凭邮件链接链接已有账号：验证到别人已确认的地址只得到 `LinkPending`。**证据规则**只有一条，回调与待处理流程的每一步都用它：`EmailRequirement::ProviderVerified` 时 provider 必须给出已验证地址（`EmailRequired`）；`AllowedDomains` 有限制时该地址必须在列表内（`DomainNotAllowed`）。邮件链接和密码都不算 provider 证据。

**子流程**：

- `request_email_verification(policy, flow_token, browser, &NormalizedEmail)`：只依赖流程本身，不查任何账号，所以对通过地址策略的地址，响应不因账号是否存在而变化；启用域名限制时，不在列表内的地址返回 `DomainNotAllowed`。流程在发送事务里加锁复查，期间已完成或过期的流程既不发信也不占冷却。按地址冷却（`try_start_cooldown`，跨流程共享），冷却中静默不发。链接用 `VerificationStore`（purpose `external.email_verification`，subject 为流程 hash，target 为地址）。
- `confirm_email_verification(policy, secret, browser)`：地址只取自链接记录；被确认拥有 → `LinkPending`；无人拥有 → 按 `AccountProvisioning` 开户并链接（`Provisioned`），否则 `ProvisioningDisabled` / `AddressPendingConfirmation` / `RegistrationClosed` 且回滚（链接仍可用）。
- `link_with_password(policy, flow_token, browser, attempt)`：经由与本地登录相同的 `CredentialVerifier`（退避、一次哈希、未知账号 dummy），接受只是第一因素，得到 `LinkPending`。
- `complete_pending_link(txn, policy, pending, browser, account)`：在产品完成完整认证的事务里，先锁账号行、再锁流程行（与产品登录事务已持有账号行的顺序一致），重查浏览器、provider、账号活跃、身份未链接到别处；以已确认邮箱为依据的链接还要求该地址仍为账号已确认地址且域名允许（密码链接不看本地邮箱），然后消费流程并链接。整个过程在 `txn` 的 savepoint 里：拒绝（`Ok(Err(_))`）只回滚 savepoint，产品事务保持原样、可以照常提交。身份表主键保证一个身份至多链接一个账号。
- 完成结果为 `LinkedIdentity::Created(IdentityHash)` 或 `AlreadyLinked(IdentityHash)`。
- `linked_identities` / `unlink_identity(account, &IdentityHash)` / `unlink_all`（账号删除事务内）、`delete_expired`（周期清理；验证链接与冷却由 `VerificationStore::delete_expired` 清理）。

**浏览器绑定**：`start_login` 返回 256 位 binding secret，产品放进 `HttpOnly` Cookie，有效期用 `start_login` 返回的 `LoginStarted::max_age`，不要写死：它等于登录流程 TTL 加待处理流程 TTL（默认 5 + 30 = 35 分钟），覆盖登录快结束时才产生的待处理流程；服务端登录流程本身仍在 5 分钟后过期；回调、邮箱验证、密码绑定、确认与完成链接都要求同一浏览器出示它。只存哈希。

**pending link 绑定账号**：`LinkPending` 只能由被提供的那个账号完成（`LinkAccountMismatch`），账号记录在待处理流程里。产品跨请求（例如 MFA 挑战期间）保存 `PendingLink::id()`，之后用 `PendingLink::parse` 恢复（只接受 64 位小写十六进制）；id 不是秘密，完成仍需浏览器绑定和该账号。所有确认与完成在取得行锁后重新取时间判断过期；已链接身份的登录记录以「身份仍链接到刚读出的账号」为条件，期间被解绑或改绑时不会让旧账号登录。

**端口**：`ExternalAccountPorts: AccountPorts` 增加 `provision_account`（在流程事务里开户，`None` 表示拒绝）与 `find_credentials(db, &LoginIdentifier)`（密码绑定；按规范键做字节精确查找，与本地登录同一个查找；`CredentialRecord::login` 返回匹配到的存储值，verifier 按字节比较）。`AllowedDomains::only` 拒绝带前导 `@` 的项，Unicode 与 punycode 域名按 IDNA ASCII 形式比较。`ProvisionRequest::username` 是内核按 `CredentialVerifier` 的 `UsernamePolicy` 从 provider 首选用户名、其次邮箱本地部分推导出的候选（都不合规时为 `None`）；被占用时产品用 `UsernamePolicy::with_suffix` 生成下一个候选。产品不再复制用户名长度规则。

**产品保留**：provider 配置与密钥加密、HTTP 路由与 Cookie、回调路由形态、账号实体与开户规则（用户名、初始状态）、MFA、会话、邮件模板、管理界面、审计。按身份/IP 的流程创建频率由产品的 IP 限流负责。

## Cargo features 与接入

```toml
aster_forge_auth_account = { git = "https://github.com/AsterCommunity/AsterForge" }
# RustCrypto JWT 后端：
# aster_forge_auth_account = { git = "...", default-features = false, features = ["rust-crypto"] }
```

`aws-lc-rs`（默认）与 `rust-crypto` 转发给 `aster_forge_auth`，必须恰好选一个。数据库 TLS 后端由产品在 `aster_forge_db` 上选择。表由 `aster_forge_db_migration` 交付：启用它的 `verification`（联系人验证与恢复）和 `external-auth-flows`（external sign-in）feature，启动时调用 `run_product_migrations`（先运行 Forge 自己的 migration，再运行产品的）。旧的产品表用 `legacy::LegacyIdentityImport`（外部身份）和 `legacy::LegacyDiscard`（流程与 token）迁移。

## 最小接入示例

```rust
use aster_forge_auth_account::{AccountFlowPolicy, AccountFlows};

use aster_forge_auth_account::NormalizedEmail;

// 时长都是 `Lifetime`（1 秒到 30 天，构造时校验），策略因此总是合法，构造不会失败。
// 两个内核共用一个 VerificationStore；验证码的 HMAC 密钥默认由主密钥派生。
// 启动顺序：migration（run_product_migrations）→ 构造 store（构造时检查 schema）→ 组装内核 → 服务。
let store = VerificationStore::connect(&writer_db, CodeHashKey::derive(&master_key)).await?;
let flows = AccountFlows::new(writer_db.clone(), ProductAccounts::new(..), password_hash_runtime,
    store.clone(), AccountFlowPolicy::default());
// external sign-in 另需 ExternalAuthFlowStore::connect(&writer_db).await?，传给 ExternalAccountFlows::new。

// 地址在边界解析一次；之后所有流程与端口只接受 `NormalizedEmail`。
let email = NormalizedEmail::parse(&body.email).map_err(|_| bad_request())?;
// 匿名请求：请求不等待与账号相关的工作（spawn 出的任务可能在响应发出前就开始）。
// 若必须在响应发出之后才开始，用框架的响应后钩子或作业队列。
let deferred = flows.request_password_reset(email);
tokio::spawn(async move {
    if let Err(error) = deferred.run().await { tracing::warn!(%error, "password reset work failed") }
});
return uniform_accepted();
```

## `AccountPorts` 契约

| 方法 | 产品实现 |
| --- | --- |
| `lock_account_by_email` / `lock_account` | 在流程事务里加行锁读取（`LockingSelect`），返回 `AccountSnapshot { id, email: NormalizedEmail, status: AccountStatus }`；`status` 为 `Inactive` / `EmailUnconfirmed` / `EmailConfirmed` |
| `confirmed_owner` | `users.email = ? AND email 已确认` 的账号 |
| `mark_email_verified` | 确认当前地址 |
| `change_email` | 把新地址设为已确认地址；唯一约束冲突返回 `EmailChangeApplied::AddressTaken` |
| `set_password_hash` | 替换 hash 并撤销会话 |
| `enqueue_mail` | 在同一事务里渲染并入队 `AccountMail`（outbox），回滚即不发送 |

`AccountId` 的 `Display` 是存储键（验证 subject 与外部身份的账号，≤191 字节）；写入前检查它经 `FromStr` 解析回同一个 id，解析不回或不相等时返回 `InvalidAccountId`，不写任何东西。端口错误原样放进 `FlowError::Ports` 并回滚。

## 响应规则

- **匿名请求**（激活重发、密码重置、邮件验证码）：接收已解析的 `NormalizedEmail`，直接返回 `DeferredRequest`，不碰数据库和端口；对任何格式合法的地址响应相同，请求路径的工作量与账号状态无关（测试断言零端口调用）。延后工作在一个事务里先按地址锁账号行（与注册事务、邮箱变更的顺序一致：先账号，后冷却），再按地址决定冷却（`try_start_cooldown`，subject 为 `normalize_email` 的结果，未知地址同样进入冷却，冷却从锁等待之后开始），在加锁的账号行上决定资格，冷却中、未知或不合格时什么都不发。邮件验证码绑定签发它的账号：地址转到另一个账号后，验证码不再让任何人登录。格式非法的地址在边界由 `NormalizedEmail::parse` 报 `InvalidEmail`（不泄露账号信息）。
- **本人已认证操作**（邮箱变更）：类型化结果 `EmailChangeOutcome`，冷却中为 `CoolingDown { retry_after_seconds }`（结构化 429 + `Retry-After`），开始与重发共享同一冷却（按账号 id）。
- **确认**（链接或验证码）：每种拒绝都是 `None` / `Invalid`。例外：邮箱变更确认时目标地址已被别的账号确认占用，返回 `AddressTaken`，链接不被消费，冲突解除后可重试同一链接（见归属规则）。

## 归属规则

只有已确认的 `users.email` 拥有地址；待处理的变更不预留任何东西：

- 请求变更到另一账号已确认的地址：给该地址发 `EmailAddressInUse` 通知（不发链接），撤回请求者原有的待处理变更，请求者看到同样的 `Requested`。
- 未确认的注册不拥有地址：变更链接照发，确认时由产品唯一约束裁决，冲突为 `AddressTaken`，链接不被消费。
- 确认变更时在加锁的账号行上重新检查归属并调用 `change_email`；新地址只从 token 的服务端记录读取。两个账号竞争确认同一地址、或注册与确认竞争时，后到者得到 `AddressTaken`（pause point `account_flows.email_change.before_confirm`）。

## 锁顺序与事务

链接确认先 `find_link` 取得 `FoundLink`（owner），再在事务里先锁账号行、后 `consume_link(FoundLink)` 消费同一次签发，与签发顺序一致；不经查找无法消费。邮件验证码确认不调用 `find_link`：在事务里按地址锁账号行，再按地址 `consume_code`；不匹配时扣次数并提交，匹配但账号不合格（或不是签发时的账号）时回滚，验证码不被消费。消费、账号变更、邮件入队同一事务提交；资格或归属不满足时回滚，token 不被消费。密码重置在事务外先哈希新密码。

## 错误边界

`FlowError<E>`：`Ports(E)` 原样返回，`Verification`、`Database`、`Password`（新密码哈希失败）、`ExternalStore`（外部认证表的数据库错误；缺表在启动构造 store 时就已报出）、`InvalidAccountId`（id 不能作为存储键，或存储键解析不回 id）。Forge 构造的变体不携带 secret、地址或账号 id，每个变体的 `Display` 消息固定；`Ports(E)` 原样包装产品的错误，它的 source（以及经它的 `Debug` 与错误链）里有什么由产品决定，记录整条错误链前确认产品自己的错误可以记录。拒绝是结果，不是错误：每个流程在事务里以回滚携带结果，由同一个事务执行器映射为统一响应。

## 测试要求

- 每个流程：成功、重放、错 purpose、过期边界、被取代、状态/地址变化后拒绝且不消费、并发确认恰好一个成功。
- 匿名请求：零端口调用、各种账号状态响应相同、按地址冷却的边界（结束前 1 秒/恰好结束）、未知地址同样冷却、发送失败回滚冷却。
- 邮箱变更：结构化冷却与开始/重发共享、`SameAddress` / `NotEligible` / `NothingPending`、已确认地址收通知、未确认注册不拥有、撤销、两个确认竞争与注册竞争（pause point）。
- 验证码：单次使用、地址绑定、次数上限（max−1 与 max 次失败）、过期、停用账号。
- External sign-in：开始的 provider/return path 校验；回调单次、绑定浏览器、恰好在 TTL 过期；provider 不匹配或停用；已链接身份登录；已确认地址只得到 pending link（自动链接与否、未验证地址、未确认注册）；自动开户与回退；邮箱策略与域名；邮箱验证请求对所有地址同样响应且不查账号（端口调用数相同）、跨流程按地址冷却的边界；确认已拥有地址只得 pending link、其他浏览器不消耗链接、重放拒绝、地址变更后不能完成；拒绝开户回滚；密码绑定仅为第一因素、与本地登录共享退避；完成链接对浏览器/provider/账号/身份逐项复查、只能完成一次；列出与解除链接；过期清理。

```bash
cargo test -p aster_forge_auth_account --all-targets
cargo test -p aster_forge_auth_account --no-default-features --features rust-crypto --all-targets
```

## 参考项目

- AsterDrive `src/services/auth/local/contact_verification.rs`、`shared.rs`、`mfa/login_flow.rs`（邮件验证码）。
- AsterYggdrasil `src/services/auth/local/contact_verification.rs`。
- AsterDrive `src/services/auth/external/{login,resolution,verification,password_link,links}.rs`；AsterYggdrasil `src/services/auth/external/`。

## Forge 表的所有权

产品只通过 `AccountFlows`、`ExternalAccountFlows`、`CredentialVerifier` 和 store facade 使用 Forge 表，从不构造行、查询实体或对这些表跑 SQL；需要和产品数据一起提交的写入，API 提供接收产品事务的变体。管理视图与清理用 facade 操作（`linked_identities`、`unlink_identity`、`unlink_all`、`delete_expired`、`pending_email_change`）。
