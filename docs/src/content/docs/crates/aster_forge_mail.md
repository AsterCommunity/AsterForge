---
title: "aster_forge_mail"
---

> API 参考：[docs.rs/aster_forge_mail](https://docs.rs/aster_forge_mail)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

SMTP 的 TLS 后端在编译期选定（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)，#166、#163），见下文 Cargo 一节。

`aster_forge_mail` 提供产品无关的邮件基础机械层。它拥有 Aster 产品共享的邮件状态、模板 code 的格式规则和投递控制流，但不拥有具体有哪些模板 code、SMTP 配置 key、产品模板 payload、用户上下文、审计记录或数据库实体。

当前这个 crate 主要覆盖各服务里重复出现的 outbox 投递机制：

- SMTP / sender / 模板配置值的产品无关规范化；
- SMTP runtime settings 模型、默认端口和 readiness 判定；
- 投递计数统计；
- 由产品提供、经过校验的 `MailTemplateCode`，以及 `MailOutboxStatus` 和 `StoredMailPayload`；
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
- 产品希望用注册式方式维护模板变量，并复用 placeholder 替换和 text fallback 生成（HTML escape 直接用 `aster_forge_utils::html::escape_html`）。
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

## 邮件设置类型

源码：`src/config.rs`（模块私有，条目从 crate 根导出）

主要类型：

- `MailConfigError { field: MailConfigField, problem: MailConfigProblem }`
- `MailRuntimeSettings`
- `MailSecurity`（`Plaintext`、`Auto`，`encrypts()`）
- `SmtpHost`、`MailFromAddress`、`MailFromName`、`MailTemplateSubject`、`MailTemplateBody`（#512）
- `SmtpPort`（`Bounded<SmtpPortBounds>`，1 到 65535）
- `DEFAULT_MAIL_SMTP_PORT`
- `DEFAULT_MAIL_SECURITY`（`MailSecurity::Auto`）
- `MAIL_TEMPLATE_MAX_SUBJECT_LEN`
- `MAIL_TEMPLATE_MAX_BODY_LEN`
- `MAIL_FROM_NAME_MAX_LEN`

每个邮件设置是一个类型，实现 `aster_forge_config::system::SettingValue`：产品把设置声明成 `ConfigKey<SmtpHost>` 等（#512），保存时按类型的 `FromStr` 检查并存它的 `Display`，读取时解析成这个类型，`as_str()` / `into_string()` 取出存储的文本。存储形式和原来的 `normalize_*_config_value` 写的完全一样，已有的行原样能解析，升级不会重写。规则：

- `SmtpHost` 会 trim、转小写，空值表示未配置，非空值不能包含空白字符。
- SMTP port 是类型化设置 `SmtpPort`（#505）：`1..=65535` 的整数，按 `get::<u16>()` 使用。产品把端口设置声明成 `aster_forge_config::system::ConfigKey<SmtpPort>`（#512），读取和保存都按这个类型，和其他类型化设置一样：存储的值解析不了时拒绝启动，不会退回默认值。拒绝是 `aster_forge_utils::setting::SettingError`（`SMTP port must be between 1 and 65535`）。
- `MailFromAddress` 会 trim、转小写，空值表示未配置，非空值必须符合 Aster 轻量 email 规则。
- `MailFromName` 会 trim，最长 128 字节。
- 加密开关是 `ConfigKey<aster_forge_utils::setting::Switch>`（boolean 类型的定义，存 `true` / `false`）；原来的 `normalize_mail_security_config_value` 已删除。产品在构造 `MailRuntimeSettings` 时把它映射成 `MailSecurity`（`true` → `Auto`，`false` → `Plaintext`），默认 `DEFAULT_MAIL_SECURITY` 是 `MailSecurity::Auto`。
- `MailTemplateSubject` 会 trim，不能为空，不能包含换行，最长 255 字节。
- `MailTemplateBody`（multiline）会把 CRLF/CR 规范化成 LF，不能为空，最长 64 KiB。

拒绝时返回 `MailConfigError { field, problem }`：`field` 是 `MailConfigField`（`SmtpHost`、`FromAddress`、`FromName`、`TemplateSubject`、`TemplateBody`，`as_str()` 给出 snake_case 标签），`problem` 是 `MailConfigProblem`（`Empty`、`ContainsWhitespace`、`MultipleLines`、`TooLong { max_bytes }`、`InvalidEmail(ValidationError)`，它的 `Display` 就是地址违反的那条规则，例如 `email domain must contain a dot`；分类用 `error.kind()`）。`Display` 只写设置名和规则（如 `invalid mail setting from_name: must be at most 128 bytes`），从不包含取值，也不包含产品的配置 key：key 由 `ConfigKey` 加上，registry 的拒绝是 `ConfigCoreError::InvalidTypedValue`，source 就是这个 `MailConfigError`。`MailConfigError::code()` 给出稳定的指标/日志标签：`<field>.<problem>`（如 `from_address.invalid_email`、`from_name.too_long`），不含量，产品按 `field`/`problem` 分支，用 `code()` 打标签（#986）。

`MailRuntimeSettings` 是发送前的产品无关 SMTP 设置快照：

- `is_configured()` 要求 `smtp_host` 和 `from_address` 非空；
- `is_ready_for_delivery()` 在已配置基础上，要求 `smtp_username` 和 `smtp_password` 同时为空或同时非空（按 trim 后判定）；transport 构造侧用同一 trim 口径决定是否挂凭据，纯空白用户名不会触发认证；
- `security: MailSecurity`：`Plaintext` 不加密连接，没有 TLS 后端的构建也能投递；`Auto` 要求加密（465 用隐式 TLS，其他端口用必需的 STARTTLS），没有 TLS 后端的构建在连接之前就以 `MailDeliveryError::Tls` 失败。`MailSecurity::encrypts()` 返回这个布尔判断；
- `Debug` 是手写的，从不输出密码：有密码（同样按 trim 后判定）时显示 `smtp_password: Some(<redacted>)`，否则显示 `None`，其余字段照常显示。

邮件内容同样不进 `Debug`：`MailMessage` 只显示发件人、收件人和幂等键，主题和正文显示为 `<redacted>`；`RenderedMail` 的主题和正文、`TemplatePlaceholderSet` 的取值（只列出 key）也一样；`StoredMailPayload` 只显示字节数（`StoredMailPayload(<redacted, N bytes>)`），所以 `MailOutboxCreate` 和 `MailOutboxEntry` 的 `Debug` 也不含模板变量。内容里可能有一次性验证码或带令牌的链接，所以 panic、`dbg!` 或 `?value` 日志都不会把它们打出来。

产品侧仍然负责：

- 配置 key（每个设置一个 `ConfigKey`）、默认值、敏感标记和前端 schema；
- 用这些 `ConfigKey` 读取并构造 `MailRuntimeSettings`；
- 是否允许在业务流程中静默跳过未配置 SMTP；
- `MailConfigError` 到产品 API 错误码的映射。

示例：

```rust
use aster_forge_mail::{DEFAULT_MAIL_SECURITY, MailTemplateSubject, SmtpHost};
use aster_forge_utils::setting::Switch;

// src/config/definitions/mail.rs：邮件领域的设置，由 registry（`[.., mail::Mail, ..]`）列出。
use super::Product;

/// 内置的主题：常量，编译期检查（`FromStr` 原样存下的文本才通过）。
const DEFAULT_PASSWORD_RESET_SUBJECT: MailTemplateSubject =
    MailTemplateSubject::from_static("Reset your password");

aster_forge_config::define_config_group! {
    pub group Mail: ConfigGroup<Product>;
    pub const MAIL_SMTP_HOST: SmtpHost = ("mail_smtp_host", SmtpHost::default);
    pub const MAIL_SECURITY: Switch = ("mail_security", || Switch::from(DEFAULT_MAIL_SECURITY.encrypts()));
    pub const PASSWORD_RESET_SUBJECT: MailTemplateSubject =
        ("mail_template_password_reset_subject", || DEFAULT_PASSWORD_RESET_SUBJECT);
}
```

`MailFromName`、`MailTemplateSubject`、`MailTemplateBody` 的内置默认值都用 `from_static` 写成常量（模板正文可以是 `include_str!`，换行要是 `\n`）：放在 `const` 项（或 `const { }` 块）里，不合规则的文本编译不过，不需要运行时解析的辅助函数。只有在常量里求值才在编译期检查。写在 `const fn` 里的调用（比如 `const fn bundled_subject(self)` 的 `match self` 分支里返回 `from_static(..)`），这个函数在运行时被调用时就在运行时求值，不合规则会在启动时 panic，所以每个这样的调用都包一层 `const { }`（或者每个值写成一个 `const` 项）。

```rust
const fn bundled_subject(self) -> MailTemplateSubject {
    match self {
        // 模板文件以换行结尾：在常量里去掉，否则编译不过
        Self::PasswordReset => const {
            MailTemplateSubject::from_static(
                include_str!("mail_templates/password_reset.subject.txt").trim_ascii_end(),
            )
        },
        // ..
    }
}
```

## Cargo

```toml
[dependencies]
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge" }
```

默认 feature 提供 sender、template 和 config normalizer。outbox 表在 `store` 下（入队和读取），dispatcher 在 `runtime-component` 下。

**SMTP TLS 后端在编译期选定**，最多开一个，两个都开是这个 crate 的 `compile_error!`：

| feature | 含义 |
| --- | --- |
| `rustls-aws-lc-rs`（默认） | lettre 的 `tokio1-rustls` + `aws-lc-rs`，webpki 根证书；同时选定 `aster_forge_tls/aws-lc-rs` |
| `native-tls` | 平台 native TLS（lettre 的 `tokio1-native-tls`），系统根证书 |

