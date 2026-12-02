---
title: "aster_forge_mail"
---

> API 参考：[docs.rs/aster_forge_mail](https://docs.rs/aster_forge_mail)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

SMTP 默认使用 rustls。产品可在关闭默认 features 后选择 `native-tls`；两条路径都由 lettre 显式启用，Forge 不在运行时切换 TLS 实现。两者至少开启一个：既没有 `rustls` 也没有 `native-tls` 时 crate 以 `compile_error!` 拒绝构建，因为 SMTP transport 需要一个 TLS 实现才能编译。feature 只选 TLS 实现，不决定连接是否加密：是否使用 TLS 由运行时配置 `MailRuntimeSettings::encryption_enabled` 决定（SMTP sender 据此选择 TLS 或明文传输）。`aster_forge_db` 的 `mail-outbox` / `mail-outbox-native-tls` 各自选定一个后端。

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

如果产品要把 `MailTemplateCode`、`MailOutboxStatus`、`StoredMailPayload` 作为 SeaORM 持久化类型使用，开启：

```toml
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["persistence"] }
```

如果产品要接入 `mail_outbox_component(...)`，开启：

```toml
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["runtime-component"] }
```

`runtime-component` 会启用 `aster_forge_runtime` 和 `aster_forge_tasks/runtime-component`，因为 mail outbox drain 的标准 shutdown 顺序依赖 `background_tasks`。

## Sender

模块：`aster_forge_mail::sender`

主要类型和函数：

- `MailSender`
- `MailDeliveryError`
- `MailSendResult<T>`
- `SmtpMailSender`
- `MemoryMailSender`
- `smtp_sender(settings_provider)`
- `memory_sender()`
- `memory_sender_ref(sender)`
- `send_rendered_with(sender, settings, to, rendered)`
- `DEFAULT_SMTP_SEND_TIMEOUT_SECS`

`SmtpMailSender` 在每次投递前调用 `settings_provider`，因此产品侧可以继续从自己的 runtime config 快照读取最新 SMTP 设置：

```rust
pub fn runtime_sender(runtime_config: Arc<RuntimeConfig>) -> Arc<dyn aster_forge_mail::MailSender> {
    aster_forge_mail::smtp_sender(move || runtime_mail_settings(&runtime_config))
}
```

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
- `MailOutboxClaim`
- `MailSendPolicy`、`MAIL_SEND_DELAY_MAX`
- `MailSupersedeKey`（模块 `aster_forge_mail::supersede`）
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
    ..DispatchStats::default()
});
```

`superseded` 统计 dispatcher 在 claim 前发现同 key 下已有更新行而改成 `superseded` 的行。`next_due_at` 是本轮之后
最早一条 pending/retry 行到期、或 processing 行过期的绝对时间（`tokio::time::Instant`，`MailOutboxDbStore::dispatch_due`
会填），`merge` 取后一轮的值；
它是提示而不是已完成的工作，`is_empty()` 不看它。开启 `runtime-component` 时 `stats.dispatch_iteration()` 把一轮
结果转换成 `aster_forge_tasks::BackgroundTaskDispatchIteration`：有工作为 active，否则为 idle 并带上
`next_due_at`，直接交给 `ScheduledRuntimeTaskGroup::scheduled_with_idle_backoff`：

```rust
runtime.scheduled_with_idle_backoff(
    SystemRuntimeTaskKind::MailOutboxDispatch,
    mail_dispatch_base_interval,     // 例如 30 s
    mail_dispatch_idle_max_interval, // 例如 300 s
    None,
    run_mail_outbox_dispatch,        // 返回产品 outcome，内部保存 DispatchStats
    |outcome| outcome.mail_stats().map_or_else(
        BackgroundTaskDispatchIteration::failed,
        DispatchStats::dispatch_iteration,
    ),
);
```

空闲时等待按 base 翻倍直到 idle 上限，有活立即回到 base，失败等 `max(base, 5 s)`；有延迟发送的行在排队时，
等待缩短到它的到期时间（不低于 base）。跨实例入队唤醒（#99）不在这里：入队行要等调度器下一次醒来，所以 idle
上限决定了空闲后第一封邮件的最坏延迟。

### 延迟与覆盖发送

`MailSendPolicy` 描述一封邮件相对同目的、同收件人其他邮件的调度方式：

- `MailSendPolicy::IMMEDIATE`（默认）：立即到期，不覆盖，与旧行为一致。
- `MailSendPolicy::superseding(delay)`：行在 `delay` 后到期（这是最早可发送时间，实际发送还取决于 dispatcher
  轮询）；入队时把同一 `MailSupersedeKey` 下尚未被 claim 的 pending/retry 行改成 `superseded`。新行到期时间取
  `now + delay` 和被覆盖行最早到期时间中的较早者，所以一串请求的到期时间最多比第一次请求晚 `delay`。
- `MailSendPolicy::new(delay, MailSupersede::{Never, ReplaceUnsent})`：只延迟不覆盖，或显式选择覆盖。

`delay` 上限 `MAIL_SEND_DELAY_MAX`（1 天）由构造函数保证：超限返回 `MailSendDelayTooLong`，超限的策略无法构造。

`MailSupersedeKey::new(purpose, recipient)` 是 `purpose`（outbox 里固定用模板 code）和规范化收件人的 SHA-256 hex
（64 字符）。收件人规范化就是 `aster_forge_validation::email::normalize_email`（trim、ASCII 小写、轻量格式校验），
与产品和 verification cooldown 使用同一个函数，所以大小写和首尾空白不同的地址视为同一收件人；控制字符会被拒绝。
purpose 带长度前缀参与哈希，不同 `(purpose, recipient)` 不会通过挪动字节撞 key。`Debug` 不打印 key 的任何部分：
知道 purpose 的人可以对候选地址求哈希再比对。

覆盖只针对已入队但未发送的邮件；按地址的发送频率限制（cooldown）不在 outbox 里实现，由调用方在入队前通过
verification cooldown 原语判定，匿名流程无论结果都返回同一响应。

### Correlation id

`MailOutboxDispatchContext::correlation_id` 是入队时传入的 `aster_forge_utils::correlation::CorrelationId`。它只用来
把 outbox 投递后写的邮件审计条目和触发它的请求侧审计条目连起来；outbox 不保存 IP、UA 或 actor。重试时保持不变；
被覆盖时，存活的新行带它自己的 id。`MailOutboxDispatchRow::correlation_id()` 默认返回 `None`，自定义 row 实现可覆盖。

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

- 拉取可 claim 的 rows（一行也没有时直接返回，不记任何日志）；
- 对每行执行 claim，claim 回调返回 `MailOutboxClaim::{Claimed(token), Skipped, Superseded}`，`token` 是存储层的 claim
  凭证（`MailOutboxDbStore` 用 `MailOutboxClaimFence`），原样传给 mark sent/retry/failed 回调；
- 成功 claim 后把 row move 给产品传入的 deliver；
- deliver 成功后用 `retry_mark_sent` 尽力标记 sent；
- deliver 失败后按 `MailOutboxRetryPolicy` 决定 retry / failed，并按 `id` 标记状态；
- 调用产品传入的 audit callback，callback 收到轻量 `MailOutboxDispatchContext`；
- 返回统一的 `DispatchStats`。

日志密度遵循「有活动才记」：空轮询零输出；有行的一轮只在结束时打一条 debug 汇总（listed、skipped、claimed、sent、
retried、failed、superseded，不含地址）；投递失败、永久失败、`mark_sent` 0 行和 `mark_sent` 重试耗尽仍逐行
warn/error。`drain_mail_outbox` 自己不打日志，每一轮有活动的 pass 各有一条汇总。

如果产品使用 `aster_forge_db` 的共享 `aster_forge_mail_outbox` 表，优先调用
`MailOutboxDbStore::dispatch_due(...)`，不要直接拼这些 callback。直接接入
`dispatch_mail_outbox(...)` 主要留给非 Forge DB store 或定制 outbox persistence。
这类高级接入仍然由产品侧保留具体 entity/repository、claimable 查询条件、timestamp 计算、
模板渲染、audit 写入和产品错误类型。
dispatcher 不会 clone 完整 row；它只会在 deliver 前捕获 `id`、attempt、template code、收件人地址和可选收件人名称，避免复制可能较大的 payload JSON。

自定义 persistence 的 row 类型只需要实现最小 metadata trait（`aster_forge_db` 的 `MailOutboxMessage` 已实现；
用共享表的产品从 `dispatch_due` 的 `deliver` 回调拿到的就是它，表的 entity 和行结构是 crate 私有的）：

```rust
impl aster_forge_mail::MailOutboxDispatchRow for MyOutboxRow {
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

#### 投递语义：至少一次，重复窗口有界

outbox 是至少一次投递。SMTP 接受邮件之后、`sent` 状态持久化之前的任何中断都会造成重复，有两种情况：

- `DEFAULT_MARK_SENT_RETRY_DELAYS_MS`（0、100、500、2000、5000 ms，约 7.6 秒）里每一次 `mark_sent` 都失败。行保持
  `processing`，dispatcher 记一条 `CRITICAL` error。
- 进程在 SMTP 接受后、`mark_sent` 成功前退出（崩溃、被杀、部署重启）。这种情况没有任何日志。

两种情况下行都保持 `processing`，直到 `processing_stale_secs` 过后才被当作崩溃的 claim 重新领取并再次投递（同 key
下已有更新行时改为 `superseded`，不再投递）。"SMTP 已接受"
与"进程在发送前崩溃"只能靠一次持久写入区分，而这里失败的正是那次写入，所以 Forge 不尝试区分，也不会主动重发。

把窗口压到最小：

- `processing_stale_secs` 要大于 SMTP 发送超时（`DEFAULT_SMTP_SEND_TIMEOUT_SECS`，15 秒）加上 `mark_sent` 重试预算，
  否则仍在正常投递的行会被别的 dispatcher 提前接管。Aster 产品使用 60 秒。
- 接管带 fence：`MailOutboxDbStore` 的 `mark_sent` / `mark_retry` / `mark_failed` 只更新仍属于本次 claim 的行
  （每次 claim 写入的随机 `claim_token`），过期 claim 的迟到结果不会改写新 owner 的状态。
- 运维看到上面的 `CRITICAL` 日志时，对应 `mail_outbox_id` 在过期后可能被再投递一次；进程退出导致的重复没有日志
  可查。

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
- `MailSupersedeKey` 的规范化变体、purpose/收件人隔离、长度边界和非法地址；
- `MailSendPolicy` 延迟上限边界；
- 空轮询零日志、一轮一条汇总、drain 一条汇总（`tests/outbox_logging.rs`）。
- 模板 registry 的变量组生成；
- placeholder 渲染、HTML escape 和 text fallback。

产品测试仍然应该覆盖：

- repository claim fence；
- stale processing reclaim；
- 模板渲染；
- 模板 payload 编解码和业务 URL 生成；
- 审计记录；
- SMTP sender 配置；
- 事务行为。

## 参考项目

- AsterYggdrasil：模板 payload enum、模板渲染、业务 URL 和发信审计 hook 留在产品代码里；sender、dispatch stats、投递失败 decision、重试策略、截断、`mark_sent` 重试、模板 registry、placeholder 渲染和 HTML/text 转换走 Forge。使用 Forge `aster_forge_mail_outbox` 表时，claim/retry/sent/failed 状态机通过 `aster_forge_db::MailOutboxDbStore::dispatch_due(...)` 接入。

## 文本 fallback 与诊断边界

HTML fallback 对忽略标签维护位置索引，不匹配的关闭标签不会反复扫描整个打开标签栈；错误嵌套仍按最近匹配项恢复。SMTP 诊断中的收件人和主题采用转义格式，换行或控制字符不能伪造新的文本日志记录。它不改变邮件正文、实际收件人或 SMTP 接受语义。

Outbox 的严格文本日志回归位于独立 integration binary `tests/outbox_logging.rs`：通过公开 dispatch API 验证 retry/permanent failure 两条路径、完整事件序列、每条 warning 的记录边界及 CR/LF/ESC 转义。与同一 lib 中其他局部 subscriber 的创建/销毁隔离，不降低日志断言或改写生产日志。
