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
- `store`：本 crate 拥有的外部身份表和登录流程表（见下文），依赖 `aster_forge_auth` 的 `accounts`（同层依赖，`default-features = false`），不选数据库 TLS 后端。
- `migrations`（包含 `store`）：领域迁移集 `store::migrations()` 和旧表导入 `store::legacy`，给运行迁移的组件用。

示例：

```toml
aster_forge_external_auth = {
  git = "https://github.com/AsterCommunity/AsterForge",
  features = ["github", "google", "microsoft", "qq", "openapi", "sea-orm"]
}
```

专用 provider 被放在 feature 后面，目的是让产品按需启用，避免默认二进制带上不需要的连接器。

## 外部身份表和登录流程表（`store`、`migrations`）

本 crate 按 RFC 0001 拥有三张表，领域是 `com.astercosm.forge.external_auth`：

| 表 | 内容 | 可见性 |
| --- | --- | --- |
| `aster_forge_external_auth_identities` | 外部身份（namespace + subject）关联到哪个产品账号（`account_id`）、经由哪个 provider（`provider_id`） | `ExternalIdentityStore`：读和删除公开，关联和登录只在 crate 内 |
| `aster_forge_external_auth_login_flows` | 已开始的登录：`state` 的哈希、浏览器绑定、PKCE、nonce、回跳地址 | crate 内（登录 kernel 专用） |
| `aster_forge_external_auth_pending_flows` | 回调后还需要一步（邮件步骤、登录后关联）的身份；不指向任何账号 | crate 内（登录 kernel 专用） |

- 身份按 (namespace, subject) 唯一，也按 (provider, subject) 唯一，每个账号每个 provider 最多一个身份。三个键在 MySQL 上都按字节比较（`utf8mb4_0900_bin`），大小写和尾部空格都区分。
- provider 栅栏：身份只能经由关联它的 provider 登录。同 issuer 的第二个 provider 配置不能冒用它。
- 所有写操作都接收 `aster_forge_auth` 的 `AuthTxn` 加锁顺序见证（流程在 `Flow` 阶段，身份在 `Identity` 阶段），先锁行再读时钟。新建流程时先插入行（拿到键上的锁，等完挡住插入的锁），再读时钟写入创建与到期时间，等锁不会吃掉流程的有效期。插入之后的失败是 `AfterInsert(StampError)`（时钟读数不可存、到期时间超出 `LATEST_STORABLE` 即 9999-12-31T23:59:59.499999，或更新时间失败）：行已经写入，调用方的事务必须回滚（事务边界遇到 `Err` 会回滚）；若仍被提交，这行的时间停在 epoch，已经过期。`InvalidEntry` 和插入本身的 `Database` 错误保证什么都没写；`Clock` 只来自加锁读之后的读数，那一步什么都没写。时钟是 store 构造时从 `ForgeReady` 得到的 `Clock`（#286），只能凭锁见证读（`Locked` 行、`Inserted::stamp`），方法不接收时钟参数；读数和由它推出的到期时间都经过共享校验，存储的时间精确到微秒，与 Forge 其他表一致。
- `ExternalStores::delete_expired_flows(limit)`（产品定期调用）先删过期的登录流程并提交，再用这一批剩下的额度读待关联流程；读待关联表失败时返回错误，但已删除的登录流程不会恢复。
- 没有指向产品账号表和 provider 表的外键。产品删除账号时在同一个事务里调用 `delete_account_in`（待定流程不指向任何账号，没有要删的），删除 provider 时调用 `delete_for_provider_in`，替代原来的外键级联。被删 provider 的登录流程和待关联流程留到过期，kernel 拒绝其后的每一步。
- 产品通过 `list_for_account`（按关联时间和 id 的游标分页）、`find` 和 `unlink_in` 实现"已关联账号"页面。至少保留一种登录方式由产品自己判断。

接入：

