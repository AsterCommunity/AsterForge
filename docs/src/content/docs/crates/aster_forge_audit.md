---
title: "aster_forge_audit"
---

> API 参考：[docs.rs/aster_forge_audit](https://docs.rs/aster_forge_audit)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_audit` 提供 Aster 产品共享的 audit runtime component，并拥有 audit log 表 `aster_forge_audit_logs`：表的 entity、store、Forge 迁移条目、旧表导入和缓冲写入器都在这个 crate 里（RFC 0001 领域自有表，audit 是第一个试点）。它不定义产品审计动作，也不接管 audit presentation；它把 Aster 服务里重复的 shutdown 生命周期、batch/delayed flush、queue overflow 和显式 writer ownership 收敛到统一实现。

## 适用场景

- 产品有 audit log manager，需要在 shutdown 时 flush buffer。
- 产品希望在 HTTP / mail / task 停止后记录 `server_shutdown` 这类进程生命周期审计事件。
- 产品已经使用 `aster_forge_runtime::AsterRuntime` component 模式，希望 audit 组件参与同一份 shutdown dependency graph。
- 产品希望 database shutdown 自动等待 audit flush 完成。
- 产品使用 Forge `aster_forge_audit_logs` store，希望复用同一套批量阈值、延迟 flush 和 queue overflow direct-write 行为。

不适合放在这里的内容：

- 产品 `AuditAction` enum。
- 产品 audit detail JSON schema。
- 管理后台展示文案、权限和过滤规则。
- 审计配置 key、默认记录动作和敏感字段策略。
- 产品 presentation、权限和统计口径。

## Cargo

运行时 crate（用 store 和缓冲 writer）的 `Cargo.toml`：

```toml
[dependencies]
aster_forge_audit = { git = "https://github.com/AsterCommunity/AsterForge", features = ["store"] }
```

跑迁移的 crate（产品的 migration crate）的 `Cargo.toml`：

```toml
[dependencies]
aster_forge_audit = { git = "https://github.com/AsterCommunity/AsterForge", features = ["migrations"] }
```

| Feature | 内容 |
| --- | --- |
| （默认） | 只有 lifecycle component，不依赖数据库。 |
| `store` | `aster_forge_audit_logs` 表：`AuditLogStore`（`ForgeStore`）、facade 类型和缓冲 `AuditWriter`。只读写、不跑迁移的消费方只开这个，依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`（CI 的 `check-db-runtime-isolation.py` 检查）。 |
| `migrations` | 依赖 `store`；本领域的迁移集合 `migrations()` 和旧表导入 `legacy`。 |
| `database-container-tests` | 测试专用：PostgreSQL / MySQL 容器测试，产品不要启用。 |

两个 feature 都不选数据库 TLS 后端（RFC 0001 未决问题 1）：产品在 `aster_forge_db` 上选一次（默认 `rustls`），Cargo 的 feature 合并会让整棵树用上它。这个 crate 不依赖 `aster_forge_mail`：关机顺序由产品显式传入（见下节）。

## Component

核心组件名和 shutdown phase 由 Forge 固定：

```text
audit_logs     -> no default dependency
audit_manager  -> depends_on audit_logs
```

常量：

- `AUDIT_LOGS_COMPONENT`
- `AUDIT_MANAGER_COMPONENT`
- `SERVER_START_AUDIT_PHASE`
- `SERVER_SHUTDOWN_AUDIT_PHASE`
- `AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE`

每个构造函数都显式接收 `shutdown_dependencies`：`server_shutdown` 记录要等哪些组件停完（比如 `aster_forge_mail::MAIL_OUTBOX_COMPONENT`、`BACKGROUND_TASKS_COMPONENT`），没有就传 `&[]`。Forge 不再按 feature 隐式补依赖。

不使用 DB buffer 的产品可以提供资源和三个 hook。hook 内部处理错误并返回 `()` 时，
使用 `audit_component_infallible(...)`。使用 DB buffer 时优先使用下方的
`audit_component_with_writer(...)`，由 Forge 明确启动并停止 writer：

```rust
aster_forge_audit::audit_component_infallible(
    resources,
    &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
    |resources| async move { record_server_start(&resources).await },
    |resources| async move { record_server_shutdown(&resources).await },
    |()| async move { stop_product_audit_sink().await },
)
```

`record_server_start` 和 `record_server_shutdown` 是产品语义，所以仍然留在产品仓库。Forge 只保证 startup phase、shutdown phase 和 manager flush 使用同一套 lifecycle graph：server start 作为 required startup phase 执行；server shutdown 在调用方声明的依赖之后、`audit_manager` flush 之前执行。

如果 hook 需要把错误传播给 runtime phase，使用 `audit_component(...)`，三个 future
返回 `Result<(), String>`。Forge 同时保留 fallible 和 infallible 入口，不要求产品为了
公共 API 改变自己的错误策略。

产品传入 `&[MAIL_OUTBOX_COMPONENT]` 时的关机图：

```text
mail_outbox    -> depends_on background_tasks
audit_logs     -> depends_on mail_outbox
audit_manager  -> depends_on audit_logs
```

`MAIL_OUTBOX_COMPONENT` 这个常量不需要启用 mail 的 `runtime-component` feature；只有产品实际注册 mail outbox drain 组件时，才需要在 `aster_forge_mail` 上启用 `runtime-component`。

需要传播 hook 错误时使用 fallible 变体 `audit_component(...)`，参数相同。不要在产品侧手写 tuple 去拼
`server_start_audit_component(...)`、`server_shutdown_audit_component(...)` 和
`audit_manager_component(...)`。如果产品确实需要拆开注册，也应该使用这些 component
factory，再由产品聚合 component 统一注册 bundle。不要在产品侧直接调用低层 registry
注册函数。

## Database

audit runtime component 只管生命周期。表 `aster_forge_audit_logs` 由本 crate 的 `store` feature 拥有：

```text
aster_forge_audit_logs
  id            bigint primary key
  user_id       bigint not null default 0
  action        varchar(64) not null
  entity_type   varchar(64) not null
  entity_id     bigint null
  entity_name   varchar(255) null
  details       text null
  ip_address    varchar(128) null
  user_agent    varchar(512) null
  created_at    timestamp / datetime(6)
```

索引：`idx_aster_forge_audit_logs_created_at`、`_action`、`_user_id`、`_action_created_user`、`_created_id`、`_user_created_id`、`_action_created_id`、`_entity_type_created_id`。

### 迁移与启动

表和全部索引由本 crate 的迁移集合创建。产品 extend 它，启动时走 `run_product_migrations`，再用返回的 `ForgeReady` 构造 store：

```rust
use aster_forge_db::ForgeStore;

let forge = aster_forge_db_migration::ForgeMigrations::new()
    .extend(aster_forge_audit::migrations());
let ready = aster_forge_db_migration::run_product_migrations::<Migrator>(&db, forge, &options).await?;
let audit = aster_forge_audit::AuditLogStore::connect(&ready)?;
```

- 条目以 `com.astercosm.forge.audit/m20261204_000001_audit_logs` 记录在 `aster_forge_migrations`；领域常量 `aster_forge_audit::DOMAIN` 同时是 store 的 `ForgeStore::DOMAIN`。
- 没有 extend audit 时，`AuditLogStore::connect` 在启动时失败（`StoreNotReady`），写明缺失的表和要 extend 的领域；列缺失时 `run_product_migrations` 返回 `ForgeMigrationsError::Schema`，逐列列出。同一领域 extend 两次是装配错误；历史里有本次构建不认识的 audit 条目时返回 `UnknownHistory`，不做任何修改。
- 只跑运行时、不跑迁移的消费方用 `SchemaPreflight::new(&db).require::<AuditLogStore>().run().await?` 得到 `ForgeReady`。
- store 只在启动时构造一次，之后 clone（共享连接池）。

采用之前建过旧表 `audit_logs` 的产品：旧 migration 改用 `aster_forge_audit::legacy` 的冻结 builder（`create_audit_logs_table` 等，原来在 `aster_forge_db_migration::legacy`），再追加一条导入 migration：

```rust
async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    aster_forge_audit::legacy::import().run(manager).await?;
    Ok(())
}
```

导入保留 id（PostgreSQL 的序列会移到导入值之后），先检查再改动，校验行数后提交，最后删旧表，可重复执行；详细保证见 `aster_forge_db_migration` 文档的旧表导入一节。

### Store

entity 和行类型是 crate 私有的，产品只能通过 `AuditLogStore` 读写（`compile_fail` doctest 保证外部无法引用 `Entity`、`Model`、`ActiveModel`、`Column`）：

```rust
let entry: aster_forge_audit::AuditLogEntry = audit
    .create(aster_forge_audit::AuditLogCreate {
        user_id: ctx.user_id,
        action: action.as_str().to_string(),
        entity_type: entity_type.as_str().to_string(),
        entity_id,
        entity_name: entity_name.map(ToOwned::to_owned),
        details: details.map(|value| value.to_string()),
        ip_address: ctx.ip_address.clone(),
        user_agent: ctx.user_agent.clone(),
        created_at: chrono::Utc::now(),
    })
    .await?;