- 不用 lettre 的 `tokio1-rustls-tls`：它总会带上 ring。rustls 下的根证书固定为 webpki 根（`CertificateStore::WebpkiRoots`，和以前 `rustls-tls` 带的一样），别的 crate 打开 lettre 的 `rustls-native-certs` 也不会改变它。
- 不开任何 TLS feature 也能编译（#163），只能明文投递。`MailSecurity::Auto` 的设置在连接之前就失败，错误是 `MailDeliveryError::Tls`（显示文本固定，`source()` 是写明应开哪个 feature 的 `aster_forge_tls::TlsNotCompiled`，其中 `what` 是 `SMTP encryption (\`mail_security\`)`）。
- 端口 465 用隐式 TLS，其他端口用必需的 STARTTLS（从不退回明文）。TLS 参数由编译进来的那个后端显式构造，不经过 lettre 的 `relay` / `starttls_relay`。
- Forge 和产品都不安装 rustls provider：lettre 直接用它的 feature 选定的那个。
- 不同驱动 crate 可以选不同后端（例如 http 用 rustls、mail 用 native-tls）；rustls provider 是全产品唯一的 aws-lc-rs，Forge 不支持 ring。

共享的 `aster_forge_mail_outbox` 表属于这个 crate（RFC 0001），两个 feature：

```toml
# 跑 migration 的组件（通常是产品主进程）：表的 Forge migration 集合 + 旧表导入
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["migrations"] }
# 只读写表、不跑 migration 的运行时（例如独立 worker）
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["store"] }
```