```rust
// 身份表的 `account_id` 对账号表有 `ON DELETE RESTRICT` 外键，集合 `requires` 账号的 domain。
let forge = ForgeMigrations::new()
    .extend(aster_forge_auth::accounts::migrations())
    .extend(aster_forge_external_auth::store::migrations());
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
let identities = ExternalIdentityStore::connect(&ready, ())?;

// 删除账号：在锁住账号行的同一个 auth 事务里删除它的外部身份。
with_transaction(&AuthConnection::new(&db), async |auth| {
    let AccountLock::Held(held) = accounts.lock(auth, account).await? else { return Ok(()) };
    let identity = held.advance::<Identity>();
    identities.delete_account_in(identity.auth(), identity.account()).await?;
    delete_profile_row(&identity.auth().transaction(), account).await
})
.await?;
```

旧表迁移（产品追加一个普通迁移，排在 Forge 迁移之后）：

- 身份引用账号，所以产品的迁移先导入账号，再导入身份。顺序反了的话，PostgreSQL 和 MySQL 在插入第一条找不到账号的身份时就拒绝，迁移失败；SQLite 在产品迁移结束时检查外键，同样失败。
- `store::legacy::identities().run(manager)` 把 `external_auth_identities` 的行带 id 复制过来（`user_id` 变成 `account_id`，PostgreSQL 的序列跟着前移），然后删除旧表。目标表里已有不同的行占用了同一个唯一键时，在任何修改之前拒绝。
- `store::legacy::login_flows().discard(manager)` 和 `store::legacy::pending_flows().discard(manager)` 直接删除短期流程表，升级时进行中的登录需要重新开始。

## 外部登录内核（`flows`，K7）

`sign_in::ExternalFlows<H: ExternalHooks>`，`ExternalHooks: AccountHooks`，产品只有一份 hook 实现。`lock_provider_in(txn, provider, ProviderLock)` 在 `Provider` 阶段锁住并重读产品的 provider 行，返回 `ProviderPolicy`（开关、类型、`AccountCreation::{Immediate, AfterMailConfirmation}`、是否开放注册、域名列表、权威域名、受信任的 Microsoft 租户 `trusted_tenant: Option<MicrosoftTenantId>`）。受信任租户只来自 `provider::microsoft::trusted_tenant(&config, tenant)`：只给 Microsoft provider，租户必须是 UUID 并等于 provider 配置的单租户（`common`、`organizations`、`consumers`、别的 kind、不一致都拒绝，错误说明怎么改）；产品在保存 provider 时调用它拒绝错误的设置，建 `ProviderPolicy` 时再调用一次。回调时只有这个租户签发的 token（driver 从已验签的 token 读 `tid`，要求等于 issuer 的租户，放进 `ExternalAuthProfile::tenant()`）才让权威域名里的地址算权威。

- **开始**：`start_login(config, driver, redirect_uri, return_path) -> LoginStart`：驱动给出授权 URL，Forge 存登录流程（state 的哈希、浏览器绑定、nonce、PKCE、10 分钟），`browser_secret` 放进 `HttpOnly`、`SameSite=Lax`、`__Host-` cookie，每个登录一个 cookie 名字（固定名字时第二次开始覆盖第一次）；纯 HTTP 上不能带 `__Host-` 前缀，只用于开发。
- **回调**：`begin_callback(state, BrowserProofs) -> Option<LoginCallback>`：在发起的浏览器里（最多比对 8 个 cookie）消费一次；产品在没有事务的情况下用 `LoginCallback::exchange(code)` 和驱动交换。
- **决定**：`finish_callback(callback, profile, ctx) -> ExternalSignIn::{SignedIn { first_factor, how: Linked | Created, return_path }, SignInToLink, VerificationRequired, Rejected(ExternalRejection)}`。先在事务外按 (namespace, subject) 找身份。
  - **已关联**：锁账号 → 锁并重读 provider（关闭、地址不在域名列表里：拒绝；没有地址：照常登录，m9）→ 身份行的 provider 栅栏（经别的 provider：拒绝）、刷新快照 → 这次声明里 provider 权威、且等于锁下账号地址的地址被证明（静默证明）。已删除、停用、待激活、待认领：`AccountUnavailable`。
  - **新身份**：在 provider 锁下判断。没有地址或 provider 不担保（Microsoft、QQ 的"已核实"不算）：邮件步骤（K8）；地址已有账号（任何状态，在 provider 锁之后读）：登录再关联，什么都不关联（待认领的：`AskYourAdministrator`，K9 认领）；待定流程只记 provider 担保的地址；地址空闲：注册开放并且 `Immediate` 时建账号（provider 权威：已证明，否则已假定；没有密码；用户名从声明来，最多 5 个；产品的 `account_created_in` 写 profile），否则邮件步骤。建账号的事务再锁一次 provider 并重新判断；地址这时已被占用（`ProviderCreated::EmailTaken { owner }`，主人用共享锁读），用同一个判断重新回答；两个首次回调同时到，一个建账号，另一个回答登录再关联；身份在建账号期间被关联了，回滚并经那个关联登录。
