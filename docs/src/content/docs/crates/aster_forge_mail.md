---
title: "aster_forge_mail"
---

> API 参考：[docs.rs/aster_forge_mail](https://docs.rs/aster_forge_mail)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

SMTP 的 TLS 后端（#166、#163）：默认 feature 是 `rustls`；`native-tls` 只在产品明确选择时使用。lettre 可以按 transport 选择后端，所以两个都编译进来是允许的，但此时每个 `SmtpMailSender` 必须明确选一个，Forge 从不静默回落到 native-tls。选择器是与 `aster_forge_http` 共用的 `aster_forge_utils::tls::TlsBackend`，按 `aster_forge_utils::tls::resolve_tls_backend` 的同一条规则解析；选了本次构建没编译进来的后端时，`build()` 返回 `SmtpMailSenderBuildError::TlsBackendNotCompiled { backend }`，写明要开的 feature。

| 编译进来的后端 | 构建 sender 时不选 | 构建 sender 时选择 | 明文设置（`encryption_enabled = false`） | 需要 TLS 的设置 |
| --- | --- | --- | --- | --- |
| 都没有（`default-features = false`） | 可以，`tls_backend()` 是 `None` | 无可选项 | 正常投递（例如本机 relay） | 构建 transport 时返回 `MailDeliveryError::TlsBackendNotCompiled`，指出要开的 feature，不发起连接 |
| 一个（`rustls` 或 `native-tls`） | 用这一个 | 用选择的 | 正常投递 | 用该后端：465 端口隐式 TLS，其他端口强制 STARTTLS |
| 两个 | `build()` 返回 `SmtpMailSenderBuildError::TlsBackendNotChosen`，同时点名两种调用 | 用选择的 | 正常投递 | 用选择的后端 |

```rust
use aster_forge_mail::SmtpMailSender;
use aster_forge_utils::tls::TlsBackend;

// 启动时构建一次；两个后端都编译进来时必须调用 tls_backend，否则 build() 失败。
let sender = SmtpMailSender::builder(move || runtime_mail_settings(&runtime_config))
    .tls_backend(TlsBackend::Rustls)
    .build()?;
assert_eq!(sender.tls_backend(), Some(TlsBackend::Rustls));
```

构建 transport 时按选定后端显式构造 TLS 参数（lettre 的 `relay` / `starttls_relay` 在两个后端都在时会静默选 rustls，所以不用它们）。

`aster_forge_mail` 提供产品无关的邮件基础机械层。它拥有 Aster 产品共享的邮件状态、模板 code 和投递控制流，但不拥有 SMTP 配置 key、产品模板 payload、用户上下文、审计记录或数据库实体。

当前这个 crate 主要覆盖各服务里重复出现的 outbox 投递机制：

- SMTP / sender / 模板配置值的产品无关规范化；
- SMTP runtime settings 模型、默认端口和 readiness 判定；
- 投递计数统计；
- 共享 Aster `MailTemplateCode`、`MailOutboxStatus` 和 `StoredMailPayload`；
- 重试延迟策略；
- 投递错误截断；
- SMTP 成功后对 `mark_sent` 的最佳努力重试。
- 邮件 envelope / body 数据模型；
- `MailSender` trait、SMTP sender、memory sender；
- 邮件模板注册、变量元数据和 placeholder 渲染。

## 适用场景

- 产品有自己的 `mail_outbox` 表，希望复用 dispatch 统计。
- 产品希望在临时投递失败后采用统一的重试延迟。
- 产品希望对持久化错误做 UTF-8 安全截断。
- 产品希望在 SMTP 已接受邮件后，对 `mark_sent` 做共享重试。
- 产品希望复用 `MailRecipient` / `MailMessage` 这类不带发送语义的数据模型。
- 产品希望复用统一的 SMTP 发送实现和内存测试 sender。
- 产品希望用注册式方式维护模板变量，并复用 HTML escape、placeholder 替换和 text fallback 生成。
- 产品希望复用 SMTP host/port、sender address/name、mail security、模板 subject/body 的规范化规则。
- 产品希望复用统一的 SMTP runtime settings 结构和“是否可投递”判定。

不适合放在这里的内容：

- 产品模板 payload、渲染逻辑和本地化文案。
- 产品配置 key 和默认值。
- 审计动作。
- 用户 ID 或用户上下文。
- runtime 配置 key 和 runtime config 读取函数。
- 具体 SeaORM repository。
- 具体 payload enum、业务 URL 生成和本地化文案。

## Config Normalization

模块：`aster_forge_mail::config`

主要类型和函数：

- `MailConfigError`
- `MailConfigResult<T>`
- `MailRuntimeSettings`
- `parse_smtp_port(value)`
- `normalize_smtp_host_config_value(value)`
- `normalize_smtp_port_config_value(value)`
- `normalize_mail_address_config_value(value)`
- `normalize_mail_name_config_value(value)`
- `normalize_mail_security_config_value(value)`
- `normalize_mail_template_subject_config_value(key, value)`
- `normalize_mail_template_body_config_value(key, value)`
- `DEFAULT_MAIL_SMTP_PORT`
- `DEFAULT_MAIL_SECURITY`
- `MAIL_TEMPLATE_MAX_SUBJECT_LEN`
- `MAIL_TEMPLATE_MAX_BODY_LEN`

这些 helper 只处理产品无关的存储值规范化：

- SMTP host 会 trim、转小写，空值表示未配置，非空值不能包含空白字符。
- SMTP port 必须是 `1..=65535` 的整数。
- sender address 会 trim、转小写，空值表示未配置，非空值必须符合 Aster 轻量 email 规则。
- sender name 会 trim，最长 128 字符。
- mail security 接受 `true/false`、`1/0`、`yes/no`、`on/off`，存储为 `true` / `false`。
- template subject 会 trim，不能为空，不能包含换行，最长 255 字符。
- template body 会把 CRLF/CR 规范化成 LF，不能为空，最长 64 KiB。

`MailRuntimeSettings` 是发送前的产品无关 SMTP 设置快照：

- `is_configured()` 要求 `smtp_host` 和 `from_address` 非空；
- `is_ready_for_delivery()` 在已配置基础上，要求 `smtp_username` 和 `smtp_password` 同时为空或同时非空（按 trim 后判定）；transport 构造侧用同一 trim 口径决定是否挂凭据，纯空白用户名不会触发认证。

产品侧仍然负责：

- 配置 key、默认值、敏感标记和前端 schema；
- 从自己的 runtime config 读取并构造 `MailRuntimeSettings`；
- 是否允许在业务流程中静默跳过未配置 SMTP；
- `MailConfigError` 到产品 API 错误码的映射。

示例：

```rust
pub fn normalize_mail_security_config_value(value: &str) -> Result<String> {
    aster_forge_mail::normalize_mail_security_config_value(value)
        .map_err(|error| AsterError::validation_error(error.to_string()))
}
```

## Cargo

```toml
[dependencies]
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge" }
```

默认 feature 提供 sender、template、config normalizer 和产品无关 outbox dispatch 控制流。

共享的 `aster_forge_mail_outbox` 表属于这个 crate（RFC 0001），两个 feature：

```toml
# 跑 migration 的组件（通常是产品主进程）：表的 Forge migration 集合 + 旧表导入
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["migrations"] }
# 只读写表、不跑 migration 的运行时（例如独立 worker）
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["store"] }
```

- `store`：`MailOutboxStore`（`ForgeStore`）、`MailOutboxEntry`、`MailOutboxCreate`、`DOMAIN`。`MailTemplateCode`、`MailOutboxStatus`、`StoredMailPayload` 的 SeaORM 映射只在这个 feature 下存在，供 crate 私有 entity 使用。
- `migrations`（隐含 `store`）：`migrations()` 和 `legacy`（冻结的旧 `mail_outbox` builder 与 `legacy::import()`）。只开 `store` 的运行时依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`。
- 两个 feature 都不选数据库 TLS 后端：产品在 `aster_forge_db` 上选一次（`rustls` 或 `native-tls`）。旧的 `persistence` feature 已删除。

如果产品要接入 `mail_outbox_component(...)`，开启：

```toml
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["runtime-component"] }
```

`runtime-component` 会启用 `aster_forge_runtime` 和 `aster_forge_tasks/runtime-component`，因为 mail outbox drain 的标准 shutdown 顺序依赖 `background_tasks`。

## Mail outbox 表

模块：`aster_forge_mail::store`（feature `store`），migration：`aster_forge_mail::migrations()`（feature `migrations`）

`MailOutboxStore` 提供 Aster 产品通用的 mail outbox 持久化状态机。表、crate 私有 entity、store、migration 条目和旧表导入都在这个 crate；产品仍然负责模板 payload enum、模板渲染、发信审计和业务上下文。

```text
aster_forge_mail_outbox
  id                     primary key
  template_code          shared Aster template code, varchar(64)
  to_address             recipient address
  to_name                optional recipient display name
  payload_json           stored template payload JSON
  status                 pending / processing / retry / sent / failed
  attempt_count
  next_attempt_at
  processing_started_at
  sent_at
  last_error
  created_at
  updated_at