- `store`：`MailOutboxStore`（`ForgeStore`）、`MailOutboxWake`（入队事务的提交边界唤醒，`TransactionEffects`）、`MailOutboxEntry`、`MailOutboxCreate`、`MailOutboxDraft`、`MailSupersede`、`MailOutboxCreateOutcome`、`DOMAIN`。`MailTemplateCode`、`MailOutboxStatus`、`StoredMailPayload` 的 SeaORM 映射只在这个 feature 下存在，供 crate 私有 entity 使用。读出的 `template_code` 也按 `MailTemplateCode` 的规则校验：表外写入的非法值让列出失败（`Database` 错误），不会以未校验的 code 进入投递。
- `migrations`（隐含 `store`）：`migrations()` 和 `legacy`（冻结的旧 `mail_outbox` builder 与 `legacy::import()`，返回 `aster_forge_db_migration::legacy::LegacyImport`）。只开 `store` 的运行时依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`。
- 两个 feature 都不选数据库 TLS 后端：产品在 `aster_forge_db` 上选一次（`rustls` 或 `native-tls`）。旧的 `persistence` feature 已删除。
- `test-support`（隐含 `store`，仅测试用，只在 `[dev-dependencies]` 里开；`database-container-tests` 隐含它）：这是产品测试唯一的 Forge 测试面（#1001 确认，不改路径/可见性）：outbox 的读取 `MailOutboxStore::find` / `find_latest`（见下）与 `MailOutboxConsumer::dispatch_pass`（在 `runtime-component` 下，见下）、测试 sender 用的 `SmtpFailure::refused` 和 `testing::MemoryMailSender`（`messages()` / `last_message()` 是读已发邮件的唯一方式；`sender()` 返回交给被测代码的 `Arc<dyn MailSender>` 句柄，不读邮件；`memory_sender_ref` 已删除）。`MailOutboxRetryPolicy::delivery_failure_decision` 仍是 crate 私有（`MailOutboxDeliveryFailureDecision`），没有产品测试调用它，所以不导出；真有产品测试需要时再放到 `test-support` 下。`CapturedLogs` 在 `aster_forge_logging::test_support`（不在 mail）。

如果产品要用 `MailOutboxConsumer::component(..)` 把 outbox 接进 runtime，开启：

```toml
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", features = ["runtime-component"] }
```

`runtime-component`（隐含 `store`）是 dispatcher 本身：`MailOutboxConsumer`、`MailOutboxHandler`、`MailOutboxDelivery`、`MailOutboxComponent` 和 store 的 claim / 标记一侧都只在这个 feature 下存在（#605：dispatcher 只能作为组件运行，没有组件就没有能运行它的路径）。dispatcher 的配置、上下文和结果类型（`MailOutboxDispatchConfig`、`MailOutboxDispatchContext`、`MailOutboxDispatchRow`、`DispatchStats`、`MailOutboxRetryPolicy` 和重试常量）也在这里。它会启用 `aster_forge_runtime` 和 `aster_forge_tasks/runtime-component`。只入队、只读的进程开 `store` 就够了。

**能编译但邮件发不出去的组合。** consumer 可以合法地跑在别的进程里，所以下面这些都不是编译错误，部署时要自己保证：

- 所有进程都只开 `store`，或开了 `runtime-component` 却没有一个进程注册 `consumer.component(..)`：行一直到期，没人发；
- 某个角色不注册组件（只读 API 进程）：它入队的邮件要等运行 consumer 的进程下一次轮询（最多 `idle_max_interval`），唤醒不跨进程（#99）；
- 给账号流程或入队路径传了自己造的 `TaskWakeup::default()`，而不是 `consumer.wakeup().clone()`（放进 `MailOutboxWake::new`）：邮件照样发，只是等到下一次轮询。

最早一条到期未发的邮件有多老，是一个可行的健康信号（一次带索引的 `MIN` 查询）；等有产品要用时再加，现在不提供。

## Mail outbox 表

模块：`aster_forge_mail::store`（feature `store`），migration：`aster_forge_mail::migrations()`（feature `migrations`）

`MailOutboxStore` 提供 Aster 产品通用的 mail outbox 持久化状态机。表、crate 私有 entity、store、migration 条目和旧表导入都在这个 crate；产品仍然负责模板 payload enum、模板渲染、发信审计和业务上下文。

```text
aster_forge_mail_outbox
  id                     primary key
  idempotency_key        caller's IdempotencyKey, varchar(191) byte-wise, unique (#232)
  request_digest         SHA-256 of the request, binary(32) (#232)
  template_code          product template code (MailTemplateCode), varchar(64)
  to_address             recipient address
  to_name                optional recipient display name
  payload_json           stored template payload JSON
  status                 pending / processing / retry / sent / failed
  attempt_count
  next_attempt_at
  processing_started_at
  claim_stale_at         the current claim's deadline (#239)
  sent_at
  last_error
  created_at
  updated_at
```

建表和索引由这个 crate 的 migration 集合交付：产品 extend `aster_forge_mail::migrations()`，条目 `com.astercosm.forge.mail/m20261204_000001_mail_outbox` 建出最终形状和全部索引，包括 claim fence 列 `state_version`（`NOT NULL DEFAULT 0`，导入的旧行从 0 开始）、幂等键 `idempotency_key`（`ddl::binary_key`，MySQL 上 `utf8mb4_0900_bin`，唯一索引 `idx_aster_forge_mail_outbox_idempotency_key`）、请求摘要 `request_digest`（`binary(32)`）、最近一次 claim 的实例 `claimed_by`（`ddl::binary_key`，40 字节，可空）和当前 claim 的截止时间 `claim_stale_at`（可空，接管扫描的索引 `idx_aster_forge_mail_outbox_processing` 是 `(status, claim_stale_at, created_at)`）。发布之后的列变更只以新的条目交付。采用之前建过旧表 `mail_outbox` 的产品：旧 migration 改用 `aster_forge_mail::legacy` 的冻结 builder，再追加一条产品 migration 调 `aster_forge_mail::legacy::import().run(manager)`。旧行没有幂等键和请求摘要，导入**不修改旧表**，在拷贝中用 `LegacyImport` 的派生列补上：键 `legacy:<id>` 由数据库计算（`DerivedValue::PrefixedText`），所以若产品已经用某个 `legacy:<id>` 建过行，导入在任何写入之前以 `LegacyImportError::Conflicts` 拒绝；摘要覆盖该行导入时的内容（模板代码、收件人、payload），由 Forge 计算（`DerivedValue::ComputedBytes`，SQLite 没有 SHA-256 函数），在拷贝事务里写入。已发送的行 payload 早已清空，摘要覆盖的就是清空后的 payload。`legacy:` 前缀因此被导入行占用，产品不要用它作键。

`template_code` 按 64 字节建列，正好是 `MailTemplateCode::MAX_BYTES`。历史上建成 32 字节的产品库应在导入之前用已有的产品迁移放宽到 64（AsterDrive 和 AsterYggdrasil 已完成）。

启动接入：

```rust
let ready = run_product_migrations::<Migrator>(
    &db,
    ForgeMigrations::new().extend(aster_forge_mail::migrations()),
    &options,
    clock.clone(),
)
.await?;
let outbox = aster_forge_mail::MailOutboxStore::connect(&ready, instance)?;
```

不跑 migration 的运行时用 `SchemaPreflight::new(&db, clock.clone()).require::<MailOutboxStore>().run().await?` 拿到同样的 `ForgeReady`。store 在启动时建一次，clone 后复用（clone 共享连接池）；没有别的构造函数，entity 不公开。

产品可用的操作：

- `create_in(txn, request, wake)`：唯一的入队入口，每个幂等键只入队一次（#232）。`txn` 是任何 `InTransaction`（#255）：自己持有的事务传 `&txn`，`with_transaction` 回调里直接传 `txn`，在 `AuthConnection` 的事务里先绑定 `let txn = auth.transaction();`（按值返回的 `TransactionRef`，`Copy`，#404）再传 `&txn`；连接池不能编译。`wake` 是事务边界持有的 `MailOutboxWake`：`MailOutboxWake::new(consumer.wakeup().clone())`，作为事务的 `TransactionEffects` 交给 `with_transaction_effects` / `with_transaction_effects_retrying`，或嵌在产品自己的副作用收集器里。邮件随产品的写入一起提交，事务回滚则这行不存在。
  - `wake` 的两种形状（#1035）：调用方事务的 `_in` 流程（`administer_in`、`issue_invitation_in`、`send_email_code_in`）收 `&mut MailOutboxWake`，由持有事务边界的调用方把它放进事务的 effects（直接作为 effects，或嵌在产品自己的收集器里）；Forge 内部的 deferred 流程在 `with_transaction_effects_retrying` 的 effects factory 里为每次尝试新建 wake，闭包从边界拿到 `&mut MailOutboxWake` 再传给 `queue_mail_in`。两种形状是同一条规则：持有事务边界的一方建立 wake 并在边界 `finish` 它，流程只 arm 被交给它的那一个。
  - 没有单独的 `create`：AsterDrive（9 处）和 AsterYggdrasil 的每一处生产入队都已经传入产品事务，因为每封邮件都属于一次业务写入（签发 token、修改邮箱、邀请）；独立的 `create` 只会诱导把邮件和它的写入拆进两个事务。确实没有业务写入的邮件，自己开一个 `with_transaction` 再调用 `create_in`。审计不同：普通审计条目走尽力而为的 `AuditWriter`，它从不加入业务事务；原子审计用 `create_in`（#272）。邮件没有尽力而为的路径，因为每一次入队都属于一次业务写入。
  - `MailOutboxCreate::idempotency_key` 是文本（必填，`String`），标识**一封逻辑邮件**（一次发送）跨重试的身份，不是内容摘要，也不是 `supersede_key`：同一封邮件的每次重试复用同一个 key；重发（新的验证链接、验证码，或任何新事件）是新的一封邮件，用新的 key，配合 `MailSupersede::Unsent` 取代还没发出的旧邮件。不要只用模板 code、收件人或 payload 派生 key——那样重发会得到旧行的 `AlreadyPresent`、永远不再发；也不要在每次尝试时重新生成。推荐的格式是产品自己拼 `<purpose>:<unique>`（`purpose` 是动作名如 `password_reset`，`unique` 是 token hash、业务行 id 或为这一次发送生成一次的随机值；两段都不为空，`purpose` 不含 `:`，`unique` 可以含 `:`，这样按第一个 `:` 可唯一还原），Forge 不提供拼 key 的 helper；`unique` 必须在这封邮件的重试间稳定，在重发时改变。`supersede_key` 由 Forge 内部按 template code + 规范化收件人算出（见下文 #149），产品不写，也不能拿它当逻辑邮件的 key。`create_in` 按 `aster_forge_utils::idempotency_key::IdempotencyKey` 的规则校验 key（1 到 191 字节的可打印 ASCII，不含空格），不合法时在写任何语句之前返回 `MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError)`（#984）；产品只映射这一个 typed error，不用自己构造 `IdempotencyKey`。`legacy:` 前缀留给导入的旧行。账号流程的钩子返回不带 key 的 `MailOutboxDraft`，key、收件地址和 `supersede` 都由 Forge 按流程填写（见 `aster_forge_auth` 文档）。入队由 `create_in` 在写行成功或 `AlreadyPresent` 时 arm `wake`；`wake` 的 `TransactionEffects::finish` 在边界上仅当结果 `may_have_committed()`（已提交或结果未知）时 `notify()`，回滚不唤醒。产品不再在提交后自己调 `notify()`（#1010）。
  - 先是一条 `aster_forge_db::lock::insert_locked`（PostgreSQL 和 SQLite 上是不带目标的 `ON CONFLICT DO NOTHING`，任何唯一键被占都跳过这一行；MySQL 上是 `ON DUPLICATE KEY UPDATE id = id`，不是会吞掉其他错误的 `INSERT IGNORE`）。插入成功后读 store 的时钟、用一条 `UPDATE` 写入三个时间，返回 `MailOutboxCreateOutcome::Created(entry)`：由请求、insert 报告的 id 和写入的时间构造，不回读（#211），与之后读到的行在三个后端上完全相同。
  - 键已被占用时，用加锁读读出那一行，比较请求摘要：相同返回 `AlreadyPresent(entry)`（行的当前状态，可能已 claim、已发送、payload 已清空）；不同返回 `MailOutboxStoreError::IdempotencyConflict`（`Display` 不含任何值）。两种情况都没有写入。插入时键被占、读时行已不在（中间被删除）是可重试的 `Database` 错误（归为 serialization failure），同样没有写入。
  - 请求摘要是 SHA-256，只覆盖邮件内容：template code、收件地址、收件人名和 payload 字节，不含任何时间。它在插入时写入，此后不变，所以行被 retry 推迟 `next_attempt_at` 或发送后清空 payload 都不影响比较。编码带版本标签、字段长度前缀，由测试钉住。
  - 因此事务提交的响应丢失（连接断开，`DbError::CommitOutcomeUnknown`）后用同一个键重试是安全的：要么拿到丢失那次存下的行，要么那次什么都没写、这次入队。重试可以晚很多才发生：键和内容相同就得到 `AlreadyPresent`，存下的行保留第一次的时间。前提是原来的行还在：保留期清理（upkeep）删掉已结束的行之后，同一个键会重新入队，这封邮件会再发一次。重试属于产品的事务重试，因为失败的语句可能已经结束了事务。
- 入队的时间由 store 定（#394）：`MailOutboxCreate` 不带时间，`create_in` 插入之后才读 store 的时钟（D1），在行锁之下用一条 `UPDATE` 把 `created_at`、`updated_at` 和 `next_attempt_at` 都写成这个读数（`Inserted::stamp`），所以入队的邮件立即到期；失败是 `AfterInsert(StampError)`（行已写入，回滚产品事务，绝不提交；`UPDATE` 本身的锁超时、死锁可重试；仍提交的行时间是 Unix epoch，立即到期）。`create_in` 失败或被取消后都要回滚事务，不能提交：停在 insert 和 stamp 之间的创建会留下 epoch 时间的行。插入跳过这一行、按 key 又读不到行时是可重试的 serialization failure：行在中间被删掉，或另一个唯一键冲突（现实中是落后的自增序列：每次尝试让序列前进一位，越过所有已占用的 id 后重试才成功，可能要多次）。
- 时间精度：store 写入的每个时间（入队时间，以及 dispatcher 每次读时钟写入的 claim/sent/retry/failed 时间）都是`Clock` 读数的存储形式：整微秒、不落在闰秒内，这是三个后端都能保存、存法相同的值（闰秒 `23:59:60` 三个后端存法各不相同：SQLite 原样保留，PostgreSQL 存成下一秒，MySQL 直接拒绝）。`create_in` 的返回值、`deliver` 拿到的 claim 后的行和之后的读取结果都相同。
- 时钟：`create_in` 和 dispatcher 读 store 的时钟（`Clock`，#286：构造时从 `ForgeReady` 得到，生成 `ForgeReady` 时传入，没有默认值（#445），测试传包着 `ManualClock` 的句柄；claim、列出、标记和剩余窗口都不加锁读，并写明之后的语句可能等待的锁），读数是`Clock` 读数的存储形式：`TimeSource` 的契约保证读数已是整微秒且不落在闰秒内（`SystemClock` 和 `ManualClock` 把闰秒停在 `23:59:59.999999`），store 不再自己钳制；落在闰秒内的读数（违反契约的自定义时钟）、早于 Unix epoch 或超出上述范围的读数：在 dispatcher 里让这一步以 `MailOutboxStoreError::Clock` 失败，这次读数要写的东西不写入，但这一步之前已提交的写入保留（例如 claim 生效后剩余窗口的读数失败，这封邮件保持 processing，直到被接管）；在 `create_in` 里时钟是插入之后才读的，所以是 `AfterInsert(StampError::Clock(..))`，行已经写入，产品必须回滚事务；亚微秒部分只会被截断，不会失败。claim 截止时间和 retry 时间超过 `LATEST_STORABLE` 时封顶在那里。
- 取代未发出的邮件（#149）：`MailOutboxCreate::supersede` 是 `MailSupersede::Never` 或 `Unsent`（必填）。`Unsent` 时，`create_in` 在同一个事务里经 `aster_forge_db::lock::KeyOrdered`（#543，先读出 id，再按 id 顺序逐行 `UPDATE`，在行锁下重新确认仍未发出）把同一用途（template code）、同一收件人（规范化后的地址）的未发出邮件（pending 或 retry）标成 `MailOutboxStatus::Superseded`：清空 payload、推进 state version（在此之前列出的 claim 会被 fence 挡住）、`updated_at` 写成这次入队的时间；它们不会再被 claim，`count_active` 不计入。用于重发的验证链接或验证码：旧的那封已经作废，不该再发。
  - 收件人按 `aster_forge_validation::email::NormalizedEmail` 规范化后比较，大小写和 Unicode 写法不同的同一地址算一个收件人。Forge 把 template code 和规范化地址的 SHA-256（编码带版本标签 `com.astercosm.forge.mail/outbox-supersede/v1`、字段长度前缀，由测试钉住）存进 `supersede_key`，产品不写这一列；`Never` 的邮件这一列为空，永远不会被取代。`Unsent` 而地址无法规范化时拒绝入队：`InvalidEntry { field: RecipientAddress, problem: MailOutboxFieldProblem::NotAnEmailAddress }`，什么都不写，错误不带地址。
  - 已经被 claim 的邮件不会被撤回：两封都可能发出（投递本来就是至少一次）。重试创建（同一幂等键，`AlreadyPresent`）不取代任何邮件。
  - "只留最新一封"只在调用方串行化同一收件人的入队时严格成立，账号流程在账号锁下入队就是这样；两个并发入队各自提交前看不到对方时，两封都可能留下。
  - 取代的行数在 DEBUG 记一条（新行的 id 和数量），不含地址。
- `count_active()`：统计 pending/retry row（不含 superseded）。
- `upkeep(&settings, &retention)`（feature `runtime-component`，#706）：保留期（#749）。一个 scheduled task，产品注册进 leased group；每次运行读产品配置里的保留期（`RetentionDays`，0 表示永久保留，读不出来也按永久），最多删 10,000 行。删除本身（`MailOutboxRetention::delete_expired`，只在 `test-support` 下导出给测试）：删除已结束（sent、failed、superseded）且结束时间（`updated_at`，最后一次标记写入）早于 store 时钟读数减 `retention` 的行，按 id 从小到大，返回删除的行数；pending、retry、processing 行不论多旧都不删。payload 在行结束时就已清空，保留期只限定剩下的元数据（收件人、template code、投递信息）留多久。保留期的默认值是产品 key 的默认值（常用 90 天）。超出一次运行预算的积压留给之后的运行。删除经 `KeyOrdered`（#543）分批进行，每批最多 256 行、一个事务：先读出 id，再按 id 顺序逐行删除，跳过别的事务持有的行（`SKIP LOCKED`，留给下一个 tick）；某批读到的行少于所要（没有剩下的）、某批一行都没删（另一个清理持有它们）或预算用完时结束。PostgreSQL 和 MySQL 上从不等待产品事务、从不锁范围；SQLite 上每批以 `BEGIN IMMEDIATE` 开始，像其他写入一样等写锁，不会跳过任何行。保留期往前越过 Unix epoch 时什么都不删。
- 测试读取（feature `test-support`）：生产代码只经过意图 API 读 outbox，产品测试需要检查流程入队了什么、dispatch 之后行变成什么样，不必再用 SQL 读表。两者都经 store 的连接、在事务外读，返回和其他路径相同的 `MailOutboxEntry`：
  - `find(id)`：这一行的当前状态（`status`、`attempt_count`、`last_error`，sent/failed 之后 `payload_json` 是 `StoredMailPayload::CLEARED_JSON`），没有这一行是 `None`。
  - `find_latest(&[MailTemplateCode])`：这些 code 里最近入队的一行（id 最大），不按状态过滤；没有匹配或传空切片是 `None`。测试从它取刚入队的验证链接或邀请；自己检查 `status` / `payload_json`，这样已经发出（payload 已清空）的邮件不会被误当成更早的 pending 行。
  - 产品自己的 `deliver` 无法渲染的行（产品不发送的合法 code、无法解码的 payload）照常用 `create_in` 入队：`create_in` 接受任何合法的 `MailTemplateCode` 和任意 payload 文本，不需要另一个插入入口。
- **发送：`MailOutboxConsumer`（#452、#100）**。它只作为自己的 runtime 组件运行（`consumer.component(config, after)`，见下文 Runtime Component）：它的 `TaskConsumer` 实现是 crate 私有的，不能放进产品自己的 `BackgroundTaskComponent` 组（那样没有 drain，组件名也不是 `MAIL_OUTBOX_COMPONENT`）；测试用 `task_consumer()`（feature `test-support`）单步 claim / execute：并发上限内同时发送多封、入队后被唤醒、空闲时按退避轮询，关机时两段式排空。`MailOutboxConsumer::new(store, config, handler)`：`handler` 是产品的 `MailOutboxHandler`（`sender()`、`deliver`、`on_sent`、`on_failed`，以及可选的 `concurrency()`、`poll_interval()`、`idle_max_interval()`，默认 4、30 秒、5 分钟，每次 claim 和空闲等待时重新读取，所以可以来自运行时设置）。consumer 自己持有唤醒句柄 `consumer.wakeup()`（`TaskWakeup`）；产品把它的克隆交给 `MailOutboxWake::new`，作为入队事务的 `TransactionEffects`。`create_in` arm 它，边界在提交成功或结果未知时 notify，回滚不唤醒（#1010）；账号流程同理：另造的 `TaskWakeup::default()` 能编译，但唤醒不了任何东西，邮件要等下一次轮询。唤醒只是优化：轮询总能找到所有到期的行，唤醒也到不了别的进程（跨实例唤醒是 #99）。
  - 每封邮件约两次往返：claim 是一条带 fence 的 `UPDATE`，结果标记再一条；一批列出共用一次 `SELECT`。
  - claim 了但还没开始的行（runner 停止或没有空位时）立即释放：一个立即到期的 retry 标记，`attempt_count` 不变。已经开始的发送不会在关机时取消，它在发送超时内结束。
  - `drain()` 在关机时一轮接一轮地发送到期的行，直到某一轮什么都没 claim 或跑满 `drain_max_rounds` 轮（每轮列出最多 `batch_size` 行，逐行 claim、发送）。产品测试要逐轮推进时用 `dispatch_pass()`（feature `test-support`，只放进 dev-dependencies）；生产只用 consumer 的 runner。claim 一批时中途某条 claim 失败，这批已经 claim 到的行立即释放（立即到期，`attempt_count` 和 `last_error` 不变），不会白等整个窗口。
  - 时间来源是 store 的时钟：构造 store 的 `ForgeReady` 带的时钟（生成 `ForgeReady` 时传入，测试传包着 `ManualClock` 的句柄），dispatcher 不接收时钟参数（#286）。
  - 列出、每次 claim、每次 sent/retry/failed 标记都在执行时读取它。claim 是一条语句（#452），时钟在它之前读：语句生效前的延迟（等连接池，或等同一行别的 claim/标记的单语句写入）是 claim 窗口里损失的时间，claim 时间和截止时间都从这次读数算。
  - claim 结果带着截止时间。就在发送之前，dispatcher 再读一次时钟，算出窗口剩余（截止时间 − 这次读数，已过则为 0）：claim 之后、发送之前的任何耽搁（runner 先 claim 一批再逐行执行、等连接池、等锁）都算进去。剩余不够“发送超时 + `mark_sent` 各次重试延迟 + 一半的 `MAIL_OUTBOX_TAKEOVER_MARGIN`（留给节点之间的时钟偏差）”，dispatcher 就不开始 `deliver`，而是释放这次 claim、不发送：写一个立即到期的 retry 标记，`attempt_count` 不变，错误说明原因，计入 `DispatchStats::retried`。另一半 margin 留给 claim 自己的语句。所以延迟只会让 claim 被释放，接管永远不会和发送竞争。runner 没开始执行的 claim（停止时）释放时 `last_error` 保持不变。
  - 到期条件是 `next_attempt_at <= now`；claim 写入截止时间 `claim_stale_at = now + config.processing_stale(sender.send_timeout())`（认领这一行的 dispatcher 自己的窗口），processing 行在 `claim_stale_at <= now` 时可被接管；retry 时间从同一时钟算起。
  - 测试给 `ForgeReady` 注入 `ManualClock`、在每轮之前设定时间，即可在“恰好到期”和“恰好可接管”处做确定性断言。时钟往回走（NTP 跳变、虚拟机迁移）时，比较的都是存储的时间戳，只会推迟：retry 行不会提前 claim，processing 行不会提前被接管；窗口剩余为负时按 0 计。
- claim 和标记以行上的 `state_version` 为 fence（#204）。每次 claim 和每次 sent/retry/failed 标记都在同一条条件 `UPDATE` 里把版本推进一格，并且只在行仍是自己读到的版本时才写：
  - claim 只在行仍可 claim、且自列出以来没被改过时成功，所以 `deliver` 和 hook 拿到的是 claim 之后的行（`Processing`、当前的 `attempt_count`），不是列出时的快照。列出之后被别的 dispatcher 处理过的行，这一轮直接跳过。
  - 标记（包括 `mark_sent` 的每次重试）只在行仍带着本次 claim 的版本时才写。claim 过期后被别的 dispatcher 接管时，旧 claim 的标记一行都不写，接管者的结果保留；把它计入 `DispatchStats::claims_lost`，不调用 `on_sent` / `on_failed`。
  - 选版本号而不是 `processing_started_at` 做 fence：整数比较在三种数据库上都精确，不依赖时钟单调或时间精度；同一个版本号还证明了 claim 到的行就是列出的那一行。
- **接管窗口由 sender 的发送超时派生（#239）**：发送超时只有一个，归 sender 所有：`MailSender::send_timeout()` 返回 `MailSendTimeout`（`SmtpMailSender::new(settings_provider, timeout)` 构造时给定，测试用的 `testing::MemoryMailSender` 是 `MailSendTimeout::DEFAULT`）。`MailOutboxDispatchConfig::new(batch_size, drain_max_rounds, retry_policy)` 没有时间参数，是返回 `Result<Self, MailOutboxDispatchConfigError>` 的 `const fn`：`batch_size == 0`（每轮列出 0 行，投递和 drain 静默饿死）返回 `ZeroBatchSize`，`drain_max_rounds == 0`（关机 drain 什么都不发）返回 `ZeroDrainRounds`；`batch_size`、`drain_max_rounds` 和 `mark_sent_retry_delays_ms` 字段私有（`retry_policy` 仍公开，它自己的构造函数已校验），启动时构造一次，非法值让启动失败。`mark_sent` 重试延迟默认 `DEFAULT_MARK_SENT_RETRY_DELAYS_MS`，用 `mark_sent_retry_delays_ms(delays)` 替换；延迟总和最多 5 分钟（300,000 ms），超过（含饱和溢出）返回 `MarkSentRetriesTooLong { max_ms: 300_000 }`。dispatcher 给每次 `deliver`（渲染加 SMTP 发送）套上 sender 的发送超时，超时即放弃（future 被 drop），按一次失败的投递处理，错误为 `mail delivery timed out after <n> ms`。接管窗口 `processing_stale(send_timeout)` = 发送超时 + `mark_sent_retry_delays_ms` 之和 + `MAIL_OUTBOX_TAKEOVER_MARGIN`（60 秒，覆盖 claim/标记语句本身的耗时和 dispatcher 节点之间的时钟偏差）。到窗口结束时，第一个 dispatcher 要么已经标记了这一行，要么已经放弃投递，所以慢 SMTP 不会再造成接管时的重复投递。每次 claim 把自己的截止时间写进 `claim_stale_at`（claim 时间 + 认领者自己 sender 的接管窗口），processing 行在 `claim_stale_at <= now` 后才能被接管：决定窗口的是认领者，不是接管者，发送超时更短的实例不会抢走超时更长的实例还在发送的行。从旧表导入、仍是 processing 的行没有截止时间（它的 dispatcher 在硬切换前已停止），第一次 dispatch 立即可以 claim。dispatch 用的 sender 就是投递用的 sender（`MailOutboxDelivery::send` 只能经它发送），所以限定投递的超时和窗口用的超时是同一个值。`MailOutboxDelivery::send` 成功后，这次尝试就算已发送：之后 `deliver` 返回错误或超时，dispatcher 仍走 `mark_sent`，不会安排一次再发一遍的重试。
- **至少一次投递**：SMTP 没有幂等，邮件流只能在“至少一次”和“至多一次”之间选；验证码和重置密码邮件不能丢，所以是至少一次，重复投递不需要崩溃也会发生：SMTP 服务器可能已经接受了邮件，而本地发送失败或超时（RFC 5321 §4.5.3.2.6），重试会再发一次；dispatcher 在写下 `sent` 之前崩溃（或 `mark_sent` 的重试全部失败）时，接管者也会再投递一次。每封 outbox 邮件带稳定的 `Message-ID`（见 Sender），按 `Message-ID` 去重的服务器和客户端可以把副本显示成同一封邮件；这不保证重复无害，不去重的客户端仍会显示两封。
- **`claimed_by`（#239）**：每次 claim 在同一条 `UPDATE` 里写入当前进程的 runtime id，只给运维看（`MailOutboxEntry::claimed_by`，管理界面用来找出投递或失败的实例）。它从不参与 fence，也不出现在任何 `WHERE` 里：同一实例两次 claim（自己接管自己过期的 claim）靠版本号区分。sent/retry/failed 标记保留它，记录最后处理这一行的实例。runtime id 由产品在构造 store 时传入：`MailOutboxStore::connect(&ready, instance)`，`instance` 是进程启动时 `aster_forge_utils::id::RuntimeId::generate()` 生成一次的值，与 runtime lease 和 `LeasedScheduledRuntimeConfig` 用的是同一个（格式 `runtime-` 加 32 位小写十六进制）。

`deliver` 收到 `MailOutboxDelivery<MailOutboxEntry>`：`delivery.row()` 是 claim 之后的 `MailOutboxEntry`（普通 DTO，实现 `MailOutboxDispatchRow`），产品据此渲染，再调用 `delivery.send(&settings, rendered)` 发给这一行的收件人。`deliver` 返回 `Result<(), E>`，`Ok` 本身不代表成功；成功与否只看这一次 claim 自己的发送记录：dispatcher 为每次 claim 新建一个记录槽，自己持有一份句柄，另一份只在这次 claim 的 `MailOutboxDelivery` 里，只有它的 `send` 成功后会写入（`MailOutboxDelivery` 只有 dispatcher 能创建，不能 clone，`send` 消费它）。dispatcher 在 `deliver` 结束后（正常返回、返回错误或超时）读自己的槽并在同一步把它关闭（这一轮 dispatch 在 `deliver` 运行时被取消或 panic 展开，dispatcher 持有的句柄在 drop 时也会关闭它）：有记录就是已发送；没有记录而 `deliver` 返回 `Ok(())` 是一次失败的投递；没有记录且出错或超时走原来的失败路径。产品存下的任何值都替代不了它。槽关闭之后，这次 claim 的 delivery 再也不能开始发送：留到下一行再 `send` 的 delivery，或者被 move 进 `tokio::spawn`、在发送超时之后才发送的 delivery，都返回 `MailDeliveryError::ClaimEnded`，什么也不发，所以既不会重复投递已经重新到期的行，也写不进别的 claim 的槽。已经开始的发送无法撤回：它在 dispatcher 放弃之后才完成时，邮件已经发出，而这次尝试按失败计，重试会再发一次（仍是至少一次投递）。所以 `deliver` 没有发送就返回 `Ok(())` 是一次失败的投递，错误为 `mail outbox delivery returned without sending the mail`，这一行不会被标记为已发送；每封 outbox 邮件都带这一行的幂等键和稳定的 `Message-ID`，产品无法漏传。发送的主题交给 `on_sent`。`on_sent` / `on_failed` 收到轻量的 `MailOutboxDispatchContext`。它带着这一行的 `idempotency_key`（#158），每次尝试都相同：这是入队请求和这封邮件审计条目之间的关联。产品在同一事件里用同一个 `<purpose>:<unique>` 方案关联这封邮件的 key 和审计条目（例如把 `idempotency_key` 记在"邮件已发送""投递失败"条目的 details 里，或用同一 `<purpose>:<unique>` 作为审计 key），管理界面据此把两条关联起来；outbox 不存 IP、user agent 或操作者。取代别人的邮件有自己的键；导入的 legacy 行是 `legacy:<id>`。

```rust
struct ProductMail { state: AppState }