```

| 方法 | 说明 |
| --- | --- |
| `create` / `create_in(txn, ..)` | 写一行，返回 `AuditLogEntry`；`_in` 在产品事务里写，随产品数据一起提交或回滚。只有一条 `INSERT`，不回读：返回值由请求和 insert 报告的 id 构造，与之后读到的行在三个后端上完全相同。行写入之后不再有任何可能失败的步骤，不会把已写入的行报成失败。可重试的错误（锁超时、死锁）只会来自 insert 本身，此时没有写入；insert 自身的响应丢失（连接断开）时结果未知，和任何写操作一样，这类错误不归为可重试，调用方若仍要重试，须先核对表里是否已有这一行。 |
| `create_many` / `create_many_in(txn, ..)` | 先校验全部请求，再一条语句写入；有一条非法则什么都不写，空批次直接返回。`_in` 的 `txn` 是任何 `InTransaction`：自己持有的事务传 `&txn`，`with_transaction` 回调里直接传 `txn`；在 `with_auth_transaction` 里直接传 `auth.transaction()`（已经是 `&TransactionRef`，不要再取引用）。 |
| `count_created_between(start, end)` | 统计 `[start, end)` 内的行。 |
| `count_created_between_with_actions` | 同上，限定 action；action 列表为空返回 0。 |
| `count_distinct_users_created_between_with_actions` | 统计正数 user id 的去重数（系统事件 `0` 不计）。 |
| `delete_before(cutoff)` | 删除 `created_at < cutoff` 的行，返回删除数。 |
| `find_with_filters_cursor(AuditLogQuery)` | 按 `(created_at, id)` 倒序 cursor 分页，`limit` 限制在 `1..=200`。 |

错误类型是 `AuditLogStoreError`：

- `InvalidEntry { field: AuditLogField, problem: AuditLogFieldProblem }`：写入前的校验失败，不碰数据库，原样重试会同样失败。`problem` 是 `Empty`、`TooLong { max_bytes }`、`Negative`（`user_id < 0`）、`ContainsNul`（字符串里有 NUL 字符：PostgreSQL 的文本列存不了，所以三个后端一律在写入前拒绝）或 `OutOfRange`（`created_at` 不在 1000-01-01 到 9999-12-31 UTC 之间，即 MySQL `datetime(6)` 的范围）。按变体匹配，不要解析文案。

`created_at` 按微秒存储：这是三个后端都能保存的最细精度，更细的部分在写入前统一截断（向下取整），`create` 的返回值、`create_many` 写入的行和之后的读取结果都是截断后的值。

字段上限（字节）：`action`、`entity_type` 64，`entity_name` 255，`ip_address` 128，`user_agent` 512，`details` 65,535。`details` 列在 MySQL 上是 `TEXT`，最多 65,535 字节；这个上限在 Rust 里对三个后端统一校验，所以三个后端接受的记录相同，MySQL 也不会在非严格 `sql_mode` 下悄悄截断。
- `Database(DbError)`：数据库操作失败。`Display` 固定为 “the audit log database operation failed”，不带驱动文本（驱动错误可能带出行里的值）；`DbError` 在变体里，也是 `source()`，保留驱动分类（可重试、提交结果未知、唯一约束、锁超时等）。

`find_with_filters_cursor` 在一个只读快照（`aster_forge_db::transaction::with_read_snapshot`）里先数总数、再取这一页，所以 `total`、`items` 和 `has_more` 来自同一个提交状态：`total` 数的是这个快照里所有匹配的行（不只是当前页），`items` 是同一快照里的这一页，`has_more` 与两者一致。并发写入只会在下一次查询的快照里出现。

### Buffered writer

启用 `store` 后，用 store 显式创建 `Arc<AuditWriter>` 放到产品资源里。构造不创建 worker、
timer 或执行数据库操作。默认 queue capacity 为 4096，batch size 为 100，部分批次延迟
1 秒；默认 overflow 为额外一个有界 direct-write slot。

```rust
use std::{sync::Arc, time::Duration};
use aster_forge_audit::{AuditWriter, audit_component_with_writer};