- `SignedIn` 的 `first_factor` 是 `FirstFactor::provider(&account)`，产品接着走 `lock_first_factor` 和第二因子，和其他登录一样。
- 待定流程（登录再关联、邮件步骤）写一行（15 分钟），返回 `PendingLink`，它的值是放进 URL 的公开 id，本身不授权任何东西：每一步都同时比对发起浏览器的 cookie。

## 邮件步骤、关联页、邮箱快照（`flows`，K8）

`ExternalStores::connect(db, ready, accounts, tokens, cooldowns, mail_wakeup)`：邮件步骤的链接和额度用产品的 `VerificationTokenStore`、`CooldownStore`，提交后唤醒发信。`PendingLink::parse(value)` 读回浏览器带回来的 id。

- **请求邮件**：`request_email_verification(link, BrowserProofs, email, ctx) -> MailStepRequest::{Sent, Limited { retry_after }, StartAgain, InvalidAddress, Refused(MailStepRejection)}`。**不读账号**。一个事务里：待定流程（这个浏览器的、存活的）延长到现在 + 15 分钟，最多到回调后 60 分钟，从不缩短；身份的额度（每分钟 1 次、每天 3 次，用完 `Limited`，什么都不写）；地址的额度（同样的窗口，用完照样回答 `Sent`，不铸链接、不寄信）；一条链接（目的 `EXTERNAL_MAIL_STEP`，主体是待定流程，目标是地址并绑定流程，寿命不超过流程）；锁并重读 provider（关闭、地址不在域名列表里：拒绝，什么都不写）；`FlowMail::ExternalMailStep`（写着 provider 名字和外部账号、待定流程 id）寄到这个地址。不记审计（没有人登录）；一条 INFO 日志写 provider 和结果，从不写地址。
- **确认**：`confirm_email_verification(secret, link, BrowserProofs, ctx) -> MailStepConfirmation::{SignedIn { first_factor, return_path }, SignInToLink { return_path }, PasteInStartingWindow, Rejected(MailStepRejection)}`。链接必须是为这个流程寄的、流程在这个浏览器里存活；别处打开（另一个浏览器、邮件扫描器）、流程已拒绝或已过期：`PasteInStartingWindow`，什么都不写。地址没有账号：注册开放时（不管 `AccountCreation` 是哪个）建账号（已证明：邮箱确认了它；没有密码）、关联身份、消费链接和流程，provider 在建账号的事务里再锁一次并重新判断（关闭、注册关闭、不在域名列表里：回滚）；地址已有账号：`SignInToLink`，链接不消费，**邮箱从不关联**；待认领：`AskYourAdministrator`；身份在这期间被关联：`SignInWithProviderAgain`。
- **关联页**：`describe_link(&SessionProof, link, BrowserProofs) -> Option<LinkDescription>`（provider、外部账号、provider 核实过的地址、这个地址是否属于另一个账号；什么都不预选）。`complete_link(&SessionProof, link, BrowserProofs, ctx) -> LinkCompletion::{Linked, AlreadyLinked, SignInAgain, NotLinked(NotLinked)}`：会话要在 10 分钟内登录过（否则 `SignInAgain`，产品让用户 reverify）；账号要能登录（停用、待激活、待认领的会话锁不住，也回答 `SignInAgain`：与登录同一准入）；流程在这个浏览器里存活；锁并重读 provider（关闭、provider 的地址或账号自己的地址不在域名列表里：拒绝）；写身份（已被别的账号关联、账号已有这个 provider 的身份：拒绝）；消费流程；`AccountFlows::identity_linked_in` 寄"新的登录方式"通知（`FlowMail::SignInMethodAdded`）并记 `IdentityLinked` 审计。丢了响应后重复请求回答 `AlreadyLinked`，不再写、不再寄（G2）。`decline_link(link, BrowserProofs)` 消费流程，以后什么都关联不了。完成和拒绝在产品里只接 POST（带 CSRF token），查看可以是 GET。
- **邮箱快照**：已关联身份每次登录把快照刷新成 provider 这次报告的地址，没有报告就是 `NULL`。快照只用于显示，从不比较、从不按它找账号或关联。