impl aster_forge_mail::MailOutboxHandler for ProductMail {
    type Error = AppError;

    fn sender(&self) -> Arc<dyn MailSender> {
        self.state.mail_sender().clone()
    }

    async fn deliver(&self, delivery: MailOutboxDelivery<MailOutboxEntry>) -> Result<(), AppError> {
        let config = self.state.runtime_config();
        let rendered = render_outbox_mail(config, delivery.row())?;
        delivery.send(&runtime_mail_settings(config), rendered).await?;
        Ok(())
    }

    async fn on_sent(&self, context: MailOutboxDispatchContext, attempt_count: i32, subject: String) {
        /* 审计 */
    }

    async fn on_failed(&self, context: MailOutboxDispatchContext, attempt_count: i32, error: String) {
        /* 审计 */
    }
}

// 1. handler（上面）；2. consumer，它自己持有 wakeup；
let consumer = MailOutboxConsumer::new(
    stores.mail_outbox.clone(),
    MAIL_OUTBOX_DISPATCH_CONFIG,
    ProductMail { state: state.clone() },
);
// 入队事务的 MailOutboxWake 由它构造（账号流程 #602 也拿这个句柄）：
let mail_wakeup = consumer.wakeup().clone();
// 3. 注册组件：Forge 运行 runner，服务停止时停止 claim，关机时在 `after` 里的组件之后 drain。
AsterRuntime::builder()
    // ..
    .component(consumer.component(consumer_config, &[BACKGROUND_TASKS_COMPONENT]))
    // ..
