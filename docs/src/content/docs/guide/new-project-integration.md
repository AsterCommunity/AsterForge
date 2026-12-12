---
title: "新项目接入指南"
---

这页给新的 Aster 产品项目使用。目标不是让产品代码变成 Forge 的从属模块，而是让新项目从第一天就复用同一套运行时、数据库、任务、邮件、审计、缓存、配置和错误边界，避免 Drive、Yggdrasil 过去那种重复实现慢慢分叉。

## 使用模板生成

Forge 提供 `cargo generate` 模板，适合新 Aster 服务从一开始就按 component 形态接入：

```bash
cargo generate --git https://github.com/AsterCommunity/AsterForge.git \
  templates/aster-service-actix \
  --no-workspace \
  --name aster_product_service
```

在 Forge 仓库本地开发时，也可以从仓库根目录直接生成：

```bash
cargo generate --path templates/aster-service-actix \
  --no-workspace \
  --name aster_product_service \
  --define server_port=3000
```

生成新服务或测试 fixture 时显式使用 `--no-workspace`，并把验证输出放在已有 Cargo workspace 之外。否则生成器会自动把项目加入父 workspace，并重新序列化父 `Cargo.toml`，造成与模板验证无关的清单重排和注释丢失。

模板生成的是一个可编译的产品骨架，不是业务完整实现。它已经接好 `AsterRuntime`、Actix HTTP、database handles、migration crate、background task shutdown、mail outbox shutdown drain、audit lifecycle 和基础健康接口；产品侧仍然要补自己的产品表 migration、配置 registry、API、权限、audit action/detail、task payload/result 和邮件模板渲染。

模板源中的 Cargo 清单统一使用 `Cargo.toml.liquid`，包括 migration 子 crate，避免 Cargo 扫描 Forge Git 依赖时解析未渲染的占位符。`cargo generate` 会在生成项目中渲染清单并去掉 `.liquid` 后缀。

模板的构建和 CI 约束与 AsterDrive 对齐：`rust-toolchain.toml` 固定 Rust 1.95 并安装 `rustfmt`、`clippy`、`llvm-tools-preview`；开发 profile 对 workspace 代码使用 O0、对第三方依赖使用 O1；debug/test 缺少前端产物时只在 Cargo `OUT_DIR` 生成隔离 fallback，release 构建则要求先完成真实前端构建。`ASTER_BUILD_TIME` 可以由构建环境显式传入，前端嵌入路径通过构建期 `ASTER_FRONTEND_DIST_DIR` 选择，不再把 fallback 写回源码目录。

生成项目会跟踪 `frontend-panel/generated/openapi.json` 和 `frontend-panel/src/types/api.generated.ts`。Rust CI 分成 format/clippy、OpenAPI 与 SDK drift、coverage、PostgreSQL/MySQL integration backend 四组 job；API schema 变化后必须同时运行 OpenAPI 测试和 `bun run generate-api`。

模板生成阶段只暴露 `package_description` 和 `server_port`。Forge 依赖源固定为官方 Git 仓库；其余 server、database、cache、config sync 和 logging 设置使用保守默认值；`database.url` 默认由项目名派生，config sync 的 reload channel 由 `PRODUCT_NAMESPACE` 和 Redis 库号派生（没有 topic 配置项），日志默认只有一个 text 控制台输出（`[[logging.outputs]]`），不写文件。生成后仍可在 `data/config.toml` 或环境变量中覆盖这些配置。生成后的 `AppConfig` 保留这些分组，后续接入真实 config loader 时不需要再重排结构。

生成后的服务启动时由 Forge 的迁移器创建 Forge 拥有的基础设施表：`aster_forge_runtime_leases`、`aster_forge_scheduled_tasks`、`aster_forge_system_config`、`aster_forge_mail_outbox`、`aster_forge_audit_logs`。产品表继续作为新的 migration module 加在产品仓库里，不要把业务实体迁进 Forge。

生成项目不再使用单独的服务名占位符。运行时展示名、panic hook、健康接口和默认发信人显示名都从 Cargo metadata 读取：

```rust
env!("CARGO_PKG_NAME")
```

## 推荐项目形状

产品仓库仍然拥有自己的 `AppState`、配置加载、业务 service、API route、实体和 migration。Forge 负责共享机械层：