**产品要删掉的**：`link_with_password`（Drive `services/auth/external/password_link.rs:22`、Ygg `password_link.rs:24` 和它们的路由）：关联只在登录后的关联页做；关联页的准入就是登录的准入，两个产品今天都没有专门针对关联的规则。

**产品要删掉的配置**：`auto_link_verified_email_enabled`（Drive、Ygg 的 provider 表）删除，不再按地址自动关联；`auto_provision_enabled` 改名为 `account_creation`（`true` → `Immediate`，`false` → `AfterMailConfirmation`）；`require_email_verified` 不再需要（是否担保由 Forge 按声明和权威域名判断）。


## 预建账号、重置登录方式、认领（`flows`，K9）

公司 SSO 的账号可以由管理员提前建好，等员工第一次通过公司的登录认领（设计 §2.7）。

- **步骤在构造时固定**：`AccountFlows<H, S: AdminSteps<H>>`。有外部登录的产品用 `ClaimSteps::new(&external_stores, hooks.clone())` 建 `AccountFlows`，`ExternalFlows::new` 只接这样建的 flows；没有外部登录的产品用 `NoSteps`。没有哪次调用能另选步骤。
- **认领方式** `aster_forge_auth::flows::ClaimMethod`：`ExternalId { provider, id }`（这个 provider 上员工不可变的 id，地址不参与，任何账号包括管理员都可以）和 `AuthoritativeEmail { provider }`（这个 provider 对地址的精确域名是权威的；只用于普通账号，规则见 `ClaimKind` 的文档）。kind 和 issuer 来自 `provider::claim_source(&config)`，产品放进 `ProviderPolicy::claims`：OIDC 的 `sub`（只走 discovery）、Google 的 `sub`、GitHub 的数字 `id`（默认 subject claim）、Entra 的 `oid`（单租户，token 的 `tid` 相等）；通用 OAuth2、QQ、自定义 subject claim、多租户 Microsoft 不能认领。driver 报告的 `ExternalAuthProfile::claim_id()` 是 crate 内字段，产品自己的 driver 报不出。管理员输入的 id 按种类规范化（oid 转小写 UUID，GitHub 只能是数字）。
- **预建**：`AccountFlows::create_prepared_in(auth, username, email, method)` 建待认领、没有密码的账号；在 `Provider` 阶段排他锁住 provider，检查方法能用（provider 开着、有 claim id、权威域名、id 没被关联（加锁读）也没被别的待认领账号预建），写预建行（`aster_forge_external_auth_prepared_sign_ins`，`m20261203_000004`，每个外部 id 唯一，已被别的账号预建就是 `IdPrepared`）；不能用就回滚（`FlowError::ClaimUnworkable`）。表单先调 `ExternalFlows::claim_method_workable(method, email)` 给出原因（`Unworkable`）。
- **认领**：`finish_callback` 里的新身份，先查域名列表，再看 claim id 有没有预建账号；或这次声明对地址权威、地址的账号待认领、为这个 provider 和 issuer 预建。认领事务：锁账号（活着、启用、还是这样预建的）→ `AuthoritativeEmail` 要求这次声明的地址等于锁下的账号地址 → 产品的 `admits_in(Admission::Claim(kind))` → `ExternalId` 记为已假定（地址相等且这次声明权威时已证明），`AuthoritativeEmail` 记为已证明，会话版本加一 → 删预建行 → 再锁 provider 复核（变了回滚）→ 关联身份 → `FlowMail::AccountClaimed` 通知和 `Claimed` 审计 → `SignedIn { how: Claimed }`。K7 的建号事务在 provider 锁下也重读预建：判断之后、建号之前被预建的身份回答"再试一次"，下次登录就认领它（O69）。待定流程记下这次声明的 claim id（`aster_forge_external_auth_pending_flows` 的 `claim_id_kind`、`claim_issuer`、`claim_external_id`），邮件步骤建号（`MailStepRejection::SignInWithProviderAgain`）和关联页（`NotLinked::Expired`）在 provider 锁下也加锁重读预建。
- **管理员的修改**：`administer_in(held, changes, ctx)`；"重置登录方式"是 `AdminChange::ResetSignIn(method)`（单独一批；停用的账号和自己拒绝；移除密码、第二因子、会话、重置和改邮箱链接、`remove_credentials_in` 包括关联身份，然后待认领、写预建行）。临时密码和删除（`delete_account_in(held, name, ctx)`）删预建行；管理员改地址删按权威邮箱的预建行。`ExternalIdentityStore::delete_account_in(txn, account)`（产品的 `remove_credentials_in` 调它）在账号自己的锁下另外删掉这个账号的残留预建行（账号已不在等待认领时）。产品只建一个 `AccountFlows`，就是 `ExternalFlows` 接的那个：另建一个 `NoSteps` 的会绕过这些步骤。
- **离线恢复**：`AccountFlows::recover_in(held, hash, Recovery { remove_second_factor, remove_other_ways_in }, ctx)`：启用、激活、临时密码（待认领的变为已假定、预建行删除），按需移除第二因子和其他入口。产品的 `accounts recover <username>` 命令行接它，并在密码登录关闭时打开它。