```

没有第四步：runner、它的取消 token、状态和关机 drain 都在组件里（#605）。`drain()` 是 crate 私有的，只由组件的关机阶段调用。

错误是 `MailOutboxStoreError`：`InvalidEntry { field, problem }`（`MailOutboxField`（收件地址、收件人名称）× `MailOutboxFieldProblem`：空值、超长；模板 code 由类型保证，不会在这里出错；请求没有触达数据库，原样重试结果相同）、`InvalidIdempotencyKey(IdempotencyKeyError)`（幂等键文本不合 `IdempotencyKey` 规则，同样什么都没写）、`IdempotencyConflict`、`Clock(TimestampProblem)`（dispatch 时钟读数无法存储，读它的那一步什么都没写）、`AfterInsert(StampError)`（入队的行已写入，之后写时间失败：读数无法存储或 `UPDATE` 失败，产品回滚事务）和 `Database(DbError)`（`DbError` 连同重试分类作为 source，驱动文本不进 `Display`、`Debug` 和链，与 `AuditLogStoreError` 同形）。`MailOutboxConsumer` 的 `drain()`、`dispatch_pass()` 和 runner 的 claim/执行都以它报错；产品 `deliver` 的错误只在 DEBUG 级转义记录，不存储。

## Sender

源码：`src/sender.rs`（模块私有，条目从 crate 根导出）

主要类型和函数：

- `MailSender`
- `MailSendTimeout`、`MailSendTimeoutError`
- `MailDeliveryError`、`MailSettingsProblem`、`MailAddressRole`
- `SmtpFailure`、`SmtpFailureKind`
- `MailSendResult<T>`
- `SmtpMailSender`
- `smtp_sender(settings_provider, timeout)`
- `send_rendered_with(sender, settings, to, rendered)`
- `testing::MemoryMailSender`（feature `test-support`，只放在 `[dev-dependencies]`）

测试用的内存 sender 在 `testing` 模块（#615）。它是一个可以廉价 clone 的句柄，clone 共享同一个消息列表：测试留一份读 `messages()` / `last_message()`，把 `mailbox.sender()`（一个 `Arc<dyn MailSender>`）交给被测代码，不需要 downcast。`MailSender` 没有 `as_any`，生产实现也不用为测试提供任何钩子；原来生产构建里公开的 `memory_sender()`、`memory_sender_ref()` 和根路径的 `MemoryMailSender` 已删除。产品测试的迁移：`let mailbox = MemoryMailSender::default();` 把 `mailbox.sender()` 放进 state，原来 `memory_sender_ref(&state.mail_sender).unwrap().last_message()` 改成 `mailbox.last_message()`。

`MailSender` 除了 `send` 还要求 `send_timeout()`：经这个 sender 的一次投递最长可以运行多久。outbox dispatcher 超过它就放弃投递，并从它派生接管窗口（#239）。它是必填、没有默认值（#986）：默认值可能让实际跑得比超时更久的 sender 认领一个盖不住它的窗口；没有别的选择的 sender 用 `MailSendTimeout::DEFAULT`（15 秒）。`MailSendTimeout::new(duration)` 在构造时校验：为零返回 `MailSendTimeoutError::Zero`，超过 `MailSendTimeout::MAX`（1 小时）返回 `MailSendTimeoutError::TooLong { max_secs }`；启动时构造一次，非法值让启动失败。`MailSendTimeout::DEFAULT` 是 15 秒。

只有 Forge 的 SMTP sender 会产生 `MailDeliveryError::Smtp`、`InvalidAddress` 和 `Message`（它们的载荷没有公开构造函数）。测试里代替服务器的 sender 返回 `Smtp(SmtpFailure::refused(code).expect("a 4yz or 5yz code"))`（feature `test-support`）。产品自己实现的生产 sender 只能返回 `NotConfigured` 或 `TimedOut`，outbox 都会重试；它目前无法报告永久拒绝，等真的出现这种 sender 时再给 Forge 加变体，不预先提供公开构造函数。

`SmtpMailSender::new(settings_provider, timeout)` 是唯一的构造函数，在每次投递前调用 `settings_provider`，因此产品侧可以继续从自己的 runtime config 快照读取最新 SMTP 设置：

```rust
pub fn runtime_sender(runtime_config: Arc<RuntimeConfig>) -> Arc<dyn aster_forge_mail::MailSender> {
    aster_forge_mail::smtp_sender(
        move || runtime_mail_settings(&runtime_config),
        aster_forge_mail::MailSendTimeout::DEFAULT,
    )
}
```

`send_rendered_with` 用于直接发送（不经 outbox，例如测试邮件）：把 `RenderedMail` 和 `MailRuntimeSettings` 中的 sender identity 组装成 `MailMessage`（不带幂等键），再交给传入的 sender。投递 outbox 行不用它，而是用 `MailOutboxDelivery::send`，组装方式相同，只是带上这一行的幂等键。

**稳定的 `Message-ID`（#239）**：`MailMessage::idempotency_key` 有值时，`MailMessage::message_id()` 返回 `<h@domain>`，`domain` 是发件地址的域名，`h` 是标签、发件地址和幂等键（各带长度前缀）的 SHA-256 小写十六进制。同一 outbox 行的每次投递得到同一个 id，前提是发件地址不变：运行时设置在每次发送时读取，发件地址改了之后的重投会得到不同的 id。发件地址参与哈希，所以完整发件地址不同的发件方即使共用域名也得到不同的 id；但两个产品用同一个完整发件地址发信时，相同的键会得到相同的 id：给每个产品不同的完整发件地址，或者让各产品的键不可能重合（例如按产品加键前缀）。`SmtpMailSender` 把它写进 `Message-ID` 头；没有键（直接发送）时不设置，由中继补上自己的，和以前一样。outbox 投递经 `MailOutboxDelivery::send` 发送，键由类型保证一定带上。自己实现 `MailSender` 的产品应同样使用 `message_id()`。产品侧仍然负责把 `MailDeliveryError` 映射成自己的错误类型。

**`MailDeliveryError` 是类型化的（#307）**：每个变体的 `Display` 都是固定文本，最多带一个 SMTP 回复码或超时毫秒数，从不包含收件地址、主题或服务器回复原文，所以可以直接写日志、写进 outbox 的 `last_error`、作为产品错误的消息：

| 变体 | 含义 | `is_permanent()` |
| --- | --- | --- |
| `NotConfigured(MailSettingsProblem)` | 设置还不能发信：`Missing`（SMTP host 或发件地址为空）、`PartialCredentials`（用户名和密码只设了一个） | 否 |
| `InvalidAddress { role, source }` | 某个地址解析失败；`role` 是 `MailAddressRole::Sender` / `Recipient`，`source` 是 `MailAddressParseError`（固定文本，不含地址） | 收件地址是，发件地址否 |
| `Message(MailMessageBuildError)` | 组装邮件失败 | 否 |
| `Smtp(SmtpFailure)` | SMTP 交互失败，或为它构造 TLS 参数失败 | 只有 `SmtpFailureKind::Permanent` 是 |
| `TimedOut { timeout }` | 超过发送超时被放弃；服务器可能已经收下 | 否 |
| `Tls(TlsNotCompiled)` | 设置要求 TLS，但构建没有 SMTP TLS 后端 | 否 |
| `ClaimEnded` | outbox delivery 在 claim 结束后才发送，什么都没发 | 否 |
| `NotSent` | outbox 的 `deliver` 没有发送就结束（返回 `Ok(())` 或产品自己的错误）；只有 dispatcher 产生它 | 否 |

`SmtpFailure` 只保存 `kind()` 和 `reply_code()`（R4）：分类时读一次 lettre 的错误（回复码和超时、TLS 标志）后就丢弃它，因为它带着服务器回复原文，可能回显地址；所以 `Display` 和 `Debug` 只显示这两项，没有 `source()`，也没有交出服务器原文的访问器。`SmtpFailure` 是 `Copy`、`Eq`。分类只看 lettre 自己的信号，不匹配回复文本：有回复码时，530 / 534 / 535 / 538（RFC 4954 的认证失败）是 `Authentication`，其余 5yz 是 `Permanent`，4yz 是 `Transient`；没有回复码时按 lettre 的标志分为 `Timeout`、`Tls`、`Protocol`（回复无法解析或客户端错误）和 `Connection`。认证失败虽然是 5yz，但改好设置后同一封邮件就能发出，所以不算永久失败。

产品测试里代替服务器的 `MailSender` 用 `SmtpFailure::refused(reply_code)`（feature `test-support`，只在 `[dev-dependencies]` 里开）构造拒绝：它走同一个分类规则，`kind()`、`reply_code()`、`Display`、`is_permanent()` 和 outbox 的重试/失败决定都和服务器以同一回复码拒绝时完全一样（两者 `==`）；不是拒绝的回复码（400–599 之外，或第二位大于 5）返回 `None`。例如永久失败是 `Err(MailDeliveryError::Smtp(SmtpFailure::refused(550).expect("5yz")))`，测试不必（也不能）构造 `InvalidAddress`。

公开类型里没有 lettre 的类型（lettre 升级大版本不会变成 Forge 的 breaking change）：`MailAddressParseError` 和 `MailMessageBuildError` 只能由 Forge 构造，`Display` 是固定文本，lettre 给出的原因（固定文本，不含地址）只作为它们的 `source()`，所以按 R6 记录的错误链仍然带着它。

`is_permanent()` 是这个 crate 唯一的分类方法，只陈述事实：同一封邮件再发一次也会同样失败。要不要重试由调用方决定；outbox 对永久失败立即标记 failed，其余失败按退避重试，直到用完尝试次数。

```rust
fn map_mail_delivery_error(error: aster_forge_mail::MailDeliveryError) -> AsterError {
    use aster_forge_mail::MailDeliveryError;
    match &error {
        MailDeliveryError::NotConfigured(_) | MailDeliveryError::Tls(_) => {
            AsterError::mail_not_configured(error.to_string())
        }
        MailDeliveryError::InvalidAddress { .. } => AsterError::validation_error(error.to_string()),
        MailDeliveryError::Message(_)
        | MailDeliveryError::Smtp(_)
        | MailDeliveryError::TimedOut { .. }
        | MailDeliveryError::ClaimEnded
        | MailDeliveryError::NotSent => AsterError::mail_delivery_failed(error.to_string()),
    }
}
```

## Outbox

源码：`src/outbox.rs`（模块私有，条目从 crate 根导出）

主要类型和函数：

- `MailTemplateCode`、`MailOutboxStatus`、`StoredMailPayload`（默认；SeaORM 映射在 `store` 下）
- dispatcher 一侧，feature `runtime-component`（见上文）：
  - `MailOutboxConsumer<H>`、`MailOutboxHandler`、`MailOutboxClaimed`、`MailOutboxDelivery<R>`、`MailOutboxComponent<H>`
  - `MailOutboxDispatchConfig`、`MailOutboxDispatchConfigError`、`MailOutboxDispatchContext`、`MailOutboxDispatchRow`、`DispatchStats`
  - `MailOutboxRetryPolicy`、`MailOutboxRetryPolicyError`、`DEFAULT_ERROR_MAX_LEN`、`DEFAULT_MARK_SENT_RETRY_DELAYS_MS`、`MAIL_OUTBOX_TAKEOVER_MARGIN`
  - `retry_delay_secs(attempt_count)`、`MailOutboxRetryPolicy::truncate_error(error)`（按 `max_error_len` 个字符截断，NUL 换成 U+FFFD，经 `aster_forge_utils::text::FreeText`，#713）

`MailTemplateCode` 是产品自己的模板 code（#181）。Forge 不列举有哪些邮件：哪些 code 存在由产品决定（产品自己的 enum 或常量），Forge 只保证 code 能在三种数据库上原样存进 `template_code` 并读回：

- 1 到 64（`MailTemplateCode::MAX_BYTES`）字节，等于列宽；
- 小写 ASCII 字母开头，后面只有小写 ASCII 字母、数字和 `_`（snake_case，例如 `password_reset`）。

只用 ASCII，64 字节的上限在按字符计数的 PostgreSQL / MySQL `varchar(64)` 上也精确；只用小写，MySQL 默认大小写不敏感的排序规则下不会有两个 code 比较相等；不允许空白、标点和控制字符，存储值保持可读，也能安全地用作日志字段和指标 label。

```rust
use aster_forge_mail::{MailOutboxFieldProblem, MailTemplateCode};