```text
src/
  main.rs                    只负责启动入口和错误上报
  runtime/
    mod.rs                   组合产品 runtime state
    assembly.rs              初始化 database/cache/config/mail/task/http 资源
    startup.rs               产品 startup phase
  config/
    mod.rs                   产品 config key、默认值和 schema
  db/
    runtime.rs               database component 和 health check 接入
    repository/              产品业务查询
  services/
    audit_service/           产品 audit action/detail/presentation/runtime component
    mail_outbox_service/     产品模板 payload、渲染、审计 hook 和 runtime component
    task_service/            产品 task enum、payload/result、执行体和 runtime component
  api/
    routes/                  产品 API
```

不要把 Forge API 再包一层没有语义的 facade。只有需要映射产品错误、注入产品配置、记录产品指标或保留 typed enum 边界时，才在产品侧放一个薄边界。

## Cargo 依赖

新服务一般从这些 crate 开始：

```toml
[dependencies]
aster_forge_auth = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_auth" }
aster_forge_middleware = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_middleware", features = ["metrics"] }
aster_forge_observability = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_observability" }
aster_forge_api = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_api" }
aster_forge_audit = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_audit", features = ["store"] }
aster_forge_cache = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_cache", features = ["memory", "runtime-component"] }
aster_forge_config = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_config" }
aster_forge_db = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_db" }
aster_forge_db_migration = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_db_migration" }
aster_forge_logging = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_logging" }
aster_forge_mail = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_mail", features = ["store", "runtime-component"] }
aster_forge_metrics = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_metrics" }
aster_forge_panic = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_panic" }
aster_forge_runtime = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_runtime", features = ["db"] }
aster_forge_tasks = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_tasks", features = ["runtime-component"] }
aster_forge_utils = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_utils" }
aster_forge_validation = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_validation" }
aster_forge_webdav = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_webdav", features = ["actix"] }
aster_forge_xml = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_xml" }
```

按需开启 feature：

