---
title: "接入成本"
---

产品接入 Forge 每个领域要付出多少，从产品代码里数出来。这些数字让 Forge 外泄的复杂度在下一个产品撞上之前就露出来：每个产品都得写的 hook、签名里的锁阶段类型、让产品编译不过的缺口（[#691](https://github.com/AsterCommunity/AsterForge/issues/691)）。

## 度量项

| 度量 | 怎么数 |
|---|---|
| Hook / trait 方法 | 产品在测试之外写的 `impl <Forge trait> for …` 块：方法数（关联类型和关联常量单列）和块的行数。 |
| 胶水行数 | 只为适配 Forge 而存在的产品模块的代码行（非空、非 `//` 注释）：hook 实现、Forge 类型与产品类型之间的映射、store 和 component 的接线，以及 `src/errors.rs` 里的 `From<Forge 错误>` 实现。产品规则不计入。按整个文件计数，模块里夹带少量产品逻辑时，这个数是上界。每个产品都列出计入的文件。 |
| 泛型与阶段类型 | 产品带参数写出的 Forge 泛型类型，以及锁阶段类型（`aster_forge_auth::stage::*`、`H: Holder`、`advance::<S>()`），用 grep 统计。 |
| feature | 产品在各 `Cargo.toml` 里打开的 Forge feature。 |
| Forge 缺口 | 接入期间对 Forge 开的 issue，每条附上撞到它的产品调用点。 |
| 绕行标记 | 产品里留下的 `TODO(forge-…)` 标记。 |

每个产品一张表，每个领域一行（auth accounts、auth flows、external sign-in、sessions、mfa、mail、tasks、runtime、config、db、audit、webdav），写明日期和产品编译所用的 Forge 版本。

## AsterYggdrasil（接入进行中，2026-12-11）

**进行中。** 接入还没结束：下面这些分支还不能合在一起编译（PR1 到 PR5 是一个编译组），外部登录的 flow 和 MFA 尚未接入，K11（[#679](https://github.com/AsterCommunity/AsterForge/pull/679)，在这里测量的版本之后才合进 Forge master）会改掉三个 hook 的返回值。接入结束后重新测量这张表。

- 测量所用 Forge：master `ac4a413b`（2026-12-11，`0.1.0-beta.1` 未发布），即产品通过 `[patch.crates-io]` 文件编译所用的 checkout。
- 产品基线：AsterYggdrasil master `46a263fd`。
- 每个领域在负责它的分支 head 上测量。这些分支是叠起来的，但还没有互相合并，所以没有哪一个 head 同时包含所有领域。

| PR | 分支 | 测量的 head | 领域 |
|---|---|---|---|
| PR1 base | `feat/forge-beta1-base` | `b5dd400d` | db |
| PR1b config | `feat/forge-beta1-config` | `e21f944f` | config（registry） |
| PR2 runtime | `feat/forge-beta1-runtime` | `95c25302` | runtime、tasks、mail、audit、config（包含 PR1 和 PR1b） |
| PR3 account import | `feat/forge-beta1-account-import` | `c3929ab6` | 只有数据迁移，不单列一行 |
| PR4a accounts | `feat/forge-beta1-accounts` | `c781cab8` | auth accounts、sessions |
| PR4b account flows | `feat/forge-beta1-account-flows` | `fe01aa1c` | auth flows |
| PR5 external | `feat/forge-beta1-external` | `a24f3313` | external sign-in |

PR6（ops）、PR7（MFA）、PR8（遗留项）还没开始。

### 各领域成本

下表是 #704 之前的基线：之后产品不再写阶段类型，hook 只接收 `TransactionRef`，也不再调 `advance`。测量版本（`ac4a413b`）早于 #692：当时 auth 的 feature 是 `flows`、`password`、`tokens`、`verification`，其中 `flows`、`tokens`、`verification` 在 #692 合并进了 `accounts`；表中的 feature 名按当前 manifest 写，括号内注明测量时的名字，数字仍是实测值。

| 领域 | Hook / trait 方法（impl 行数） | 胶水行数 | 写出的泛型与阶段类型 | feature |
|---|---|---|---|---|
| auth accounts | `AccountHooks`：14 个方法 + 3 个关联类型（244）。14 个全部必须实现（开 `mfa` 时 15 个），没有默认实现。 | 600 | hook 签名里 `AuthTxn<'_, Account>` ×8、`AuthTxn<'_, Identity>` ×3；`CredentialVerifier<UsernamePolicy>` | auth `accounts`（测量时：`flows`、`password`、`tokens`、`verification`）；迁移 crate 的 auth `accounts`、`migrations` |
| auth flows | 没有自己的（用 `AccountHooks`） | ≤ 1,379 | `FlowError<AsterError>`；没有阶段类型 | auth `accounts`（测量时：`flows`、`verification`） |
| external sign-in | `ExternalHooks`：1 个方法（19）；`[secrets]` 的 `ValidatableConfig`（5） | 315 | `AuthTxn<'_, Provider, H>` 加 `H: Holder`；删除 provider 时的 `advance::<Provider>()`、`advance::<Identity>()` | auth `external`；external_auth `github`、`google`、`microsoft`、`qq`（model crate `sea-orm`）；crypto `master-key`，迁移 crate `secret-envelope` |
| sessions | 没有（只调用） | ≤ 991 | 两个登录调用点（面板、启动器）都在 `NoSecondFactors` 前后写 `advance::<Flow>()` 和 `advance::<Mfa>()`；`VerifiedCredential<LoginAccount, LoginIdentifier>`、`CredentialError<AccountStoreError>` | auth `accounts`（测量时：`tokens`） |
| mfa | 未接入 | – | – | `mfa` 关闭 |
| mail | `MailOutboxHandler`：7 个方法 + 1 个关联类型（84） | 278 | `RuntimeComponentBundleRegistration`、`ShutdownResourceComponent` | mail `runtime-component`、`store`；迁移 crate `migrations` |
| tasks | 11 个 trait、13 个 impl 块共 53 个方法（553）：`ClaimedTaskExecutionStore` 15、`TaskConsumer` 9、`BackgroundTaskSpec` 7 ×2、`TaskRecord` 4、`ExecutableTaskRecord` 3、`RegisteredRuntimeTaskKind` 3，`LifecycleTaskRecord`、`ClaimableTaskRecord`、`TaskClaimStore`、`TaskHeartbeatStore`、`DispatchLane` 各 1 | 966 | `BackgroundTaskSpec<State, Task, Config, Context, Error>`（5 个类型参数，产品另写一个子 trait 把它们和 4 个关联类型钉住）、`TaskClaimStore<Task, Kind, Lane>`、`ClaimedTaskExecutionStore<Task, Kind>`、`TaskRecord<Kind>` 及另外两个 record trait | tasks `runtime-component`、`store`；迁移 crate `migrations` |
| runtime | `RuntimeComponentBundle` 1、`ReportWriter` 1（25） | 476 | `RuntimeComponentBundleRegistration`（5 处） | runtime `db`、`store`；cache `memory`、`redis`、`redis-rustls`、`runtime-component`；迁移 crate `migrations` |
| config | 6 个 trait 的 38 个 impl 块，8 个方法（185）：`ValidatableConfig` ×8；`SettingValue` ×11（标记）；`Bounds` ×8 配 `CountBounds` ×7 / `DurationBounds` ×1，`TextBounds` ×3（常量） | 476，另有 480 行声明 106 个 key | `ConfigRegistry<Product>`、`SyncRuntimeConfig<Product>`、`DerivedConfig<T>` ×16、`SyncConfigSnapshot<T>` ×17、`Bounded<T>` ×19 | config `config-migrations`、`db`、`generated-secrets`、`redis-pubsub`、`store`；迁移 crate `migrations` |
| db | `TransactionEffects` 1（38） | 452 | `T: InTransaction`（6 个文件 13 处）、`LockingSelect`（6 处） | db：无（`default-features = false`） |
| audit | 没有自己的（flow 的审计行由 `AccountHooks::flow_audit` 组装） | 171 | 无 | audit `store`；迁移 crate `migrations` |
| webdav | 未使用 | – | – | – |

合计：25 个 Forge trait 的 60 个 impl 块共 89 个方法（其中 `HttpObserver` 和 `ApiResponseCode` 不属于任何一行），胶水约 6,100 行（上界），4 个 crate 里共 47 个 feature 选择（根 crate 34、迁移 9、model 3、outbound 1）。

### 各领域的缺口与绕行

| 领域 | 发现的 Forge 缺口（issue、产品调用点） | `TODO(forge-…)` 标记 |
|---|---|---|
| auth accounts | [#690](https://github.com/AsterCommunity/AsterForge/issues/690)（扩展范围）：每个 hook 签名都写着锁阶段（`services/user/account_hooks.rs`）。[#635](https://github.com/AsterCommunity/AsterForge/pull/635) 把 `JwtSigner` 改为 crate 私有，面板 token 因此依赖账号内核，PR1 到 PR5 只能一起编译（不是缺口，是分阶段接入的成本）。 | 无 |
| auth flows | [#682](https://github.com/AsterCommunity/AsterForge/issues/682)：注册不返回 first factor，产品只好再验一次密码（`services/auth/local/registration.rs:396`）。[#683](https://github.com/AsterCommunity/AsterForge/issues/683)：邀请不是 flow，被邀请账号的地址停在 `Assumed`（`services/user/invitation.rs`）。 | `TODO(forge-register-first-factor)`（#682） |
| external sign-in | [#690](https://github.com/AsterCommunity/AsterForge/issues/690)：`lock_provider_in<H: Holder>` 写不成 `async fn`，因为没有任何约束让 `AuthTxn<'_, Provider, H>` 是 `Sync`；产品返回手写的 future（`services/auth/external/hooks.rs`）。无 issue：产品迁移拿不到带类型的上下文，用主密钥封存 provider 密钥只能靠产品自己的 `Migrator::run(db, clock, &keys)`（beta.2 的设计问题）。 | 无 |
| sessions | [#689](https://github.com/AsterCommunity/AsterForge/issues/689)：密码重置后的会话被限制为访问审查，审查结束后没有任何 API 签发正常会话（计划中的 `POST /auth/access-review/finish`，在 `services/auth/local/password_reset.rs`）。查过、不是缺口：启动器按角色名登录时，先把角色名解析成所有者的用户名，再交给 Forge 的 verifier（`services/yggdrasil/session_flow/login.rs`）。 | 该路由计划写 `TODO(forge-689)`，已推送的 head 里还没有 |
| mfa | 未接入 | – |
| mail | 无 | 无 |
| tasks | 无 | 无 |
| runtime | 无 | 无 |
| config | [#686](https://github.com/AsterCommunity/AsterForge/pull/686)（PR 未合并）关掉两个缺口：`define_config_registry!` 不能跨模块，106 个 key 只能堆在一个 610 行的文件里（`src/config/definitions/mod.rs`）；有界值没有 const 构造函数，15 个默认值走一个在 `#[expect(clippy::panic)]` 下会 panic 的 `built_in()` 解析 helper。 | 无 |
| db | [#680](https://github.com/AsterCommunity/AsterForge/pull/680)（已合并）：`ForgeMigrations::tables()` 原先不公开，`database-migrate` CLI 只好留一份 Forge 表名的字面量清单。 | 无 |
| audit | 无 | 无 |
| webdav | 未使用 | – |

`account_hooks.rs` 里还有一个产品内部标记 `TODO(pr4a-purge-task)`，是没做完的接入步骤，不是 Forge 缺口。

### 可以缩小的地方

1. **Tasks。** 自己保管任务表的产品要在 11 个 trait 上实现 53 个方法（553 行 impl）：光 `ClaimedTaskExecutionStore` 就有 15 个，`BackgroundTaskSpec` 有 5 个类型参数，Yggdrasil 得另写子 trait 把它们钉住。lease、schedule 和邮件 outbox 的 store 已经归 Forge；由 Forge 保管任务 store，或者把 trait 合并成更少、更宽的几个，每个产品都能省掉其中大部分。已在 [#695](https://github.com/AsterCommunity/AsterForge/issues/695) 完成：任务表归 Forge，产品每个 kind 实现 `TaskKind` 和 `TaskHandler` 两个 impl 块（必填方法只有 `run`；`failure`、`on_finished_in` 有默认实现，`MAX_ATTEMPTS` 是有默认值的关联常量），外加一个 `TaskLaneSettings` 实现；每处只出现一个泛型类型（`NewTask<K>`、`TaskRun<'_, P>`、`TaskEnd<'_, O>`）。上面的表格在产品重新测量接入成本之前仍是测得的基线。
2. **产品的 feature 根本不会调用的 hook。** `AccountHooks` 按设计没有默认实现，所以 Yggdrasil 把 `account_recovered_in` 和 `may_release_name_in` 写成常量，在还没跑外部登录时就写了 `account_created_in`，`flow_mail` 里还有四个分支专门对它没开的 feature 的邮件返回错误（来自 `mfa` 的 `SecondFactorRemoved`、`EmailCode`，来自 `external` 的 `ExternalMailStep`、`SignInMethodAdded`）。让每个 hook 和 `FlowMail` 变体跟着产生它的 feature 走，既保留"没有默认实现"的规则，产品也只看到自己的 feature 会调用的部分。
3. **锁阶段与内核接线**（[#690](https://github.com/AsterCommunity/AsterForge/issues/690)）。阶段类型出现在 12 个 hook 签名里、两个登录调用点 `NoSecondFactors` 前后的 `advance::<Flow>()` 和 `advance::<Mfa>()` 里，以及 `lock_provider_in` 的 `H: Holder` 里。此外，`runtime/accounts.rs` 手工连接四个 auth store，并手工构造 `JwtKey`、`JwtDomain`、`JwtVerifier` 和 `SessionTokens`（135 行，五处错误映射）；`auth_session_extras` 表保存地址、user agent 和最后活跃时间，每个有设备列表的产品都会需要同样的表。

### 计入胶水的文件

| 领域 | Head | 文件 |
|---|---|---|
| auth accounts | `c781cab8` | `services/user/account_hooks.rs`、`runtime/accounts.rs`、`services/user/account.rs`；`From<AccountStoreError>` |
| sessions | `c781cab8` | `services/auth/local/{sign_in,signed_in,session}.rs`、`services/yggdrasil/session_flow/token.rs`、`db/repository/auth_session_extra_repo.rs` |
| auth flows | `fe01aa1c` | `services/auth/local/{activation,email_change,flow_policy,password_change,password_reset,registration}.rs`、`services/user/admin/{create,delete,update}.rs`；`From<FlowError<AsterError>>` |
| external sign-in | `a24f3313` | `services/auth/external/{hooks,provider_config}.rs`、`config/secrets.rs`、迁移 crate 的 `provider_secrets.rs`；`From<ExternalAuthStoreError>`、`From<ExternalAuthError>` |
| mail | `95c25302` | `services/mail/{outbox,outbox_runtime,sender}.rs` |
| tasks | `95c25302` | `services/ops/task/dispatch/{claim,consumer,execute,lane}.rs`、`services/ops/task/{lease,registry}.rs`、`services/ops/task/spec/mod.rs`；model crate `background_task.rs` 里的 record trait 实现、`services/ops/task/runtime.rs` 里的 `RegisteredRuntimeTaskKind`；`From<TaskCoreError>` |
| runtime | `95c25302` | `runtime/{assembly,role}.rs` |
| config | `95c25302` | `config/{runtime_config,setting_error}.rs`、`config/loader/migrations.rs`；`config/*.rs` 和 texture storage crate 里的 `ValidatableConfig`、`SettingValue` 与 bounds 实现；`From<ConfigCoreError>`、`From<SystemConfigStoreError>`、`From<ConfigReadError>` |
| db | `b5dd400d` | `db/{runtime,connection}.rs`、`services/commit_effects.rs`、迁移 crate 的 `coordination.rs`；`From<DbErr>`、`From<DbError>`、`From<DbOpenError>`、`From<DbConfigProblem>`、`From<StoreNotReady>` |
| audit | `95c25302` | `services/ops/audit/runtime.rs`、`runtime/audit_recovery.rs`；`From<AuditLogStoreError>`、`From<AuditLogQueryError>` |

作为产品逻辑不计入：`services/user/admin_guard.rs`（最后一个管理员的规则）、`services/user/invitation.rs`、`services/auth/passkey.rs`（在 [#529](https://github.com/AsterCommunity/AsterForge/issues/529) 之前仍用 webauthn-rs）、`db/repository/yggdrasil_session_repo.rs`（启动器协议状态）、邮件模板、任务本体和管理路由。

作为量级参考：同样这些路径的接入 diff（非测试行，产品 master 到负责分支的 head）约 +10,000 / −18,400。它包含栈里下层 PR 的改名，不是胶水度量。

## AsterDrive

尚未测量。Drive 完成 beta.1 接入后补上它的表。

## 让度量保持最新

改动产品要实现或要写出的公开 API 的 Forge PR，要写明它改变了哪一项度量（hook 变多、泛型变少、新增必选 feature 等）以及原因。改动落到已测量的产品后，更新它的表。[#506](https://github.com/AsterCommunity/AsterForge/issues/506) 的各领域审查记录该领域的成本，并以降低它为目标。

Forge 这一侧的成本是每个 crate 的公开面。改动某个 crate 公开 API 的 PR，要在正文的 “Adoption cost (#691)” 下贴上

```sh
uv run --locked scripts/ci/public-api-count.py <crate> --base "$(git merge-base origin/master HEAD)"
```

的输出表格。它从 rustdoc 的 JSON 输出（使用 crate 的产品 feature，不含测试专用 feature）统计有公开路径的条目（struct、enum、union、类型别名、trait、函数、常量、static、宏、枚举变体）、公开类型上的公开固有方法与关联常量、公开 trait 的条目，并按顶层模块拆分。base 在临时 worktree 中构建；需要 nightly 工具链。CI 里只做报告的 `Public API Count` job 会把每个改动 crate 的同一张表写进 job summary。