// 字面量在编译期校验：非法的 const 无法编译。
const PASSWORD_RESET: MailTemplateCode = MailTemplateCode::new("password_reset");

// 运行时输入用 parse，违反的规则以 MailOutboxFieldProblem 返回，错误里不带输入本身。
assert_eq!(
    MailTemplateCode::parse("Password-Reset"),
    Err(MailOutboxFieldProblem::InvalidStart),
);
```

违反规则时的 `MailOutboxFieldProblem`：`Empty`、`TooLong { max_bytes: 64 }`、`InvalidStart`、`InvalidCharacter`。code 应是产品的静态常量，不要从用户输入或其他无界的值构造（它会成为指标 label）。`MailTemplateCode` 内部是 `Cow<'static, str>`（`new` 借静态字面量，`parse` 拥有运行时的值），所以是 `Clone`、不是 `Copy`：`const fn code(self) -> MailTemplateCode` 每次调用构造一个新值（借用字面量，不复制文本），比较和哈希借用它（#986）。今天两个产品存储的 code（`register_activation`、`password_reset`、`user_invitation` 等）都满足这些规则，已有行无需迁移。

产品仍然维护自己的 payload enum、模板文件、链接构造、变量列表和渲染分支。模板目录（`MailTemplateDefinition::code`）用的也是同一个 `MailTemplateCode`，所以注册的模板和 outbox 里存的 code 是同一个类型。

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

`claims_lost` 统计 sent/retry/failed 标记什么都没写（行已不带本次 claim 的 fence）的行。通常是 claim 已被别的 dispatcher 接管；但 `mark_sent` 第一次其实已提交、只是结果丢失时，带原 fence 的重试也返回 `ClaimLost` 并计入这里（行已经是 `Sent`，没有接管）。它既不是接管次数，也不是投递失败次数。

`MailOutboxRetryPolicy::new(max_attempts, max_error_len)` 在构造时校验：`max_attempts` 小于 1（零或负数，等于关闭全部重试、让一切失败在第一次瞬时错误就终态化）返回 `MailOutboxRetryPolicyError::NoAttempts`，`max_error_len` 为 0（每条失败行的 `last_error` 都会是空串，排障信息静默消失）返回 `MailOutboxRetryPolicyError::NoErrorLength`；启动时构造一次，非法值让启动失败。`MailOutboxRetryPolicy`（`MailOutboxDispatchConfig` 的一部分）决定一次失败的投递之后怎么办，决定本身在 dispatcher 内部，不对产品公开：`error.is_permanent()`（SMTP 永久拒收、收件地址无法解析）时立即永久失败，不管还剩几次尝试；SMTP 5yz 里 530、534、535、538 四个登录类回复是 `Authentication`，算暂时性失败、按退避重试（运维修好 SMTP 设置后自然恢复），不算永久拒收；其余失败在 attempt count 达到 `max_attempts` 之前都按退避重试（`retry_delay_secs`，上限 30 分钟）。存下的错误是错误的固定 `Display`（类型加回复码，例如 `the SMTP server refused the mail permanently (reply 550)`），再按 `max_error_len` 个字符截断、NUL 换成 U+FFFD（`MailOutboxRetryPolicy::truncate_error`，#713）。邮件未配置（`MailDeliveryError::NotConfigured`）按暂时性失败处理：每一行照常重试、用完尝试次数后永久失败；产品知道邮件关闭时把 consumer 暂停（`MailOutboxHandler::concurrency()` 返回 0），行就会等着而不消耗尝试次数。