- 本地 JWT：`aster_forge_auth` 没有默认 feature，产品启用账号内核 `accounts`（JWT 在里面），通过 `JwtDomain::with_algorithm` 选择算法。见 [auth 的 Cargo features](/crates/aster_forge_auth/#cargo-与-features)。
- cache 后端：`aster_forge_cache` 默认只启用 `memory`；需要 Redis 时显式启用 `redis`，需要 runtime health 组件时显式启用 `runtime-component`。
- config 同步：`aster_forge_config` 的 `redis-pubsub`。
- task runtime：只用 retry、dedupe、steps、spec 时不需要 feature；需要 worker、scheduled task 或 runtime component 时启用 `aster_forge_tasks` 的 `runtime-component`。
- external auth：`aster_forge_external_auth` 的 `github`、`google`、`microsoft`、`qq` 等连接器。
- external auth 持久化：产品 entity 直接保存 Forge provider kind / protocol 时启用 `aster_forge_external_auth/sea-orm`；表和 migration 仍归产品。
- metrics：产品自己的 `metrics` feature 应转发到 `aster_forge_metrics/backend-prometheus`、`aster_forge_metrics/runtime-health`、`aster_forge_metrics/allocator-metrics` 和 `aster_forge_observability/prometheus`。
- OpenAPI：产品自己的 `openapi` feature 再转发到 Forge crate。

Feature 边界要保持显式。默认 feature 只应该带最小可用内核，不能因为某个产品接入方便就把 Redis、SeaORM 表、runtime worker、mail drain 或 OpenAPI schema 静默拖进来。

| crate | 默认 feature | 常见显式 feature | 说明 |
| --- | --- | --- | --- |
| `aster_forge_auth` | 无 | `password`, `accounts`, `mfa`, `external`, `invitations`, `migrations` | feature 按产品选择的组合划分（#692），公开路径是领域模块（`aster_forge_auth::tokens::JwtVerifier` 等）。 |
| `aster_forge_middleware` | `actix` | `metrics`、`axum` | 共享 HTTP middleware；框架适配位于显式 `actix` / `axum` 模块。 |
| `aster_forge_observability` | `actix` | `prometheus`、`axum` | 显式注入的 exposition resource/Router；未编译 Prometheus 时无端点 API。 |
| `aster_forge_audit` | 无 | `store`, `migrations` | lifecycle 默认不依赖 DB；`store` 是 audit log 表的 store 和 buffered writer，`migrations` 是它的迁移集合（给跑迁移的 crate）。`audit_logs -> mail_outbox` 这类 shutdown 顺序由构造函数参数显式传入。 |
| `aster_forge_cache` | `memory` | `redis`, `runtime-component` | Redis 后端显式启用；runtime health component 单独启用。 |
| `aster_forge_config` | 无 | `redis-pubsub`, `store`, `migrations`, `openapi` | 配置 reload 通知后端单独启用；`store` 是 `aster_forge_system_config` 表和 `SystemConfigStore`，`migrations` 加上它的 migration 集合。 |
| `aster_forge_db` | `sqlite`、`postgres`、`mysql`（数据库后端），`rustls-aws-lc-rs`（数据库 TLS） | `native-tls` | 连接、transaction、pagination 等基础能力默认可用；产品在这里选一次数据库 TLS 后端，不依赖 `aster_forge_db_migration` 时也在这里选后端（#293）。Forge 表都在它们的领域 crate。Forge 的写事务在 MySQL 和 PostgreSQL 上都显式设为 `READ COMMITTED`（#799）；MySQL 开着二进制日志时不能用 `binlog_format=STATEMENT`（`ROW` 是 5.7.7 起的默认值），打开数据库时会拒绝。 |
| `aster_forge_db_migration` | `sqlite`、`postgres`、`mysql`，`rustls-aws-lc-rs`（都转发给 `aster_forge_db`） | `native-tls` | 依赖它的产品在这里选一次数据库后端，只在 `aster_forge_db` 上开的后端会编译失败（#293）。Forge 领域迁移的执行器（`run_product_migrations`、独立历史表）、migration 锁、DDL 和导入机制、跨数据库 index/search helper、主键和 UTC/JSON column builder；不拥有任何表。产品保留 migration list 和历史兼容策略。 |
| `aster_forge_mail` | `rustls-aws-lc-rs`（SMTP） | `store`, `migrations`, `runtime-component`, `openapi` | sender/template 默认可用；`store` 是 `aster_forge_mail_outbox` 表和 `MailOutboxStore`，`migrations` 加上它的 migration 集合，runtime drain component 单独启用。 |
| `aster_forge_metrics` | `rustls-aws-lc-rs`（仅 OTLP 启用后转发） | `backend-prometheus`, `otlp`, `runtime-health`, `allocator-metrics` | 产品显式创建 provider 并添加 reader；pull/push 可同时开启。 |
| `aster_forge_tasks` | 无 | `runtime`, `runtime-component`, `store`, `migrations`, `openapi` | retry、dedupe、steps、spec 默认可用；worker/scheduled runtime 和 component factory 分开启用；`store` 是 `aster_forge_scheduled_tasks` 表和 `ScheduledTaskDbStore`，`migrations` 加上它的 migration 集合。 |
| `aster_forge_webdav` | 无 | `actix` | transport-neutral 协议内核默认可用；Actix adapter 显式启用。 |

`aster_forge_api::SortOrder` 与 `aster_forge_api::SortOrder` 是同一个类型。API 层解析出的排序方向可以直接传给 DB sort helper。`pagination::fetch_offset_page` 会通过 `E: From<DbError>` 返回产品错误类型，因此产品 repository 不需要复制 pagination helper 或为每个调用点手写 `map_err`。

panic hook 只在可执行入口显式安装；CLI 按产品输出合同选择 `PanicOutput::Silent` 或自定义 sink，完整报告只交给私有 writer。默认 UTC、文件权限及首次安装行为见 [panic 合同](/crates/aster_forge_panic/)。

## main.rs 目标形态

入口应该只表达“初始化资源，然后把组件交给 runtime”。不要在 `main.rs` 里手写 shutdown 顺序、task drain、mail drain、audit flush、db close。

```rust
#[tokio::main]
async fn main() -> std::io::Result<()> {
    aster_forge_panic::install_panic_hook(aster_forge_panic::PanicHookConfig::new(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_REPOSITORY"),
    ));
    // 配置段无效、RUST_LOG 无效、日志文件打不开、已有全局 subscriber 时都拒绝启动；guard 持有到进程退出。
    // 日志初始化之前的启动工作（迁移 config.toml、生成密钥）留下的说明由加载器和配置一起返回，
    // 传到这里；这个最小示例不做配置文件工作，所以是 without_config_file()（#613）。
    let _logging = aster_forge_logging::Logging::from_config(&logging_config())
        .init(aster_forge_logging::StartupNotes::without_config_file())
        .map_err(to_io_error)?;

    let state = runtime::assembly::prepare_state().await.map_err(to_io_error)?;
    let state = actix_web::web::Data::new(state);

    aster_forge_runtime::AsterRuntime::builder()
        .component(api::http::http_component(http_config(), state.clone()))?
        .component(tasks::runtime::background_tasks_component(state.clone()))
        .component(services::mail_outbox_service::runtime::mail_runtime_component(state.get_ref()))
        .component(services::audit_service::runtime::audit_runtime_component(state.get_ref()))
        .component(db::runtime::database_component(state.get_ref().db_handles.clone()))
        .run()
        .await
        .map_err(to_io_error)
}
```

每个领域模块暴露自己的 component factory，入口不直接碰 root registry，也不手写 shutdown 顺序：

```rust
pub fn audit_runtime_component(state: &AppState) -> aster_forge_audit::AuditComponent<AppState> {
    aster_forge_audit::AuditComponent::new(
        state.audit_writer.clone(),
        &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
        state.clone(),
        // fn(&AppState, ServerLifecycle) -> Option<AuditLogCreate>: the product's own entries.
        audit::lifecycle_entry,
    )
}
```

组件依赖决定 shutdown 顺序。产品入口不应该再写“先停 task、再 drain mail、再写 audit、再关 db”这种手工流程。需要整个 Actix state 的组件 clone `web::Data<AppState>`；只需要 database、runtime config、sender 这类资源的组件从 `&AppState` 抽最小句柄，避免为了方便 clone 整个 state 或再包一层 `Arc`。

## 初始化顺序

推荐 `runtime::assembly::prepare()` 按这个顺序创建资源：

1. 读取文件配置和环境变量。
2. 初始化 logging、panic hook、metrics recorder。
3. 连接数据库，运行 migration。
4. 初始化 runtime config snapshot，并按需启动 config sync。
5. 创建 cache。
6. 创建 mail sender、mail template catalog 和 mail outbox dispatcher resources。
7. 构造调用方持有的 `Arc<AuditWriter>`，由 audit component 显式启动、drain 和 stop。
8. 创建 task registry、background task workers、scheduled task runtime。
9. 构建 Actix app 和 HTTP server handle。
10. 返回 `RuntimeAssembly`，由 component graph 接管 shutdown。

startup 阶段注册在组件上（`registry.component(name).startup(phase, StartupPhaseFailurePolicy::Required | Optional, ..)`），由 `AsterRuntime` 按注册顺序执行。资源创建仍然留产品侧，因为每个产品的配置来源、migration、内置数据和启动审计不同。

## 数据库和 migration

新项目不要复制 Forge 已经拥有的基础表结构，也不要自己建这些表。Forge 自有表（`aster_forge_runtime_leases`、`aster_forge_scheduled_tasks`、`aster_forge_system_config`、`aster_forge_mail_outbox`、`aster_forge_audit_logs`）的建表、索引和之后的每次变更都由各领域的 Forge 迁移集合交付，条目以 `<领域>/<条目名>` 记录在独立的历史表 `aster_forge_migrations`；产品启用用到的领域 crate 的 `migrations` feature 并显式 extend 这些领域（`ForgeMigrations::new().extend(aster_forge_runtime::migrations()).extend(aster_forge_config::system::migrations()).extend(aster_forge_audit::migrations())…`），自己的 Migrator 只列产品 migration：

```toml
aster_forge_audit = { workspace = true, features = ["migrations"] }
aster_forge_config = { workspace = true, features = ["migrations"] }
aster_forge_mail = { workspace = true, features = ["migrations"] }
aster_forge_runtime = { workspace = true, features = ["migrations"] }
aster_forge_tasks = { workspace = true, features = ["migrations"] }
```

```rust
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            // 产品 migration 写在这里
        ]
    }
}
```

启动和测试统一调用 `aster_forge_db_migration::run_product_migrations::<Migrator>(&db, forge, &MigrationLockOptions::new("<product>:database_migrations"), clock.clone())`：它在同一个跨进程锁内先执行 Forge 的 migration、再执行产品的，并校验 Forge 历史；提交并释放锁之后，再在 `db` 上校验每个扩展领域的每张表、每一列（这一步不受迁移锁保护），全部通过才返回 store 构造所需的 `ForgeReady`。

产品 migration 只维护产品实体表和产品专属索引。Forge 表先于产品 migration 存在，但产品只通过 Forge 的 store 和导入 helper 使用它们（不建外键、不做 DDL、不直接写入）。
## Audit 接入

产品侧只保留业务语义：

- `AuditAction` enum。
- `AuditEntityType` enum。
- detail struct 和脱敏规则。
- presentation。
- 哪些 action 需要记录、哪些 action 归入业务统计。

写入、批量写入、cursor query、count、distinct user count、delete 用 Forge 的 `AuditLogStore`（启动时用 `AuditLogStore::connect(&ready, db_handles.clone())` 构造一次）；要和产品数据同一事务提交时用 `create_in(txn, ..)`：

```rust
state.audit_store.create_in(
    txn,
    aster_forge_audit::AuditLogCreate {
        // 每个审计事件在第一次尝试前生成一次 key（例如随事件生成并保存的 UUID），
        // 该事件的每次重试都复用它，不要每次尝试重新生成。
        idempotency_key: event.audit_key.clone(),
        user_id: ctx.user_id,
        action: action.as_str().to_string(),
        entity_type: entity_type.as_str().to_string(),
        entity_id,
        entity_name: entity_name.map(ToOwned::to_owned),
        details: details.map(|value| value.to_string()),
        ip_address: ctx.ip_address.clone(),
        user_agent: ctx.user_agent.clone(),
        // 不带时间：store 用生成 `ForgeReady` 时传入的时钟在插入后写 `created_at`（#394）。
    },
)
.await?;
```

如果产品需要 typed `AuditAction` 给 API schema 使用，可以保留一个查询边界，把 `aster_forge_audit::AuditLogEntry.action: String` 转回产品 enum。不要再复制 SeaORM cursor 条件。

## Mail 接入

Forge 承接 outbox 状态机、dispatch loop、retry decision、sender trait、SMTP sender、memory sender、模板 catalog 和 shutdown drain component。产品侧保留：

- 模板 payload enum。
- 模板默认文案和本地化。
- 业务 URL 构造。
- 发信审计 hook。
- 哪些业务流程创建 outbox row。

新项目应该让 `aster_forge_mail_outbox` 表和 claim/retry/sent/failed 状态机走 `aster_forge_mail::MailOutboxStore`（feature `store`，启动时从 `ForgeReady` 构造一次，放进 app state），不要自己再写 claimable 查询。

推荐的 dispatch 边界是：Forge DB store 和 `MailOutboxConsumer` 管状态机和发送节奏，产品只实现 `MailOutboxHandler`（模板渲染、发送和审计 hook）。

```rust
struct ProductMail { state: AppState }

impl aster_forge_mail::MailOutboxHandler for ProductMail {
    type Error = AppError;

    fn sender(&self) -> std::sync::Arc<dyn aster_forge_mail::MailSender> {
        self.state.mail_sender().clone()
    }

    async fn deliver(
        &self,
        delivery: aster_forge_mail::MailOutboxDelivery<aster_forge_mail::MailOutboxEntry>,
    ) -> Result<(), AppError> {
        // 渲染 delivery.row()，经 delivery.send 发送：邮件自动带上这一行的幂等键
        // 和稳定的 Message-ID；只有这次发送成功，这一行才会被标记为已发送。
        let config = self.state.runtime_config();
        let rendered = render_outbox_mail(config, delivery.row())?;
        delivery.send(&runtime_mail_settings(config), rendered).await?;
        Ok(())
    }

    async fn on_sent(&self, context: aster_forge_mail::MailOutboxDispatchContext, attempt: i32, subject: String) {
        record_mail_sent_audit(&self.state, context, attempt, subject).await;
    }

    async fn on_failed(&self, context: aster_forge_mail::MailOutboxDispatchContext, attempt: i32, error: String) {
        record_mail_failed_audit(&self.state, context, attempt, error).await;
    }
}
```

接入只有三步（#605）：

1. 实现 `MailOutboxHandler`（上面）；
2. 启动时 `let consumer = MailOutboxConsumer::new(store, MAIL_OUTBOX_DISPATCH_CONFIG, ProductMail { .. })`，把 `consumer.component(consumer_config, &[BACKGROUND_TASKS_COMPONENT])` 交给 `AsterRuntime::builder().component(..)`：Forge 运行 runner，服务停止时停止 claim，关机时在后台任务组之后 drain，再轮到审计记录和数据库关闭（审计和数据库组件的依赖写 `MAIL_OUTBOX_COMPONENT`）；
3. 入队的事务提交之后调用 `consumer.wakeup().notify()`（把 `consumer.wakeup().clone()` 存进 state，账号流程也拿这一个）。

不要再注册一个定时的 mail dispatch 任务。产品不要再自己拼 claimable 查询、claim 或标记。

outbox store 读的是生成 `ForgeReady` 时传入的时钟（#445）：产品在启动时建一个 `aster_forge_db::clock::Clock`
（`Clock::new(time_source.clone())`，`time_source` 是进程唯一的 `Arc<dyn TimeSource>`，见 [`aster_forge_utils` 的 time 模块](/crates/aster_forge_utils/#time)），
传给 `run_product_migrations` 并留一份给自己读；测试换成包着 `ManualClock`（utils 的 `test-support` feature）的句柄，精确控制
“到期”和“可接管”的时刻，也可以让时钟往回走。
部署时的时钟要求（NTP、闰秒抹平、实例间偏差）见[部署时钟](/guide/deployment-clock/)。

第三个参数是投递用的 sender。发送超时只在 sender 上配置一次（`smtp_sender(provider,
MailSendTimeout::DEFAULT)` 或自己校验的 `MailSendTimeout`）：dispatch 用它限定每次投递，并从它派生
接管窗口，`MailOutboxDispatchConfig::new(batch_size, drain_max_rounds, retry_policy)` 没有时间参数。

## Task 接入

Forge 承接：

- task registry 宏。
- task step 状态。
- lease guard、heartbeat、claim/release 执行流程。
- background task shutdown component。
- scheduled task catalog 和多实例 due-run claim。

产品侧保留：

- task kind enum。
- task payload/result enum。
- task lane 策略。
- 具体执行体。
- 管理端 presentation。

如果任务需要定时触发，优先使用 Forge scheduled task catalog。`aster_forge_scheduled_tasks` 解决“哪个实例跑这次触发”，产品 `background_tasks.dedupe_key` 解决“这次触发最多写一条业务任务 row”。

## Config 和 Cache

产品侧用 `ConfigKey` 定义配置 key、类型和默认值，以及展示 schema、权限和审计语义。Forge 负责通用 `aster_forge_system_config` 表/store、runtime config snapshot、reload diff、配置同步消息、展示脱敏 helper、审计字符串 helper 和 cache backend。

新项目的系统配置边界建议长这样：registry 声明在配置定义模块里并列出各领域的 group，每个领域模块用 `define_config_group!` 声明自己的设置（下面为了简短写在一起）；内置默认值写成编译期检查的常量（`from_static`、`FiniteF32::constant`）。

```rust
aster_forge_config::define_config_registry! {
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [Site];
}
aster_forge_config::define_config_group! {
    pub group Site: ConfigGroup<Product>;
    pub const BRANDING_TITLE: DisplayText<Title> = ("branding_title", || const { DisplayText::from_static("Aster") })
        .in_category("site.branding")
        .visible_to(ConfigVisibility::Public);
    pub const PUBLIC_SITE_URL: PublicSiteOrigins = ("public_site_url", PublicSiteOrigins::default)
        .in_category("site.public")
        .visible_to(ConfigVisibility::Public);
}

use aster_forge_db::schema::ForgeStore;

// `ready` comes from run_product_migrations with aster_forge_config::system::migrations() extended.
let system_config_store = aster_forge_config::system::SystemConfigStore::connect(
    &ready,
    aster_forge_config::system::SystemConfigStoreConfig::new(
        &CONFIG_REGISTRY,
        DEPRECATED_SYSTEM_CONFIG_KEYS,
    ),
)?;
system_config_store.ensure_defaults().await?;
// None: the key has no row; the product decides (not found, or the registry default).
let entry = system_config_store.find(key).await?;
```

静态 registry 宏会在编译期拒绝重复或空 key；如果 registry 由运行时数据构造，
`default_seed_records()` 仍会在生成 seed 前执行唯一性校验。

产品 API DTO 可以继续留在产品仓库，但 stored row 到展示 row 的字段搬运和 value 脱敏不要再手写：

```rust
let presented = entry.map(|entry| {
    entry.present(|error| aster_forge_logging::warn!(error = &error as &dyn std::error::Error, "invalid stored config value"))
});
```

新项目直接使用 `aster_forge_config::system::ConfigSyncConfig`：`backend` 是 `ConfigSyncBackend`（`"disabled"` 或 `"redis"`，其他值拒绝启动）。

启动时直接用 Forge builder，不要在产品仓库再写 backend match：

```rust
// The product's reverse-DNS namespace; the reload channel derives from it and the Redis database.
const PRODUCT_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.product");

// Generated once at startup and shared with the lease owner and the mail outbox.
let runtime_id = aster_forge_utils::id::RuntimeId::generate();
let config_sync = aster_forge_config::system::build_config_sync_runtime(
    &config.config_sync,
    PRODUCT_NAMESPACE,
    runtime_id.clone(),
)?;
```

配置更新先通过 registry 完成逻辑值校验（得到 store 唯一接受的 `StorageValue`；以密封形式存的秘密按信封检查）；使用 `SystemConfigStore::upsert_in()` 在同一事务内写入配置和产品审计。成功提交后更新本进程 runtime snapshot，再发 reload 信号。store 只收 registry 造的值，未经检查的写入编译不过（#522），完整顺序见[配置更新流水线](/crates/aster_forge_config/#更新流水线)：

```rust
config_sync.publish_reload([saved.key.clone()]).await?;
```

后台订阅任务只有一个入口 `reload_subscription(check, reconcile, reload)`，三个参数都必填：`reconcile` 在首次连接和每次重连成功后从权威存储全量 reload，`reload` 处理真实 pub/sub 通知。这样 Redis 短暂中断期间丢失的通知不会让本地 snapshot 长期停留在旧值：

```rust
config_sync
    .reload_subscription(
        // 定期检查丢失的通知：连接 writer 的 store，和回调写入的 SyncRuntimeConfig
        ConfigCheck { store: &system_config_store, cache: &*runtime_values },
        {
            let state = state.clone();
            move || {
                let state = state.clone();
                async move {
                    state.runtime_config().reload(state.reader_db()).await?;
                    product_state.invalidate_all_derived_config_caches();
                    Ok(())
                }
            }
        },
        move |message| {
            let state = state.clone();
            async move {
                aster_forge_logging::debug!(keys = ?message.keys, "remote config reload");
                state.runtime_config().reload(state.reader_db()).await?;
                Ok(())
            }
        },
    )
    .run(shutdown)
    .await?;
```

supervisor 会在 subscribe/recv 错误后使用有界指数退避和 50%-100% 抖动重连；shutdown 会立即中断连接等待和退避。transport 恢复后不会重放 Redis 历史消息，而是执行一次全量 reconcile。`connection_observer` 接收 `aster_forge_events::EventConnectionObserver`，可记录 `connected`、`disconnected`、`reconnecting`、`recovered` 四种低基数状态。
reload 或 reconcile 临时读取失败时，同一个 worker 会保留待校准状态并退避重试全量 reconcile，无需下一条通知或重连。reconcile 成功后清除重试；产品回调需支持重复执行及 shutdown 取消，并在全量加载后清理全部派生配置缓存。
订阅正常但通知丢失时，worker 最多每隔 180 秒（`CONFIG_CHECK_INTERVAL`）比较一次 `store` 和 `cache`，用有差异的 key 调用 `reload`。

## 错误边界

产品错误类型应该实现这些转换：

```rust
impl From<aster_forge_db::DbError> for ProductError {
    fn from(value: aster_forge_db::DbError) -> Self {
        ProductError::database(value.to_string())
    }
}
```

但不要把业务错误包装成 Forge 错误。事务回调里的权限失败、校验失败、协议失败，继续返回产品错误；Forge 只负责 begin/commit/rollback 这类机械失败。

## 测试清单

新项目接入 Forge 后，至少补这些测试：

- runtime component graph：组件存在、依赖正确、shutdown phase 顺序正确。
- database migration：`run_product_migrations` 在目标 backend 上跑完 Forge 领域迁移和产品 Migrator，返回 `ForgeReady`，用到的 store 都能从它构造。
- audit：Forge 写入后产品 typed query/presentation 能读回。
- mail outbox：pending/retry/processing/sent/failed 状态转换和 shutdown drain。
- task：claim fence、heartbeat lost、shutdown release、scheduled task 多实例去重。
- config reload：本地 reload 和远端通知不会重复应用自身消息。
- cache：memory fallback、redis unavailable、delete/take/set-if-absent 原子语义。

不要只测 happy path。Forge 是公共地基，产品越多，边界 bug 的成本越高。

Forge 自身改 public API 或 feature split 后，至少跑一次 feature matrix smoke check，防止“默认 feature 可用”和“显式 feature 可用”被互相污染：

```bash
cargo check -p aster_forge_middleware --no-default-features --all-targets
cargo check -p aster_forge_middleware --no-default-features --features actix,metrics --all-targets
cargo check -p aster_forge_observability --no-default-features --all-targets
cargo check -p aster_forge_observability --no-default-features --features actix,prometheus --all-targets
cargo check -p aster_forge_cache --no-default-features --all-targets
cargo check -p aster_forge_cache --no-default-features --features memory --all-targets
cargo check -p aster_forge_cache --no-default-features --features redis --all-targets
cargo check -p aster_forge_cache --no-default-features --features runtime-component --all-targets
cargo check -p aster_forge_config --no-default-features --all-targets
cargo check -p aster_forge_config --no-default-features --features redis-pubsub --all-targets
cargo check -p aster_forge_db --no-default-features --all-targets
cargo check -p aster_forge_db --no-default-features --features sqlite --all-targets
cargo check -p aster_forge_mail --no-default-features --all-targets
cargo check -p aster_forge_mail --no-default-features --features persistence --all-targets
cargo check -p aster_forge_mail --no-default-features --features runtime-component --all-targets
cargo check -p aster_forge_tasks --no-default-features --all-targets
cargo check -p aster_forge_tasks --no-default-features --features runtime --all-targets
cargo check -p aster_forge_tasks --no-default-features --features runtime-component --all-targets
cargo check --workspace
uv run scripts/ci/crate-test-plan.py --run aster_forge_auth
bash scripts/test-auth-features.sh
```

## 接入检查

新产品完成第一版接入时，代码应该满足这些条件：

- `main.rs` 没有手写 shutdown 顺序。
- 产品 migration 没有复制 Forge 已经提供的基础表列定义。
- audit 写入、查询、统计、删除都走 Forge。
- mail outbox claim/retry/sent/failed 都走 Forge。
- scheduled task catalog 和 runtime lease 走 Forge。
- 产品侧 facade 都有明确边界职责，不存在只转发函数名的空壳。
- clippy 以 `-D warnings` 通过。
- workspace `missing_docs` 警告清零（`[workspace.lints.rust]` 已启用 `missing_docs = "warn"`，新增公共 API 必须带 rustdoc）。

做到这些，新项目才算真正接上 Forge，而不是把 Forge 当成零散工具箱。 

观测组件提供实例级 metrics 记录、Prometheus/OTLP 双导出和生命周期管理；初始化本地 logging 不代表已组合 OTel layer，traces/logs 集成仍是未来工作。

HTTP / crypto 的 alpha.1 后续 feature 拆分：产品显式为 `aster_forge_http` 选择 `json`、`form`、`query`、`multipart`、`stream`、`blocking`、`http2`、`charset`、`system-proxy` 和所需 TLS 后端；`aster_forge_crypto` 显式选择 `password`、`sha256`、`hmac`、`secret-envelope`。默认 HTTP 无 TLS、crypto 无算法；不能靠同一 workspace 中其他成员的 feature 合并补齐。参见 [HTTP feature/TLS 合同](/crates/aster_forge_http/#cargo-features-与-tls-后端) 和 [crypto 接入](/crates/aster_forge_crypto/#cargo-接入)。