## 核心类型

公开路径是各领域模块（RFC 0004）：`provider`（kind、协议、选项、driver trait、registry、`provider::normalize`，以及按 feature 编译的内置 driver 子模块 `provider::{oidc, oauth2, github, google, microsoft, qq}`）、`flow`（一次登录在产品和 driver 之间传递的值：`ExternalAuthAuthorizationStart`、`ExternalAuthCallback`、`ExternalAuthProfile`）、`store`（表、`store::migrations()`、`store::legacy`）。根上只保留整个 crate 共用的错误类型。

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
- `normalize::normalize_issuer_url_input(value, required, max_len)`
- `normalize::normalize_manual_endpoint_input(value, field, required, supported, max_len)`
- `normalize::normalize_allowed_domains(value)`
- `normalize::parse_allowed_domains(raw)`
- `normalize::email_domain_allowed(raw, email)`
- `state`、flow token 和浏览器绑定 proof 只存摘要：`aster_forge_crypto::TokenHash::of(..)`（#437；原来的 `normalize::{TokenHash, state_hash, token_hash}` 已删除，见下文「Secret 摘要」）
- `normalize::normalize_return_path(value, max_len)`（拒绝非 `/` 开头、`//` 开头、反斜杠和任何控制字符，防止 redirect/log 注入）
- `normalize::normalize_flow_token(value, max_len)`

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

`ExternalAuthProfile.email_verified` 的最终值由 provider driver 决定，不是 id token 原始声明的透传：

- **GitHub**：只有 emails API 返回的 verified primary email 才把 `email_verified` 置 `true`。
- **QQ**：永远是 `false`（QQ 不提供邮箱语义）。
- **Microsoft**：永远是 `false`。多租户 Entra（`common`/`organizations`）下，任何租户管理员都能通过
  claims-mapping policy 控制自己租户签发的 `email`/`email_verified` 声明，该标志不代表邮箱所有权；
  driver 在提取 profile 后强制覆盖，即使 token 带着 `email_verified: true` 也不会穿透。
- **Google / 通用 OIDC**：采用 id token 标准 `email_verified` 声明（descriptor 的
  `supports_email_verified_claim: true`），产品应自行评估所接 IdP 的声明可信度。

产品侧只有 `email_verified == true` 时才应执行"已验证邮箱自动绑定账号"这类敏感动作。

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
