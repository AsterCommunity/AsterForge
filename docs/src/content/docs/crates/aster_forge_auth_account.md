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
- 邮件登录验证码（匿名 `request_email_code`，`verify_email_code`）。

## Cargo features 与接入

```toml
aster_forge_auth_account = { git = "https://github.com/AsterCommunity/AsterForge" }
# RustCrypto JWT 后端：
# aster_forge_auth_account = { git = "...", default-features = false, features = ["rust-crypto"] }
```

`aws-lc-rs`（默认）与 `rust-crypto` 转发给 `aster_forge_auth`，必须恰好选一个。数据库 TLS 后端由产品在 `aster_forge_db` 上选择。依赖 `forge_migrations()` 交付的 `verification_tokens` / `verification_cooldowns` 表。

## 最小接入示例

```rust
use aster_forge_auth_account::{AccountFlowPolicy, AccountFlows};

let flows = AccountFlows::new(writer_db, ProductAccounts::new(..), password_hash_runtime,
    AccountFlowPolicy::default())?;

// 匿名请求：先回统一响应，再在后台执行与账号相关的工作。
let deferred = flows.request_password_reset(&body.email).map_err(|_| bad_request())?;
tokio::spawn(async move {
    if let Err(error) = deferred.run().await { tracing::warn!(%error, "password reset work failed") }
});
return uniform_accepted();
```

## `AccountPorts` 契约

| 方法 | 产品实现 |
| --- | --- |
| `lock_account_by_email` / `lock_account` | 在流程事务里加行锁读取（`LockingSelect`），返回 `AccountSnapshot { id, email, email_verified, active }`；`email` 已用 `normalize_email` 规范化 |
| `confirmed_owner` | `users.email = ? AND email 已确认` 的账号 |
| `mark_email_verified` | 确认当前地址 |
| `change_email` | 把新地址设为已确认地址；唯一约束冲突返回 `EmailChangeApplied::AddressTaken` |
| `set_password_hash` | 替换 hash 并撤销会话 |
| `enqueue_mail` | 在同一事务里渲染并入队 `AccountMail`（outbox），回滚即不发送 |

`AccountId` 的 `Display` 是验证 subject（≤191 字节，可被 `FromStr` 解析回来）。端口错误原样放进 `FlowError::Ports` 并回滚。

## 响应规则

- **匿名请求**（激活重发、密码重置、邮件验证码）：校验并规范化地址后返回 `DeferredRequest`，不碰数据库和端口；对任何格式合法的地址响应相同，请求路径的工作量与账号状态无关（测试断言零端口调用）。延后工作在一个事务里按地址决定冷却（`try_start_cooldown`，subject 为 `normalize_email` 的结果），在加锁的账号行上决定资格，冷却中、未知或不合格时什么都不发。只有格式非法的地址报错（`InvalidEmail`，不泄露账号信息）。
- **本人已认证操作**（邮箱变更）：类型化结果 `EmailChangeOutcome`，冷却中为 `CoolingDown { retry_after_seconds }`（结构化 429 + `Retry-After`），开始与重发共享同一冷却（按账号 id）。
- **确认**（链接或验证码）：每种拒绝都是 `None` / `Invalid`。

## 归属规则

只有已确认的 `users.email` 拥有地址；待处理的变更不预留任何东西：

- 请求变更到另一账号已确认的地址：给该地址发 `EmailAddressInUse` 通知（不发链接），撤回请求者原有的待处理变更，请求者看到同样的 `Requested`。
- 未确认的注册不拥有地址：变更链接照发，确认时由产品唯一约束裁决，冲突为 `AddressTaken`，链接不被消费。
- 确认变更时在加锁的账号行上重新检查归属并调用 `change_email`；新地址只从 token 的服务端记录读取。两个账号竞争确认同一地址、或注册与确认竞争时，后到者得到 `AddressTaken`（pause point `account_flows.email_change.before_confirm`）。

## 锁顺序与事务

所有确认流程先 `find_link` 取得 owner，再在事务里先锁账号行、后消费 token，与签发顺序一致。消费、账号变更、邮件入队同一事务提交；资格或归属不满足时回滚，token 不被消费。验证码不匹配时扣次数并提交。密码重置在事务外先哈希新密码。

## 错误边界

`FlowError<E>`：`Ports(E)` 原样返回，`Verification`、`Database`、`Password`（新密码哈希失败）、`InvalidAccountId`（id 不能作为 subject）。拒绝是结果，不是错误。`InvalidPolicy` 指出越界的时长字段（1 秒到 30 天）。

## 测试要求

- 每个流程：成功、重放、错 purpose、过期边界、被取代、状态/地址变化后拒绝且不消费、并发确认恰好一个成功。
- 匿名请求：零端口调用、各种账号状态响应相同、按地址冷却的边界（结束前 1 秒/恰好结束）、未知地址同样冷却、发送失败回滚冷却。
- 邮箱变更：结构化冷却与开始/重发共享、`SameAddress` / `NotEligible` / `NothingPending`、已确认地址收通知、未确认注册不拥有、撤销、两个确认竞争与注册竞争（pause point）。
- 验证码：单次使用、地址绑定、次数上限（max−1 与 max 次失败）、过期、停用账号。

```bash
cargo test -p aster_forge_auth_account --all-targets
cargo test -p aster_forge_auth_account --no-default-features --features rust-crypto --all-targets
```

## 参考项目

- AsterDrive `src/services/auth/local/contact_verification.rs`、`shared.rs`、`mfa/login_flow.rs`（邮件验证码）。
- AsterYggdrasil `src/services/auth/local/contact_verification.rs`。