```

建表和索引由这个 crate 的 migration 集合交付：产品 extend `aster_forge_mail::migrations()`，条目 `com.astercosm.forge.mail/m20261204_000001_mail_outbox` 建出最终形状和全部索引。之后的列变更只以新的条目交付。采用之前建过旧表 `mail_outbox` 的产品：旧 migration 改用 `aster_forge_mail::legacy` 的冻结 builder，再追加一条产品 migration 调 `aster_forge_mail::legacy::import().run(manager)`。

`template_code` 按 64 字节建列，刻意比现有最长的 `external_auth_email_verification` 更宽，避免新增共享模板名时为一个 code 再做迁移。历史上建成 32 字节的产品库应在导入之前用已有的产品迁移放宽到 64（AsterDrive 和 AsterYggdrasil 已完成）。

启动接入：

```rust
let ready = run_product_migrations::<Migrator>(
    &db,
    ForgeMigrations::new().extend(aster_forge_mail::migrations()),
    &options,
)
.await?;
let outbox = aster_forge_mail::MailOutboxStore::connect(&ready)?;
```

不跑 migration 的运行时用 `SchemaPreflight::new(&db).require::<MailOutboxStore>().run().await?` 拿到同样的 `ForgeReady`。store 在启动时建一次，clone 后复用（clone 共享连接池）；没有别的构造函数，entity 不公开。

产品可用的操作：

- `create(request)` / `create_in(&txn, request)`：插入 pending row 并做长度/空值校验；`_in` 变体随产品事务提交或回滚。
- `count_active()`：统计 pending/retry row。
- `dispatch_due(clock, config, deliver, on_sent, on_failed)`：运行一轮标准 outbox dispatch。claim、sent、retry、failed 的状态迁移都在内部完成，不对产品公开。
  - `clock: &impl MailOutboxClock` 是这轮 dispatch 的唯一时间来源，生产传 `SystemMailOutboxClock`。
  - 列出、每次 claim、每次 sent/retry/failed 标记都在执行时读取它，也就是等上一步完成之后才读。
  - 到期条件是 `next_attempt_at <= now`；processing 行在 `processing_started_at <= now - processing_stale_secs` 时可被接管；retry 时间从同一时钟算起。
  - 测试传固定时钟即可在“恰好到期”和“恰好可接管”处做确定性断言。

`deliver` 收到 `MailOutboxEntry`（普通 DTO，实现 `MailOutboxDispatchRow`），`on_sent` / `on_failed` 收到轻量的 `MailOutboxDispatchContext`。

错误是 `MailOutboxStoreError`：`InvalidEntry { field, problem }`（`MailOutboxField` × `MailOutboxFieldProblem`：空值、超长；请求没有触达数据库，原样重试结果相同）和 `Database(DbError)`（驱动错误连同重试分类作为 source，与 `AuditLogStoreError` 同形）。`dispatch_due` 要求产品错误类型实现 `From<MailOutboxStoreError>`。只有当产品不使用这张表时，才需要直接接入 `dispatch_mail_outbox(...)`。

## Sender

模块：`aster_forge_mail::sender`

主要类型和函数：

- `MailSender`
- `MailDeliveryError`
- `MailSendResult<T>`
- `SmtpMailSender`
- `MemoryMailSender`
- `SmtpMailSender::builder(settings_provider)` → `SmtpMailSenderBuilder`（`timeout`、`tls_backend`、`build`）
- `SmtpMailSenderBuildError`（`TlsBackendNotChosen`、`TlsBackendNotCompiled { backend }`）；选择器是 `aster_forge_utils::tls::TlsBackend`
- `memory_sender()`
- `memory_sender_ref(sender)`
- `send_rendered_with(sender, settings, to, rendered)`
- `DEFAULT_SMTP_SEND_TIMEOUT_SECS`

`SmtpMailSender` 在每次投递前调用 `settings_provider`，因此产品侧可以继续从自己的 runtime config 快照读取最新 SMTP 设置：

```rust
pub fn runtime_sender(
    runtime_config: Arc<RuntimeConfig>,
) -> Result<Arc<dyn aster_forge_mail::MailSender>, aster_forge_mail::SmtpMailSenderBuildError> {
    let sender =
        aster_forge_mail::SmtpMailSender::builder(move || runtime_mail_settings(&runtime_config))
            .build()?;
    Ok(Arc::new(sender))
}
```

`build()` 在启动时解析 TLS 后端：只编译了一个后端时直接用它；两个都编译进来而没有调用 `tls_backend(...)` 时返回 `SmtpMailSenderBuildError::TlsBackendNotChosen`，选了没编译进来的后端时返回 `TlsBackendNotCompiled { backend }`，产品应当拒绝启动。

`send_rendered_with` 只负责把 `RenderedMail` 和 `MailRuntimeSettings` 中的 sender identity 组装成 `MailMessage`，再交给传入的 sender。产品侧仍然负责把 `MailDeliveryError` 映射成自己的错误类型：

```rust
fn map_mail_delivery_error(error: aster_forge_mail::MailDeliveryError) -> AsterError {
    match error {
        aster_forge_mail::MailDeliveryError::NotConfigured(message) => {
            AsterError::mail_not_configured(message)
        }
        aster_forge_mail::MailDeliveryError::InvalidMessage(message) => {
            AsterError::validation_error(message)
        }
        aster_forge_mail::MailDeliveryError::Config(message) => AsterError::config_error(message),
        aster_forge_mail::MailDeliveryError::Delivery(message) => {
            AsterError::mail_delivery_failed(message)
        }
        aster_forge_mail::MailDeliveryError::Internal(message) => AsterError::internal_error(message),
        error @ aster_forge_mail::MailDeliveryError::TlsBackendNotCompiled => {
            AsterError::config_error(error.to_string())
        }
    }
}
```

## Outbox

模块：`aster_forge_mail::outbox`

主要类型和函数：

- `DispatchStats`
- `MailTemplateCode`
- `MailOutboxStatus`
- `StoredMailPayload`
- `MailOutboxDispatchConfig`
- `MailOutboxDispatchRow`
- `MailOutboxRetryPolicy`
- `MailOutboxDeliveryFailureDecision`
- `dispatch_mail_outbox(config, callbacks...)`
- `drain_mail_outbox(config, dispatch)`
- `DEFAULT_ERROR_MAX_LEN`
- `DEFAULT_MARK_SENT_RETRY_DELAYS_MS`
- `retry_delay_secs(attempt_count)`
- `truncate_error(error, max_len)`
- `retry_mark_sent(id, retry_delays_ms, mark_sent)`

`MailTemplateCode` 只标准化当前 Aster 产品共享的持久化模板 code，例如
`password_reset`、`external_auth_email_verification` 和 `user_invitation`。产品仍然维护自己的
payload enum、模板文件、链接构造、变量列表和渲染分支。共享数据库 schema 给
`template_code` 预留 64 字节；新增共享模板 code 时要保持稳定、snake_case，并避免超过这个长度。

### 统计和策略

`DispatchStats` 是一个轻量计数器：

```rust
use aster_forge_mail::DispatchStats;