### Dispatch Loop

`MailOutboxConsumer` 每 claim 到一行，按同一套规则处理（runner 和 `drain`（以及测试用的 `dispatch_pass`）共用这段代码和同一组存储/产品接口，crate 私有）：

- 发送前重新计算的窗口剩余不够发送超时、`mark_sent` 重试延迟和一半 margin 时不投递，释放这次 claim（`attempt_count` 不变、延迟 0）；
- 把 claim 到的 row 包成 `MailOutboxDelivery` move 给 handler 的 `deliver`（`MailOutboxDispatchContext` 也从它构造），deliver 渲染后调用 `delivery.send(...)`，只有这一行的 delivery 发送成功才算投递成功（`deliver` 没发送就返回 `Ok(())` 按失败处理）；每次 deliver 受 sender 的 `send_timeout()` 限制；
- 发送成功后尽力标记 sent：按 `mark_sent_retry_delays_ms` 重试，每次都带同一个 fence，标记什么都没写（fence 已变）时立即结束；
- 发送失败后按 `MailOutboxRetryPolicy` 决定 retry / failed，并带 fence 标记状态。决定依据是这次 claim 自己的发送记录里的类型化错误：`delivery.send(...)` 失败时把 `MailDeliveryError` 记进 claim 的记录槽，dispatcher 读的是它，而不是 `deliver` 返回的产品错误；没有发送就结束是 `NotSent`（产品自己的错误可能含个人信息，只转义后写进 debug 日志，不存进 `last_error`），超时是 `TimedOut`。`last_error` 和 `on_failed` 收到的都是这段固定描述，不含服务器回复原文和收件地址；
- 日志（#100 收紧了密度）：一轮 drain 在 DEBUG 级 span `mail_outbox_dispatch`（`batch_size`、`due`）里，每个 claim 到的 row 在 DEBUG 级 span `mail_outbox_delivery`（`mail_outbox_id`、`template_code`、`attempt`）里，span 内的事件不再重复这些字段。没有到期 row 的一轮只记 TRACE；每行不再记 claim、开始、成功的 DEBUG，一轮（或 consumer 的一行）结束时有活动才记一条 DEBUG 汇总 `mail outbox rows processed`（`claimed`、`sent`、`retried`、`failed`、`claims_lost`、`scope`）。投递失败先记一条 DEBUG 决策（`decision`、`max_attempts`、`error_kind`、`permanent`、`retry_delay_ms`）；安排重试时，row 的第一次失败记 WARN，之后的尝试记 DEBUG，最后一次失败按永久失败记 WARN；`mark_sent` 全部重试失败记 ERROR。错误是 Forge 的固定文本时写 `error = &e as &dyn Error`，产品错误用 `EscapedChain` 转义。WARN 和 ERROR 事件另带 `mail_outbox_id`（默认 INFO 级时 DEBUG span 是关的）。收件地址、收件人名称和主题从不作为日志字段记录（地址是个人信息，与 `ValidationError` 的约定一致）；产品错误的文本只在 DEBUG 级转义记录，Forge 不审查它，若产品错误里带了地址，DEBUG 日志里也会有。SMTP 主机记为 `endpoint_host`；
- 标记写入成功才计入 `sent` / `retried` / `failed`，其中 sent 标记成功后调用 `on_sent`，failed 标记成功后调用 `on_failed`，retry 标记成功只计数、不调用 callback；标记什么都没写（row 已不带这个 fence）计入 `claims_lost`，不调用 callback；
- 返回统一的 `DispatchStats`（runner 里折算成 `TaskDispatchOutcome`）。

dispatcher 不会 clone 完整 row；它只会在 deliver 前捕获 `id`、attempt、template code、收件人地址和可选收件人名称，避免复制可能较大的 payload JSON。`MailOutboxEntry` 实现 `MailOutboxDispatchRow`，其中的 `idempotency_key()` 让 `MailOutboxDelivery::send` 把它放进每封邮件，所以发件地址不变时，这一行的每次投递都有同一个 `Message-ID`。

### Runtime Component

源码：`src/component.rs`（模块私有，条目从 crate 根导出）

`MAIL_OUTBOX_COMPONENT` 是稳定组件名，默认 API 可用，方便 database、audit 等 crate 声明依赖而不启用 mail runtime 组件。

`MailOutboxConsumer::component(config, after)`、`MailOutboxComponent` 和 `MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE` 需要 Cargo feature：`runtime-component`。

`consumer.component(config, after)` 返回一个组件 `MAIL_OUTBOX_COMPONENT`（`mail_outbox`），交给 `.component(..)`：

- 运行 consumer 的 runner（`config` 是它的关机预算，和 `BackgroundTaskComponent::consumer` 一样校验）；
- 服务停止时 runner 停止 claim（拿的是 registry 的 shutdown token）；
- 关机时，在 `after` 里的组件之后：先让正在投递的邮件在预算内结束并 join runner（phase `background_tasks`；超出预算的投递被取消，这一行保持 claim 状态，接管窗口过后由下一个进程用新的 fence 接管），再 `MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE`（`mail_outbox_drain`）把到期的邮件逐轮发完；drain 失败让这个 phase 失败，行留给下一个进程。
- `component.status()` 是 runner 的状态，给产品的角色健康检查用。

`after` 写可能还在入队邮件的组件：通常是 `BACKGROUND_TASKS_COMPONENT`，消费任务的角色再加上自己的任务消费组。标准顺序：

```text
background_tasks -> mail_outbox -> audit -> database
```

audit 组件的 `after` 和数据库组件的依赖写 `MAIL_OUTBOX_COMPONENT`，这样邮件的发送 / 失败审计先于审计关机记录，数据库最后关闭。不运行 outbox 的角色（只读 API 进程）不注册这个组件，也不把它写进别的组件的依赖。旧的 `mail_outbox_component(resources, drain)` 已删除（#605）：drain 永远就是这个 consumer 的 drain，不再由产品传入。

### mark_sent 重试

SMTP 已成功、但数据库行仍是 `Processing` 的窗口由 dispatcher 内部的 `mark_sent` 重试缩小：按 `MailOutboxDispatchConfig` 的 `mark_sent_retry_delays_ms`（默认 `DEFAULT_MARK_SENT_RETRY_DELAYS_MS`；用 `mark_sent_retry_delays_ms(delays)` 替换，总和上限 5 分钟；空切片仍做一次立即的 `mark_sent`）重试，每次都带同一个 claim fence。还会重试的失败记 DEBUG（`mark_attempt`、`attempts_left`），最后一次失败记 ERROR。标记什么都没写时重试立即结束；如果第一次标记其实已经提交、只是结果丢了，重试同样什么都没写（fence 已被这次标记推进），计入 `claims_lost`。这些延迟计入接管窗口。

## Message Model