let writer = Arc::new(AuditWriter::new(audit.clone()));
let component = audit_component_with_writer(
    writer.clone(),
    writer.clone(),
    Duration::from_secs(5),
    &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
    |writer| async move {
        writer.record(product_server_start_request()).await
            .map(|_| ()).map_err(|error| error.to_string())
    },
    |writer| async move {
        writer.record(product_server_shutdown_request()).await
            .map(|_| ()).map_err(|error| error.to_string())
    },
);
// 注册 component；数据库关闭必须 depends_on AUDIT_MANAGER_COMPONENT。
```

完整 bundle 先注册 `audit_writer_start` required startup，再执行产品 server-start hook。
shutdown 顺序为 producer/mail drain → server-shutdown hook → writer begin_drain/flush/stop
→ database close。数据库组件必须声明依赖 `AUDIT_MANAGER_COMPONENT`；原有稳定组件名和
shutdown phase 名继续保留。`AsterRuntime::run()` 会在所有 shutdown phase 执行后，
将 drain 等失败作为 `AsterRuntimeError::Shutdown { report }` 返回产品；startup 中断时也
保留 cleanup report。startup hook panic 遵循 required 策略并进入清理；
产品 `before_shutdown` hook panic 同样会执行 audit drain 和数据库关闭，再返回
`AsterRuntimeError::BeforeShutdown { shutdown_report }`。没有 mail outbox 的 follower 传
`&[BACKGROUND_TASKS_COMPONENT]` 这样的生产者依赖即可，不要为了凑依赖注册占位组件。已有 lifecycle factory 的高级集成可以单独注册
`audit_writer_component(writer, drain_timeout)`，但必须在 server-start hook 前注册，
且不要再注册另一个 `audit_manager_component` 或含 flush 的完整旧 hook bundle。

产品完成 action/entity/detail 到 `AuditLogCreate` 的映射后，调用
`writer.record(request).await` 并处理结果：

- `Queued`：仅接收到内存，不代表持久化。mandatory 策略不能仅检查此结果。
- `DirectPersisted`：仅本次 overflow 记录已提交，不代表 queued batch 提交。
- 错误为 `AuditRecordError`（`Invalid { field, problem }` / `NotRunning` / `Full` / `DirectFailed(WriteFailure<AuditLogStoreError>)`）。它**不携带记录内容**：被拒绝的记录直接丢弃，`Debug` / `Display` 打日志不会泄露 action、实体名或 details。
- `NotRunning` / `Full`：未接受记录。不要重试或改走另一条写入路径；确实需要重试的产品在调用前自行 clone。
- `DirectFailed(failure)`：已接受的 direct record 仍保留在 writer，之后可能被持久化，再写一次会产生重复；错误保留原始 `DbError`。

需要自定义容量、延迟、拒绝 overflow 或有界观测事件时，使用
`AuditWriter::with_config(store, config, OverflowPolicy, events)`。
每个 writer 有独立的队列、worker、取消 token、状态和计数。batch capacity 包含在途记录，
direct slot 仅允许一个未确认记录，两条 lane 由同一 worker 公平调度。

每个 chunk 使用 Forge transaction/store 写入。事务内不自动重试：锁冲突等已知安全失败
标为 Retryable，参数/约束失败标为 Permanent，提交结果不确定标为 UnknownCommit。
`WriteFailureCause::Persistence` 保留原始错误及其 driver classification；sink panic 或
在途取消均保守标记为 UnknownCommit。失败 chunk 不从内存删除，也不计入 persisted。
`retry_failed()` 只显式恢复 Retryable，未知提交必须由产品核对数据库后决定恢复方式。
`snapshot().batch_failure_records` 标识队首受失败影响的记录数，后续记录尚未尝试。
`unconfirmed()` 返回原始请求，stop 后快照稳定。

手工生命周期调用使用 Tokio `Instant` deadline：

```rust
writer.start().await?; // 只允许一次；使用 component 时不要重复调用
writer.record(request).await?;
writer.flush(tokio::time::Instant::now() + Duration::from_secs(5)).await?;
let report = writer.stop(tokio::time::Instant::now() + Duration::from_secs(5)).await;
let remaining = report.snapshot.queued + report.snapshot.direct_pending;
```

stop 停止 admission，等待已接受写入直到 deadline 或不可继续的失败，再取消并 join worker。
超时时返回未确认记录数和原始错误，runtime phase 同时说明 worker 已 join、数据库可进入
后续关闭阶段。部分失败时继续 drain 另一条正常 lane；重复、并发 stop 安全。取消 direct
等待方或 flush future 不会丢弃已接受记录。取消 stop 等待方后仍需另一次 stop 完成 join。
产品应保留 writer 句柄，在失败退出前获取 `unconfirmed()` 并执行自己的恢复策略。

启用 `store` 后，可使用
`preserve_unconfirmed(writer, directory)` 将残留记录写入私有的
`audit-<uuid>.json`。文件包含 `version: 1`、队列/失败分类和完整记录，并使用临时文件加
rename 原子发布；Forge 永远不会自动重放这些记录，产品或运维必须先核对数据库提交结果。
`finish_audit(result, writer, directory, timeout)` 在返回前完成 stop 和保全；残留记录会返回包含原始服务错误及恢复路径的错误。目录路径必须不含符号链接，已有恢复目录须属于当前用户且权限为 `0700`；macOS 还拒绝扩展 ACL，其他非 Unix 平台保守返回 Unsupported。祖先目录由产品/OS 信任，不防御相同 UID 的恶意进程。

`flush(deadline)` 在 future 首次 poll 时固定已接收范围，batch 和 direct 必须分别确认。
后续记录不会延长等待，其失败不会污染先前已确认范围；过期 deadline 不发起新的强制
写入，空范围仍可成功。正常 threshold/timer 或其他 flush 请求仍可独立写入。
service future panic 时，`AsterRuntime` 仍执行 audit drain、worker join 和数据库关闭，
再返回 `AsterRuntimeError::Service { shutdown_report, before_shutdown_panicked }`。
关闭阶段超时取消时，即使产品 future 的析构 panic，也会记录 failed phase 并继续
audit drain、writer join 和数据库关闭；service future 完成后的析构 panic 同样进入清理。
root token 和独立 service token 在清理前都会取消，供产品 worker 退出；取消 run future
只能通知取消，不能替代显式等待完整 drain。

Observer 使用调用方提供的有界 Tokio mpsc channel，writer 仅 try_send，绝不执行用户
callback；慢 consumer、panic 或关闭 channel 不影响审计持久化，丢弃事件数可查。

### 迁移：旧入口直接删除

本次不提供兼容层。替换关系：

| 删除的 API | 新接入方式 |
| --- | --- |
| `AuditLogManager` | 产品资源持有 `Arc<AuditWriter>` |
| `init_global_audit_log_manager` / `global_audit_log_manager` | assembly 构造 writer，runtime component 显式 start |
| `record_audit_log` | `writer.record(request)`，显式处理 admission/error |
| `flush_global_audit_log_manager` | `writer.flush(deadline)` |
| `shutdown_global_audit_log_manager` / `cancel` | `writer.stop(deadline)` 并检查 remaining/failure |
| `write_audit_log_direct` | `AuditLogStore::create` / `create_in(txn, request)`，传播错误 |

startup/未初始化时不再隐式 direct fallback。事务内 mandatory audit 使用 `AuditLogStore::create_in`，
与产品业务更新放在同一事务，并由产品映射错误；best-effort 策略也应显式处理记录拒绝、
缓冲写失败和 drain failure。产品 action/detail、脱敏、权限和展示继续留在产品仓库。

### 迁移：RFC 0001 第 2 阶段（audit 拥有自己的表）

| 删除的 API | 新接入方式 |
| --- | --- |
| `aster_forge_db` 的 `audit-log` feature 与 `audit_log` 模块 | `aster_forge_audit` 的 `store` feature |
| `aster_forge_db::AuditLogDbStore::new(db)` | `AuditLogStore::connect(&ready)`（`ready` 来自 `run_product_migrations` 或 `SchemaPreflight`） |
| `create_audit_log_row` / `create_audit_log_requests` / `create_audit_log_rows` 等自由函数 | `AuditLogStore` 的方法；事务内写入用 `create_in` / `create_many_in` |
| `AuditLogDbStore::create_many(Vec<ActiveModel>)`、`create_many_requests` | `create_many(Vec<AuditLogCreate>)` |
| `audit_log::Model`（查询结果） | `AuditLogEntry` |
| `aster_forge_db_migration` 的 `audit-log` feature 与 `audit_log_migrations()` | `aster_forge_audit` 的 `migrations` feature 与 `aster_forge_audit::migrations()` |
| 条目 `com.astercosm.forge.audit/m20261202_000103_audit_logs` | `com.astercosm.forge.audit/m20261204_000001_audit_logs`（#170 之后的条目都未发布，不做兼容） |
| `aster_forge_db_migration::legacy::{create_audit_logs_table, …, AUDIT_LOG_*}` | `aster_forge_audit::legacy::{…}`，内容不变 |
| `LegacyImport::audit_logs()` | `aster_forge_audit::legacy::import()` |
| `AuditWriter::new(DatabaseConnection)` | `AuditWriter::new(AuditLogStore)` |
| 返回 `aster_forge_db::DbError`（校验失败是 `non_retryable` 文本） | 返回 `AuditLogStoreError`：校验失败是 `InvalidEntry { field, problem }`，数据库失败是 `Database(DbError)`；writer 的 `flush`/`stop`/`snapshot` 和 `WriteFailure` 都改用它 |
| `AuditRecordError::Invalid(DbError)` | `AuditRecordError::Invalid { field, problem }` |
| `created_at` 超出 1000-01-01 到 9999-12-31（UTC）：MySQL 报数据库错误，PostgreSQL、SQLite 照存 | 返回 `InvalidEntry { field: CreatedAt, problem: OutOfRange }`，不写入 |
| 字符串里的 NUL 字符：PostgreSQL 报数据库错误，SQLite、MySQL 照存 | 任何字符串字段含 NUL 都返回 `InvalidEntry { field, problem: ContainsNul }`，不写入 |
| `create` / `create_in` 在没有 `RETURNING` 的后端（MySQL；SQLite 取决于 sea-orm 的 `sqlite-use-returning-for-3_35` 是否被 feature 合并打开）插入后再按 id 回读；行已提交而回读失败（锁超时、断连）时报可重试的 `Database(..)`，重试会写出第二行 | 一条 `INSERT`，不回读，返回值由请求和 insert 报告的 id 构造（#211） |
| `created_at` 的亚微秒部分：SQLite 原样存纳秒，MySQL 向下截断，PostgreSQL 驱动按距 2000-01-01 的微秒数向零截断（2000 年以前的时间因此进位） | 三个后端写入前统一向下截断到微秒 |
| `details` 不限长度（PostgreSQL、SQLite 接受任意长度；MySQL 超过 65,535 字节时报错或截断） | `details` 最多 65,535 字节，超出返回 `InvalidEntry { field: Details, problem: TooLong { max_bytes: 65_535 } }`，不写入 |
| feature `db-writer` / `db-writer-native-tls` | `store`（不再选 TLS 后端） |
| feature `mail-outbox-dependency` 和按它补默认依赖的构造函数 | 每个构造函数显式传 `shutdown_dependencies`；原来的 `*_after` 变体改名为不带后缀的名字 |

## 产品边界

产品侧通常保留：

- typed `AuditAction` 和 `AuditEntityType`。
- `should_record(action)` 和 runtime config 映射。
- detail struct、serde schema 和脱敏规则。
- admin API 的查询、权限、分页和展示模型。
- 哪些 action 归入登录活跃、Yggdrasil API 调用或管理操作。

Forge 侧承接：

- shutdown component 名称、依赖和 phase。
- `server_shutdown` hook 与 manager flush 的顺序。
- 调用方持有的 `AuditWriter`、显式生命周期、默认 buffering policy 和分类失败恢复边界。
- `aster_forge_audit_logs` 表：entity、`AuditLogStore`、迁移条目、旧表导入。
- 通用 cursor query、count、distinct user count、delete 和写入。

测试覆盖：表由本 crate 的迁移经 `run_product_migrations` 建出（不用 `create_table_from_entity`），在 SQLite、PostgreSQL、MySQL 上验证启动契约（extend 后可 connect、未 extend 时缺表、删列后缺列、重复 extend、未知历史）、schema 与 entity 一致、facade 往返和各操作的边界、`create` 的返回值等于重新读取的行（含 1970、2000 年前和范围两端的亚微秒时间）、insert 之后的失败不会让 `create` 报错（暂停点 `audit_log_create.after_insert` 加锁超时）、旧表导入；writer 侧覆盖构造无后台工作、startup 边界、threshold/delayed/manual flush、overflow 和在途容量、批次原子失败、原始错误、未知提交不重放、取消、drain timeout、并发 producer/stop、observer 隔离及数据库关闭顺序。

运行 `cargo test -p aster_forge_audit`、`cargo test -p aster_forge_audit --features migrations`（SQLite）、
`cargo test -p aster_forge_audit --all-features`（含 Docker PostgreSQL / MySQL 测试与 doctest）、
`cargo test -p aster_forge_runtime --all-features` 和相关 crates 的 Clippy。这个边界避免 Drive、Yggdrasil 和后续 Aster 服务在表结构、shutdown 顺序、批量写入和索引名上继续分叉，同时不把业务审计语义塞进共享 crate。

## 入队前字段校验

`AuditWriter::record` 复用 `AuditLogCreate::validate()`，在队列和 direct-overflow admission 前拒绝确定性非法字段，返回 `AuditRecordError::Invalid { field, problem }`，记录被丢弃。非法记录不占容量、不触发数据库 I/O，也不阻塞后续正常审计。调用方穷尽匹配必须处理新变体。真正的数据库失败仍按原语义保留记录，永久失败和未知提交不会自动重放。