let mut total = DispatchStats::default();
total.merge(DispatchStats {
    claimed: 1,
    sent: 1,
    retried: 0,
    failed: 0,
});
```

`MailOutboxRetryPolicy` 描述产品无关的重试决策。产品代码传入“本次投递后的 attempt count”和原始错误，Forge 返回一个明确的 `MailOutboxDeliveryFailureDecision`：

```rust
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, MailOutboxDeliveryFailureDecision, MailOutboxRetryPolicy,
};

let policy = MailOutboxRetryPolicy::new(6, DEFAULT_ERROR_MAX_LEN);
let decision = policy.delivery_failure_decision(attempt_count, delivery_error.to_string());

match decision {
    MailOutboxDeliveryFailureDecision::PermanentFailure {
        attempt_count,
        error_message,
    } => {
        // 产品代码标记 failed，并写入自己的审计字段。
    }
    MailOutboxDeliveryFailureDecision::Retry {
        attempt_count,
        retry_delay_secs,
        error_message,
    } => {
        // 产品代码用自己的时钟和数据库层写 next_attempt_at。
    }
}
```

Forge 只决定“永久失败还是重试”和“错误字符串如何截断”。数据库状态、审计、时间戳和事务仍然由产品侧处理。

### Dispatch Loop

`dispatch_mail_outbox` 把 outbox 的控制流收进 Forge：

- 拉取可 claim 的 rows；
- 对每行按 `id` 执行 claim；
- 成功 claim 后把 row move 给产品传入的 deliver；
- deliver 成功后用 `retry_mark_sent` 尽力标记 sent；
- deliver 失败后按 `MailOutboxRetryPolicy` 决定 retry / failed，并按 `id` 标记状态；
- 调用产品传入的 audit callback，callback 收到轻量 `MailOutboxDispatchContext`；
- 返回统一的 `DispatchStats`。

如果产品使用共享的 `aster_forge_mail_outbox` 表，优先调用
`MailOutboxStore::dispatch_due(...)`（见下文“Mail outbox 表”），不要直接拼这些 callback。直接接入
`dispatch_mail_outbox(...)` 主要留给非 Forge DB store 或定制 outbox persistence。
这类高级接入仍然由产品侧保留具体 entity/repository、claimable 查询条件、timestamp 计算、
模板渲染、audit 写入和产品错误类型。
dispatcher 不会 clone 完整 row；它只会在 deliver 前捕获 `id`、attempt、template code、收件人地址和可选收件人名称，避免复制可能较大的 payload JSON。

产品的 row model 只需要实现最小 metadata trait：

```rust
impl aster_forge_mail::MailOutboxDispatchRow for mail_outbox::Model {
    fn id(&self) -> i64 { self.id }
    fn attempt_count(&self) -> i32 { self.attempt_count }
    fn template_code(&self) -> &str { self.template_code.as_str() }
    fn to_address(&self) -> &str { &self.to_address }
    fn to_name(&self) -> Option<&str> { self.to_name.as_deref() }
}
```

`drain_mail_outbox` 负责多轮调用产品提供的 dispatch 函数，直到没有 row 被 claim，或者达到 `drain_max_rounds`。

### Runtime Component

模块：`aster_forge_mail::component`

`MAIL_OUTBOX_COMPONENT` 是稳定组件名，默认 API 可用，方便 database、audit 等 crate 声明依赖而不启用 mail runtime 组件。

`MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE` 和 `mail_outbox_component(...)` 需要 Cargo feature：`runtime-component`。

如果产品已经使用 `aster_forge_runtime::AsterRuntime` component 模式，mail outbox 的 shutdown graph 不应该在产品侧重复写。Forge 提供标准组件：

- `MAIL_OUTBOX_COMPONENT`：`mail_outbox`
- `MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE`：`mail_outbox_drain`
- `mail_outbox_component(resources, drain)`

标准依赖关系是：

```text
background_tasks -> mail_outbox -> database
```

也就是先停止后台 worker，再 drain 已 claim / 可 claim 的邮件 outbox，最后关闭数据库连接。产品仍然提供资源和 drain callback：

```rust
pub fn mail_outbox_component(
    resources: MailOutboxRuntimeResources,
) -> RuntimeComponentBundleRegistration<
    aster_forge_runtime::ShutdownResourceComponent<MailOutboxRuntimeResources>,