源码：`src/message.rs`（模块私有，条目从 crate 根导出）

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
    // An outbox delivery passes the row's key, so the message gets a stable Message-ID.
    idempotency_key: None,
};
```

产品侧仍然负责错误映射、审计、metrics、outbox 状态和业务投递策略。

## Template Catalog

源码：`src/template.rs`（`template/catalog.rs`、`template/render.rs`、`template/text.rs`）（模块私有，条目从 crate 根导出）

主要类型和函数：

- `MailTemplateDefinition`
- `MailTemplateCatalog::from_registrars(&[MailTemplateRegistrar])`：唯一的模板注册表，构造时校验
- `MailTemplateCatalog::validate_registrars(&[MailTemplateRegistrar])`：只校验、不保留 catalog（懒加载 `OnceLock` 的产品在启动时提前拒绝非法注册，规则与 `from_registrars` 相同，`validate_registrars(r) == from_registrars(r).map(|_| ())`；#986）
- `MailTemplateCatalogBuilder::register_all(&'static [MailTemplateDefinition])`：registrar 拿到的参数
- `MailTemplateRegistrar`（`fn(&mut MailTemplateCatalogBuilder)`）
- `MailTemplateCatalogError`
- `TemplateVariableSpec`
- `TemplateVariableGroup`
- `TemplateVariableItem`
- `TemplatePlaceholderSet`
- `RenderedMail`
- `render_template(subject_template, html_template, placeholders)`
- `render_placeholders(template, values)`（单遍扫描替换：值里出现的 `{{key}}` 不会被二次展开，未知或未闭合的 token 保持字面）
- `html_to_text(html)`（head/script/style/title 内容剔除，闭合标签弹到最近匹配项以容错误嵌套；HTML 实体单遍解码，`&amp;` 最后处理避免双重解码）

模板注册表只有一个（#615）：`MailTemplateCatalog`，构造即校验。原来的 `MailTemplateRegistry`（静态 slice，构造时不校验，要另外调 `validate()`）、`MailTemplateCatalog::builder()`、`MailTemplateCatalogBuilder::new()`/`register()`/`build()` 已删除，`MailTemplateRegistryError` 改名为 `MailTemplateCatalogError`（thiserror）。

Forge 不定义任何产品模板 code，也不解析产品 payload。每个子系统把自己的模板写成静态定义，导出一个 registrar；产品启动时构造一次 catalog，注册有误就拒绝启动：

```rust
use aster_forge_mail::{
    MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateCode, MailTemplateDefinition,
    TemplateVariableSpec,
};

const USERNAME: TemplateVariableSpec = TemplateVariableSpec::new(
    "username",
    "settings_template_variable_username_label",
    "settings_template_variable_username_desc",
);
const WELCOME_VARIABLES: &[TemplateVariableSpec] = &[USERNAME];
const ACCOUNT_TEMPLATES: &[MailTemplateDefinition] = &[MailTemplateDefinition::new(
    MailTemplateCode::new("welcome"),
    "mail_template",
    "settings_mail_template_group_welcome",
    WELCOME_VARIABLES,
)];
// 只有一个定义的子系统用一个元素的 `static` 数组：code 里的 `Cow` 让单个 `const` 无法提升为 `&'static`。
static BILLING_TEMPLATES: [MailTemplateDefinition; 1] = [MailTemplateDefinition::new(
    MailTemplateCode::new("billing_invoice"),
    "mail_template",
    "settings_mail_template_group_billing_invoice",
    &[],
)];

fn register_account_templates(builder: &mut MailTemplateCatalogBuilder) {
    builder.register_all(ACCOUNT_TEMPLATES);
}

fn register_billing_templates(builder: &mut MailTemplateCatalogBuilder) {
    builder.register_all(&BILLING_TEMPLATES);
}

let catalog = MailTemplateCatalog::from_registrars(&[
    register_account_templates,
    register_billing_templates,
])?;
let groups = catalog.variable_groups();
```

`from_registrars` 按顺序运行 registrar，然后校验：

- 模板 code 不能重复（code 本身的格式由 `MailTemplateCode` 在构造时保证），跨 registrar 也算；
- 同一个模板里的变量 key 不能为空；
- 同一个模板里的变量 key 不能重复。

产品调用点：Ygg `src/services/mail/template.rs` 已经是 `from_registrars(&[register_mail_templates])`，不变；Drive 原来的 `const MAIL_TEMPLATE_REGISTRY: MailTemplateRegistry = MailTemplateRegistry::new(MAIL_TEMPLATE_DEFINITIONS)` 加启动时 `validate_template_registry()`，改为一个 registrar `builder.register_all(MAIL_TEMPLATE_DEFINITIONS)`，启动时 `from_registrars` 一次并放进 state（或 `OnceLock`），查找改用 `catalog.get(code)`。

产品侧仍然负责：

- 从 runtime config 读取 subject/html 模板。
- 把数据库里的 payload JSON 解码成自己的 payload 类型。
- 生成 verification/reset/invitation 等业务 URL。
- 决定哪些变量进入 text 渲染，哪些变量需要 HTML escape。

渲染时只把机械层交给 Forge：

```rust
use aster_forge_mail::{TemplatePlaceholderSet, render_template};
use aster_forge_utils::html::escape_html;

let placeholders = TemplatePlaceholderSet::new(
    vec![("username", "Alice".to_string())],
    vec![("username", escape_html("Alice"))],
);
let rendered = render_template(subject_template, html_template, &placeholders);
```

`render_template` 会使用 text values 渲染 subject，用 HTML values 渲染 HTML body，并从 HTML
生成 plain-text fallback。

## 错误边界

`MailOutboxConsumer` 以 `MailOutboxStoreError` 报告列出、claim 和标记的失败；产品 `deliver` 的错误（`MailOutboxHandler::Error`）只在 DEBUG 级转义记录，不存储。数据库和 API 错误映射继续留在产品 crate。

## 测试

Forge 测试覆盖：

- dispatch 计数合并；
- 默认重试延迟策略；
- 投递失败 decision 分类；
- UTF-8 安全截断；
- `mark_sent` 重试的成功和最终失败行为，以及标记什么都没写时立即停止；
- consumer（三个后端）：入队经 `with_transaction_effects` 提交后 `MailOutboxWake` 唤醒 runner、在一小时的轮询之前发出（回滚或 `create_in` 失败不唤醒，`AlreadyPresent` 唤醒，未知提交结果也唤醒）；并发上限为 2 时三封邮件最多同时投递两封；没开始的 claim 释放为立即到期的 retry、`attempt_count` 不变；每封邮件一条 claim、一条标记（一批列出共用一条 `SELECT`，语句计数器钉住）；
- claim 是一条语句（#452）：暂停在读时钟和语句之间（`mail_outbox_claim.read`）拨动时钟，延迟吃掉发送超时时 claim 被释放、不发送，否则按读数的时间和截止时间投递；
- dispatch 使用 claim 到的行，每次标记（包括 `mark_sent` 重试）都带同一个 fence，`ClaimLost` 计入 `claims_lost` 且不调用 hook；
- 在 SQLite、PostgreSQL 和 MySQL 上用注入时钟和两轮 dispatch 之间的 `Notify` 交接（不用 sleep）构造确定性交错：被接管的 claim 无法把行标记为 sent/retry/failed，接管者的结果保留；列出之后被别的 dispatcher 重试过的行不会从旧列表 claim，投递次数不超过 `max_attempts`；
- `MailTemplateCode` 的边界：64 字节通过、65 字节 `TooLong`，空值、开头字符和字符集各自的问题，长度先于字符检查，serde 往返和非法输入；
- 产品自己的 code（不在原来 8 个之内、恰好 64 字节）在 SQLite、PostgreSQL 和 MySQL 上经过入队、claim、投递原样读回，导入的旧行按原字符串读回，表外写入的非法 code 让列出以 `Database` 错误失败；
- `create_in` 的返回值和 `deliver` 拿到的 claim 后的行都等于重新读取的行（SQLite、PostgreSQL、MySQL，含 2000 年前和 `LATEST_STORABLE` 的亚微秒时钟读数）；入队时间在插入之后读（暂停在 `mail_outbox_create.after_insert` 时拨动时钟，行的三个时间都是之后的读数），读数早于 Unix epoch 时是 `AfterInsert(Clock(BeforeUnixEpoch))` 且行随事务回滚；设在闰秒内的 `ManualClock` 读出 `23:59:59.999999`，入队、claim 后的行等于重新读取的行，下一秒入队的行不会被提前 claim，返回闰秒的自定义时钟让入队以 `AfterInsert` 失败、dispatch 以 `Clock` 失败，都不写入；时钟回拨一小时时 retry 行不会提前 claim、processing 行不会提前被接管，时间再前进后两者照常恢复；插入后在同一事务里删掉刚写入的行，写时间以 `AfterInsert(RowGone)` 失败，产品回滚后重试恰好入队一次；
- 测试读取（`test-support`，三个后端）：`find` 在 pending、retry、sent、failed 每种状态下都等于用 SQL 重新读取的行，不存在的 id（0、负数、最大 id + 1、`i64::MAX`）是 `None`；`find_latest` 返回给定 code 里 id 最大的一行（与 code 顺序无关，不论状态，最新的已发送行也算），其他 code 的行不影响，没有匹配或空切片是 `None`；
- 产品无法渲染的行（三个后端）：经 `create_in` 入队的未知 code 和无法解码的 payload，`deliver` 返回自己的错误、不发送，行以 unsent 错误 retry、code 和 payload 保留、`on_sent` 不运行，最后一次尝试后 failed、payload 清空、`on_failed` 运行一次；测试 sender 返回的 `SmtpFailure::refused(550)` 第一次就 failed，`450` 和 `535` retry，`last_error` 是拒绝的固定文本；`refused` 对 400–559 的每类回复码（含 RFC 4954 认证码和每位数字的两端）和脚本化 SMTP 对端以同一码拒绝时的真实失败逐项相等，非拒绝码返回 `None`；
- 幂等入队（#232，三个后端）：同一请求两次是一行（发送并清空 payload 之后仍是 `AlreadyPresent`），在其他时钟读数（早或晚 1 微秒、几分钟）重试的请求是 `AlreadyPresent`，保留第一次的时间；同键不同内容逐字段是 `IdempotencyConflict`，行不变；`Key`/`key`/`KEY` 是三行；暂停在 stamp 之后（`mail_outbox_create.stamped`）取消 `create_in`、产品事务照常提交（响应丢失）再重试得到 `AlreadyPresent`，恰好一行，时间是丢失那次写入的；暂停在 insert 之后取消、违反规则仍提交，行保留 epoch 占位时间（测试钉住这个后果）；8 个连接各在自己的事务里并发提交同一请求恰好一个 `Created`（SQLite 上它们在 `BEGIN IMMEDIATE` 处排队）；`with_transaction` 里直接传事务和经 `TransactionRef` 借出各写一行，回滚没有行、提交两行、再次提交都是 `AlreadyPresent`；导入的旧行键为 `legacy:<id>`、摘要与同内容请求一致，产品已占用的 `legacy:<id>` 让导入在任何写入之前以 `Conflicts` 拒绝，旧表不加列；摘要编码由独立计算的值钉住；
- SMTP TLS（`tests/smtp_tls.rs` 和 `sender::tests::tls_handshake`，在 `rustls-aws-lc-rs`、`native-tls` 和不开后端三种构建下各跑一遍）：明文设置在每种构建下都能投递；不开后端时，要求 TLS 的设置（STARTTLS 和 465）在连接之前以 `Tls(TlsNotCompiled)` 失败；有后端时 STARTTLS 设置从不退回明文，服务器不提供 STARTTLS 就不发信；rustls 下不受信任的证书让握手失败，用 crate 自己的 TLS 参数加上测试根证书能完成握手并投递，全程没有人安装 provider；
- `scripts/test-http-crypto-features.py aster_forge_mail`：每个后端单独、以及不开后端都能编译，各自只带自己的 TLS 栈（rustls 下 lettre 带 `webpki-roots`、不带 `rustls-tls`），混用后端（http rustls + mail native-tls）能编译，默认构建没有 ring；
- 模板 registry 的变量组生成；
- placeholder 渲染（HTML values 由调用方 escape）和 text fallback。

产品测试仍然应该覆盖：

- 模板渲染；
- 模板 payload 编解码和业务 URL 生成；
- 审计记录；
- SMTP sender 配置；
- 事务行为。

## 参考项目

- AsterYggdrasil：模板 payload enum、模板渲染、业务 URL 和发信审计 hook 留在产品代码里；sender、dispatch stats、投递失败 decision、重试策略、截断、`mark_sent` 重试、模板 registry、placeholder 渲染和 HTML/text 转换走 Forge。使用 Forge `aster_forge_mail_outbox` 表时，claim/retry/sent/failed 状态机和发送节奏通过 `aster_forge_mail::MailOutboxConsumer`（`BackgroundTaskComponent::consumer`）接入。

## 文本 fallback 与诊断边界

HTML fallback 对忽略标签维护位置索引，不匹配的关闭标签不会反复扫描整个打开标签栈；错误嵌套仍按最近匹配项恢复。SMTP 诊断中的收件人和主题采用转义格式，换行或控制字符不能伪造新的文本日志记录。它不改变邮件正文、实际收件人或 SMTP 接受语义。

Outbox 的严格文本日志回归位于 `src/outbox/tests/logging.rs`：直接驱动 crate 私有的 dispatch 引擎，验证 retry/permanent failure 两条路径、完整事件序列、每条 warning 的记录边界及 CR/LF/ESC 转义。