> {
    aster_forge_mail::mail_outbox_component(resources, |resources| async move {
        product_mail_outbox::drain_with(
            &resources.db,
            &resources.runtime_config,
            &resources.mail_sender,
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
    })
}
```

产品侧不要再手写 `"mail_outbox"`、`"mail_outbox_drain"` 和 `background_tasks` 依赖。需要声明数据库 shutdown 依赖时，使用 `aster_forge_mail::MAIL_OUTBOX_COMPONENT`。

### mark_sent 重试

`retry_mark_sent` 缩小了一个典型窗口：SMTP 已成功，但数据库行仍然是 `Processing`。

```rust
use aster_forge_mail::{DEFAULT_MARK_SENT_RETRY_DELAYS_MS, retry_mark_sent};

let updated = retry_mark_sent(
    outbox_id,
    DEFAULT_MARK_SENT_RETRY_DELAYS_MS,
    |id, _attempt| async move {
        product_mail_outbox_repo::mark_sent(db, id, now()).await
    },
)
.await?;
```

产品回调负责时间戳、repository 调用、错误类型、事务和日志上下文。Forge 只负责重试循环和延迟调度。

## Message Model

模块：`aster_forge_mail::message`

主要类型：

- `MailRecipient`
- `MailMessage`

这两个类型只表达已经渲染好的邮件 envelope 和 body：

```rust
use aster_forge_mail::{MailMessage, MailRecipient};

let message = MailMessage {
    from: MailRecipient {
        address: "no-reply@example.com".to_string(),
        display_name: Some("Aster".to_string()),
    },
    to: MailRecipient {
        address: "user@example.com".to_string(),
        display_name: None,
    },
    subject: "Welcome".to_string(),
    text_body: "Welcome to Aster.".to_string(),
    html_body: "<p>Welcome to Aster.</p>".to_string(),
};
```

产品侧仍然负责错误映射、审计、metrics、outbox 状态和业务投递策略。

## Template Registry

模块：`aster_forge_mail::template`

主要类型和函数：

- `MailTemplateDefinition`
- `MailTemplateRegistry`
- `MailTemplateCatalog`
- `MailTemplateCatalogBuilder`
- `MailTemplateRegistrar`
- `MailTemplateRegistryError`
- `TemplateVariableSpec`
- `TemplateVariableGroup`
- `TemplateVariableItem`
- `TemplatePlaceholderSet`
- `RenderedMail`
- `render_template(subject_template, html_template, placeholders)`
- `render_placeholders(template, values)`（单遍扫描替换：值里出现的 `{{key}}` 不会被二次展开，未知或未闭合的 token 保持字面）
- `escape_html(value)`
- `html_to_text(html)`（head/script/style/title 内容剔除，闭合标签弹到最近匹配项以容错误嵌套；HTML 实体单遍解码，`&amp;` 最后处理避免双重解码）

Forge 不定义任何产品模板 code，也不解析产品 payload。产品侧把自己的模板注册成静态定义：

```rust
use aster_forge_mail::{MailTemplateDefinition, MailTemplateRegistry, TemplateVariableSpec};

const USERNAME: TemplateVariableSpec = TemplateVariableSpec::new(
    "username",
    "settings_template_variable_username_label",
    "settings_template_variable_username_desc",
);
const SITE_NAME: TemplateVariableSpec = TemplateVariableSpec::new(
    "site_name",
    "settings_template_variable_site_name_label",
    "settings_template_variable_site_name_desc",
);
const WELCOME_VARIABLES: &[TemplateVariableSpec] = &[USERNAME, SITE_NAME];
const DEFINITIONS: &[MailTemplateDefinition] = &[MailTemplateDefinition::new(
    "welcome",
    "mail_template",
    "settings_mail_template_group_welcome",
    WELCOME_VARIABLES,
)];

let registry = MailTemplateRegistry::new(DEFINITIONS);
registry.validate()?;
let groups = registry.variable_groups();
```

如果一个产品由多个子系统分别提供模板，可以用 `MailTemplateCatalogBuilder` 做组合注册。这样主程序只负责装配，子系统自己导出自己的静态 definitions：

```rust
use aster_forge_mail::{MailTemplateCatalog, MailTemplateDefinition};

static ACCOUNT_TEMPLATE: MailTemplateDefinition = MailTemplateDefinition::new(
    "account_welcome",
    "mail_template",
    "settings_mail_template_group_account_welcome",
    &[],
);

static BILLING_TEMPLATE: MailTemplateDefinition = MailTemplateDefinition::new(
    "billing_invoice",
    "mail_template",
    "settings_mail_template_group_billing_invoice",
    &[],
);

let mut builder = MailTemplateCatalog::builder();
builder.register(&ACCOUNT_TEMPLATE);
builder.register(&BILLING_TEMPLATE);
let catalog = builder.build()?;
```

如果子系统导出注册函数，可以让 Forge 统一执行这些 registrar：

```rust
fn register_account_templates(builder: &mut MailTemplateCatalogBuilder) {
    builder.register(&ACCOUNT_TEMPLATE);
}

fn register_billing_templates(builder: &mut MailTemplateCatalogBuilder) {
    builder.register(&BILLING_TEMPLATE);
}

let catalog = MailTemplateCatalog::from_registrars(&[
    register_account_templates,
    register_billing_templates,
])?;
```

`build()` 会校验：

- 模板 code 不能为空；
- 模板 code 不能重复；
- 同一个模板里的变量 key 不能为空；
- 同一个模板里的变量 key 不能重复。

静态 `MailTemplateRegistry` 适合一个模块集中维护模板列表；`MailTemplateCatalogBuilder` 适合以后 Forge/Yggdrasil/Drive 这种多子系统注册模板的接入方式。

产品侧仍然负责：

- 从 runtime config 读取 subject/html 模板。
- 把数据库里的 payload JSON 解码成自己的 payload 类型。
- 生成 verification/reset/invitation 等业务 URL。
- 决定哪些变量进入 text 渲染，哪些变量需要 HTML escape。

渲染时只把机械层交给 Forge：

```rust
use aster_forge_mail::{TemplatePlaceholderSet, escape_html, render_template};

let placeholders = TemplatePlaceholderSet::new(
    vec![("username", "Alice".to_string())],
    vec![("username", escape_html("Alice"))],
);
let rendered = render_template(subject_template, html_template, &placeholders);
```

`render_template` 会使用 text values 渲染 subject，用 HTML values 渲染 HTML body，并从 HTML
生成 plain-text fallback。

## 错误边界

`retry_mark_sent` 返回产品回调的错误类型。这样数据库和 API 错误映射继续留在产品 crate。

## 测试

Forge 测试覆盖：

- dispatch 计数合并；
- 默认重试延迟策略；
- 投递失败 decision 分类；
- UTF-8 安全截断；
- `retry_mark_sent` 的重试成功和最终失败行为。
- 模板 registry 的变量组生成；
- placeholder 渲染、HTML escape 和 text fallback；
- SMTP TLS 后端（`tests/smtp_tls.rs`，测试集 `generic`（rustls）、`tls-native`、`tls-both`、`tls-none`）：不选 / 选择 × 明文 / 需要 TLS。通过 `SmtpMailSender::tls_backend()` 断言解析出的后端；明文设置向本地 SMTP 对端投递成功；STARTTLS 设置在对端只看到 `STARTTLS`、没有 `MAIL FROM`，对端不提供 STARTTLS 时不投递；没有后端时需要 TLS 的设置在连接之前失败。

产品测试仍然应该覆盖：

- repository claim fence；
- stale processing reclaim；
- 模板渲染；
- 模板 payload 编解码和业务 URL 生成；
- 审计记录；
- SMTP sender 配置；
- 事务行为。

## 参考项目

- AsterYggdrasil：模板 payload enum、模板渲染、业务 URL 和发信审计 hook 留在产品代码里；sender、dispatch stats、投递失败 decision、重试策略、截断、`mark_sent` 重试、模板 registry、placeholder 渲染和 HTML/text 转换走 Forge。使用 Forge `aster_forge_mail_outbox` 表时，claim/retry/sent/failed 状态机通过 `aster_forge_mail::MailOutboxStore::dispatch_due(...)` 接入。

## 文本 fallback 与诊断边界

HTML fallback 对忽略标签维护位置索引，不匹配的关闭标签不会反复扫描整个打开标签栈；错误嵌套仍按最近匹配项恢复。SMTP 诊断中的收件人和主题采用转义格式，换行或控制字符不能伪造新的文本日志记录。它不改变邮件正文、实际收件人或 SMTP 接受语义。

Outbox 的严格文本日志回归位于独立 integration binary `tests/outbox_logging.rs`：通过公开 dispatch API 验证 retry/permanent failure 两条路径、完整事件序列、每条 warning 的记录边界及 CR/LF/ESC 转义。与同一 lib 中其他局部 subscriber 的创建/销毁隔离，不降低日志断言或改写生产日志。
