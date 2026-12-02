---
title: "aster_forge_db"
---

> API 参考：[docs.rs/aster_forge_db](https://docs.rs/aster_forge_db)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_db` 提供 SeaORM 相关的共享基础设施：数据库连接、连接关闭、查询重试、分页构造、搜索 query 处理、排序 helper、事务封装、runtime lease 数据库 store、scheduled task catalog 数据库 store、system config store、mail outbox store 和 audit log store。Migration 执行协调和 migration-only schema helper 由 `aster_forge_db_migration` 提供。

只用表功能（store、facade、`verify_schema`）的程序只依赖 `aster_forge_db`：表 feature（`runtime-lease`、`scheduled-task`、`mail-outbox`、`audit-log`、`system-config`）不会把 `aster_forge_db_migration` 或 `sea-orm-migration` 拉进依赖树（CI 用 `scripts/ci/check-db-runtime-isolation.py` 检查）。建表由拥有 schema 的组件运行 `aster_forge_db_migration::run_product_migrations` 完成，可以是另一个二进制或迁移 CLI。表、列、索引名的唯一来源是 `aster_forge_db::schema`（供 migration crate 使用）；这个 crate 不含 DDL，也不知道 migration 条目名。

## 适用场景

原生池观测使用 `DbHandles::record_pool_metrics("main", &dyn MetricsRecorder)`：调用方提供应用内唯一、静态、低基数的池身份，组合 writer/reader 角色形成 `main.writer` / `main.reader`，多个 DbHandles 必须使用不同身份（如 main/audit），不能从 URL、凭据或用户输入生成。只读 SQLx idle/used/真实 max，不执行 SQL/Ping。独立 SQLite reader 单独采样，复用 writer 不伪造 reader。mock/disconnected 无原生统计，省略。SQLx 未公开累计等待和获取阶段超时，当前不伪造这些指标。

- 多数据库 URL 连接和连接池配置。
- `DbHandles` 管理读写连接并在 shutdown 时关闭。
- transient 数据库错误重试。
- SeaORM 查询分页、排序、全文搜索条件复用。
- 事务 helper：提交副作用（`with_effects`）、读快照（`with_read_snapshot`）、与后端无关的加锁读取（`lock::LockingSelect`）。
- 多实例 runtime lease 的默认数据库表和 store。
- 多实例 scheduled task catalog 的默认数据库表和 store。
- system config 的默认数据库表、唯一索引、实体和 store。
- mail outbox 的默认数据库表、索引和 dispatch store。
- audit logs 的默认数据库表、索引和基础写入/统计 store。

不适合放在这里的内容：

- 产品业务实体和产品专属 migration。
- repository 业务查询。
- 权限过滤。
- 数据库配置来源和加密存储。

## Runtime Leases

模块：`runtime_lease`

`RuntimeLeaseDbStore` 是 `aster_forge_runtime::RuntimeLeaseStore` 的 SeaORM 实现，用来协调多实例服务里的 process-level singleton worker group。它只管理 `aster_forge_runtime_leases` 表，不管理产品任务表。

表结构由 Forge 维护：

```text
aster_forge_runtime_leases
  lease_id          primary key
  owner_id          current process/node owner
  expires_at        takeover deadline
  last_renewed_at   last successful acquire/renew
  created_at
  updated_at
  generation        fencing token：每次获得 +1，续约和释放不变
```

这张表（`aster_forge_runtime_leases`）由 Forge 自己的迁移器 `aster_forge_db_migration::ForgeMigrator` 创建（见 `aster_forge_db_migration` 文档“Forge 自有表的 migration”），产品启动时经 `run_product_migrations` 先于自己的 migration 运行它，不复制列定义，也不调用建表 builder。

- 采用之前用自己的 migration 建过旧表 `runtime_leases` 的产品：旧 migration 改用 `aster_forge_db_migration::legacy` 的冻结 builder，追加一条导入 migration；租约是短期状态，推荐 `LegacyImport::runtime_leases().discard(manager)`。
- `RuntimeLeaseDbStore` 在第一次操作（或 `verify_schema()`）时检查表和它读写的每一列，每个 store（含其 clone）成功后只检查一次；缺失时返回 `RuntimeLeaseStoreError::SchemaOutdated(SchemaGap)`，按名称指出缺失的表或列（`SchemaGap::Table` / `SchemaGap::Columns`），不提 migration 条目名。检查失败不缓存，运行 migration 后无需重启即可通过。产品可以在启动时调用 `verify_schema()` 提前失败。
- 采用 `aster_forge_runtime_leases` 的版本要硬切换：旧实例使用旧表 `runtime_leases`，新实例迁移前必须全部停止，否则两边会各自选出 leader。

运行时接入：

```rust
let store = aster_forge_db::RuntimeLeaseDbStore::new(writer_db.clone());
```

acquire 语义：

- 没有 row：插入并获得 lease，`generation = 1`。
- row 已过期，或 row 属于同 owner：按读到的 generation 做 compare-and-set，更新 owner/expiry，`generation + 1`，并获得 lease。读取到同一 generation 的并发获得只有一个胜出；同一 owner 的请求若读取到更新后的 generation，仍可以再次获得（得到下一个 generation），不会有两个获得拿到同一 generation。
- row 属于其他未过期 owner：返回 standby owner，generation 不变。

renew 和 release 都要求 `lease_id + owner_id + generation` 匹配，renew 永不改变 generation。release 不删除 row，而是把 `expires_at` 设为 Unix epoch 作为“已释放”标记：任何获取方无论本地时钟如何都视其为已过期、立即可获取；释放之后才到达数据库的续约会被拒绝，不能让 lease 复活；自然过期但尚未被接管的 lease 仍可由原 owner 续约。generation 保留，下一次获得仍然拿到更大的值。不要手动删除 `aster_forge_runtime_leases` 的 row，删除会让 generation 从 1 重新开始，过期 fence 可能再次匹配。

### 用 fence 保护破坏性任务

lease 的完整保证见 `aster_forge_runtime` 文档的“保证与边界”。破坏性的 leased 任务（例如 blob 清理）应把副作用的提交放进一个先检查 fence 的事务：

```rust
use aster_forge_db::runtime_lease::{RuntimeLeaseFenceError, check_runtime_lease_fence};

with_transaction(&writer_db, async |txn| {
    check_runtime_lease_fence(txn, &fence).await?;
    // 在同一事务里删除/标记 blob row，提交后再做幂等的物理清理。
    delete_orphan_blob_rows(txn, batch).await?;
    Ok::<_, ProductError>(())
})
.await?;
```

- PostgreSQL/MySQL 上，检查用 `SELECT ... FOR UPDATE` 锁住 lease row：接管时更新同一行的 `UPDATE` 会等待这个事务结束，所以受保护的写入要么在接管前提交，要么在接管后被拒绝。SQLite 上同一进程内由单连接 writer 串行化；另一个进程的接管会让本事务之后的写入因 `SQLITE_BUSY` 失败（见 `lock` 模块）。
- 检查失败返回 `RuntimeLeaseFenceError::Superseded { held, current }`（`is_superseded()`），读不到 lease row 时 `current` 为 `None`；数据库错误为 `RuntimeLeaseFenceError::Database`。产品把它映射到自己的错误并让事务回滚，不要按消息字符串分类。
- 只检查 generation 和 owner，不检查 `expires_at`：已过期但还没有人接管的 lease 仍然可以安全写入，也不依赖主机时钟。
- 行锁也会阻塞本 leader 自己的续约，受保护事务要短；长时间批处理应分成多个小事务，每个事务各自检查 fence。
- fence 只保护事务内的数据库写入。事务外的副作用（对象存储删除、外部调用）应由已提交的数据库状态驱动并保持幂等，例如先在受保护事务里删除 blob row，再删除物理对象。

## Scheduled Tasks

模块：`scheduled_task`

`ScheduledTaskDbStore` 是 `aster_forge_tasks::ScheduledTaskStore` 的 SeaORM 实现，用来协调多实例服务里的固定周期任务。调度 DTO 和 runner trait 归 `aster_forge_tasks` 所有；这个 crate 只管理 `aster_forge_scheduled_tasks` 表的 schema 和 SeaORM store，不替产品执行任务，也不替代产品自己的 `background_tasks` 表。

claim 生命周期有三个条件更新，全部以 task id + owner id + `last_claimed_at` 为 ownership 谓词：

- `claim_due`：原子认领 due firing，fresh claim 或未到期的 row 返回 `None`。
- `renew_claim`：任务体执行期间延长 `claim_expires_at`，谓词不匹配（firing 已被其他 runtime 认领）返回 `false`，不更新任何 row。
- `complete_claim`：推进 `next_run_at` 并释放 claim，谓词不匹配返回 `false`。

表结构由 Forge 维护：

```text
aster_forge_scheduled_tasks
  task_id           primary key, usually namespace:task_name
  namespace         product namespace
  task_name         stable task wire name
  display_name      operator-facing display name
  next_run_at       next due time
  claim_owner_id    current runtime owner
  claim_expires_at  claim takeover deadline
  last_claimed_at
  last_finished_at
  created_at
  updated_at
```

这张表（`aster_forge_scheduled_tasks`）的建表和索引由 Forge 交付：产品启用 `aster_forge_db_migration` 的 `scheduled-task` feature，`ForgeMigrator` 的条目 `m20261202_000101_scheduled_tasks` 建出最终形状和全部索引（见 `aster_forge_db_migration` 文档“Forge 自有表的 migration”）。产品 migration 不复制列定义，也不调用建表 builder；之后的列变更只以新的 Forge 条目交付。采用之前建过旧表 `scheduled_tasks` 的产品用 `aster_forge_db_migration::legacy::LegacyImport` 导入，旧 migration 改用 `legacy` 的冻结 builder。

运行时接入：

```rust
let store = aster_forge_db::ScheduledTaskDbStore::new(writer_db.clone());
```

claim 语义：

- row 不存在：由 runner 先 ensure catalog row。
- `next_run_at` 还没到：不执行。
- row 已到期且没有 fresh claim：当前 runtime 写入 `claim_owner_id` 并执行。
- row 被其他 runtime fresh claim：跳过本轮。
- claim 过期：其他 runtime 可以接管，适合进程崩溃恢复。
- completion 要求 claim owner 和 claim timestamp 匹配，然后推进 `next_run_at` 并清理 claim。

推荐配合 `background_tasks.dedupe_key` 使用。`aster_forge_scheduled_tasks` 解决“谁跑这一次计划触发”，`background_tasks.dedupe_key` 解决“这一次触发最多写一条历史/业务任务 row”。

## System Config

模块：`system_config`

`SystemConfigDbBinding` / `SystemConfigDbStore` 提供 Aster 产品通用的 `aster_forge_system_config` 表结构、唯一索引、SeaORM entity、默认值 seed/repair、`upsert_prevalidated`、delete、lock、cursor 查询和可见 custom config 查询。配置定义、normalizer、dependency validator、runtime snapshot 和 reload diff 仍然归 `aster_forge_config`；这个 crate 只负责数据库持久化边界。

binding、owned store 和 `system_config::upsert_prevalidated()` 都原样保存传入的 storage string，不执行结构校验、normalizer 或 dependency validator。注册表只用于记录元数据；调用方必须先完成逻辑值校验，然后执行必要的产品秘密编码。`SystemConfigUpsert::value` 可以是与明文逻辑类型不同的加密 envelope，不能在 DB 层再次执行明文 normalizer。`is_sensitive` 只控制展示和审计脱敏，不自动加密。`ensure_system_value_if_missing()` 接收原始 storage string，遵守同样的前置条件；`ensure_defaults()` 则从 registry 获取已经完整规范化的默认 seed。

表结构由 Forge 维护：

```text
aster_forge_system_config
  id                 primary key
  key                stable config key, unique, varchar(128)
  value              storage string, list values are JSON text
  value_type         string/multiline/string_array/string_enum/string_enum_set/number/boolean
  requires_restart   whether hot reload can apply the value
  is_sensitive       whether API and audit output must redact the value
  source             system/custom
  visibility         private/public/authenticated
  namespace          optional product namespace
  category           product UI grouping category
  description        product-facing backend description
  updated_at
  updated_by         optional actor user id
```

这张表（`aster_forge_system_config`）的建表和索引由 Forge 交付：产品启用 `aster_forge_db_migration` 的 `system-config` feature，`ForgeMigrator` 的条目 `m20261202_000104_system_config` 建出最终形状和全部索引（见 `aster_forge_db_migration` 文档“Forge 自有表的 migration”）。产品 migration 不复制列定义，也不调用建表 builder；之后的列变更只以新的 Forge 条目交付。采用之前建过旧表 `system_config` 的产品用 `aster_forge_db_migration::legacy::LegacyImport` 导入，旧 migration 改用 `legacy` 的冻结 builder。

运行时接入：

```rust
static SYSTEM_CONFIG_STORE: aster_forge_db::SystemConfigDbBinding =
    aster_forge_db::SystemConfigDbBinding::new(
    &CONFIG_REGISTRY,
    DEPRECATED_SYSTEM_CONFIG_KEYS,
);

SYSTEM_CONFIG_STORE.ensure_defaults(writer_db).await?;
authorize_config_write(actor, key, visibility)?;
let lookup = runtime_config.snapshot();
let normalized = CONFIG_REGISTRY.value_to_storage_for_key(&lookup, key, &value)?;
let storage = encode_config_storage(key, &normalized)?; // 产品按需编码秘密。
let row = aster_forge_db::transaction::with_transaction(
    writer_db,
    async |txn| -> Result<aster_forge_db::system_config::Model, ProductError> {
        let row = SYSTEM_CONFIG_STORE
            .upsert_prevalidated(txn, aster_forge_db::SystemConfigUpsert {
                key,
                value: &storage,
                visibility,
                updated_by,
            })
            .await?;
        write_config_audit_redacted(txn, actor, &row).await?;
        Ok(row)
    },
).await?;
runtime_config.apply(decode_runtime_row(row.clone())?);
config_sync.publish_reload([row.key], aster_forge_config::ConfigNotificationSource::Api).await?;
```

示例中的权限、秘密编码/解码、审计和 `ProductError` 都由产品实现。写入和审计在事务内，快照和通知仅在成功提交后更新；`requires_restart` 配置保持旧运行值直到重启。提交后传播失败不能回滚数据库，产品需单独恢复传播。并发跨字段规则需要产品提供一致的 lookup 和锁定策略。完整校验链及示例见 [配置更新流水线](/crates/aster_forge_config/#更新流水线)。

旧 `upsert()` 调用点应改为 `upsert_prevalidated()`；这是明确前置条件的 API 改名，不改变存储行为。

如果产品确实需要把一个 owned `DatabaseConnection` 和 registry 绑成值对象，也可以使用 `SystemConfigDbStore::new(...)`。新产品通常优先用 `SystemConfigDbBinding`，因为 repository function 已经能从 runtime state 里拿到 reader/writer connection。

产品侧只保留有业务语义的边界：

- config key 常量、默认值函数和 `ConfigRegistry`。
- normalizer / dependency validator。
- 管理 API DTO、权限和 audit action/detail。
- 产品错误映射，例如把 `SystemKeyDeletionForbidden` 映射成 forbidden，把 `KeyNotFound` 映射成 not found。

API 展示可以用 Forge 的中间 presentation row，产品 DTO 只负责 API schema 和字段裁剪：

```rust
let presented = aster_forge_db::present_system_config(row, |error| {
    tracing::warn!(%error, "invalid stored config value");
});
```

运行时快照可以直接使用 Forge model，不需要产品再定义一份等价 entity：

```rust
let runtime_config = aster_forge_config::SyncRuntimeConfig::<
    aster_forge_db::system_config::Model,
>::new();
```

如果旧项目已经发布历史 migration，不要回改历史文件的行为；它们改用 `aster_forge_db_migration::legacy` 的冻结 builder，数据由导入 migration 搬到 `aster_forge_system_config`。

### System config 错误边界

需要产品区分的 store 失败以 `DbError::SystemConfig(SystemConfigError)` 返回，key 作为数据携带，
产品通过 `DbError::system_config_error()` 读取，不要解析 `to_string()` 的文本：

| 变体 | 产生路径 | 含义 |
| --- | --- | --- |
| `KeyNotFound { key }` | `lock_by_key`、`delete_by_key`；`upsert_prevalidated` 在冲突后或写后回读时 row 不存在（并发删除） | 没有该 key 的 row |
| `SystemKeyDeletionForbidden { key }` | `delete_by_key` | row 的 `source` 是 `system`，只能删除 `custom` row |
| `UnregisteredSystemKey { key }` | `ensure_system_value_if_missing` | 产品 registry 没有声明该 system key，属于产品接线错误，不是数据缺失 |
| `KeySpellingConflict { key, existing_key }` | `upsert_prevalidated`、`ensure_defaults` | 大小写或重音不敏感的 collation 把 key 匹配到拼写不同的已有 row，Forge 拒绝通过别名写入 |

`key` 始终是调用方传入的原样字符串（包括引号、空白和 Unicode），`SystemConfigError::key()` 对所有变体返回它。
这些错误都不可重试，`database_error_kind()` 为 `None`。`Display` 保留旧的
`non-retryable error: config key '…' not found` / `cannot delete system configuration '…'` 文本，只用于日志。
`SystemConfigError` 是 `#[non_exhaustive]`，产品匹配时保留兜底分支；真实数据库失败仍是
`DatabaseOperation` / `DatabaseOperationClassified`，`system_config_error()` 返回 `None`。
`find_by_key` 对缺失 key 返回 `Ok(None)`，不产生错误；分页参数溢出和 registry seed 生成失败仍是
`NonRetryable`，属于产品配置或调用错误。

产品 repository adapter 只保留状态码和产品文本的映射：

```rust
fn map_store_error(error: aster_forge_db::DbError) -> ProductError {
    use aster_forge_db::SystemConfigError;

    match error.system_config_error() {
        Some(SystemConfigError::KeyNotFound { key }) => {
            ProductError::not_found(format!("config key '{key}'"))
        }
        Some(SystemConfigError::SystemKeyDeletionForbidden { .. }) => {
            ProductError::forbidden("cannot delete system configuration")
        }
        _ => ProductError::from(error),
    }
}
```

产品对 `DbError` 的穷尽 `match`（例如 `From<DbError>`）需要为 `DbError::SystemConfig(_)` 增加一个分支，
通常按 `to_string()` 记录为内部错误；面向 API 的映射放在上面的 repository adapter 里。

## Audit Logs

模块：`audit_log`

`audit_log` 提供 Aster 产品通用的 audit log 表、意图级写入（`record_audit_log` / `record_audit_log_in`）、
列表与导出查询、统计和删除。产品仍然负责 typed action enum、detail schema、权限、展示和统计口径。

产品只通过这些 API 使用 `audit_logs`：entity、active model 和行结构是 crate 私有的，产品不构造行、不查询
entity、不对表写 SQL。读取返回 `AuditLogEntry`（字段与表列对应，`correlation_id` 是解析后的 `CorrelationId`）。
缺少的能力加到这里，而不是暴露表。

表结构由 Forge 维护：

```text
aster_forge_audit_logs
  id            primary key
  user_id       actor user id, system events use 0
  action        stable action wire value, varchar(64)
  entity_type   target entity type, varchar(64)
  entity_id     optional target entity id
  entity_name   optional target display name
  details       optional product-owned JSON text
  ip_address    optional client IP
  user_agent    optional user-agent
  created_at
  correlation_id optional correlation id, varchar(64), binary
```

这张表（`aster_forge_audit_logs`）的建表和索引由 Forge 交付：产品启用 `aster_forge_db_migration` 的 `audit-log` feature，`ForgeMigrator` 的条目 `m20261202_000103_audit_logs` 建出最终形状和全部索引（见 `aster_forge_db_migration` 文档“Forge 自有表的 migration”）。产品 migration 不复制列定义，也不调用建表 builder；之后的列变更只以新的 Forge 条目交付。采用之前建过旧表 `audit_logs` 的产品用 `aster_forge_db_migration::legacy::LegacyImport` 导入，旧 migration 改用 `legacy` 的冻结 builder。

`AuditLogDbStore` 的写入和查询方法首次调用时会检查 schema（每一列，包括 `correlation_id`），缺表或缺列时
返回 `DbError::SchemaOutdated(SchemaGap)`（按名字列出缺的表或列），不会退回旧 schema；只用 buffered writer 或自由
函数写入的产品在启动时调用 `AuditLogDbStore::verify_schema()` / `verify_audit_log_schema(db)` 尽早失败。

索引（全部由 Forge 条目创建）。时间、action、user 查询：

- `idx_aster_forge_audit_logs_created_at`
- `idx_aster_forge_audit_logs_action`
- `idx_aster_forge_audit_logs_user_id`

Aster 管理后台常见 cursor/aggregation 查询：

- `idx_aster_forge_audit_logs_action_created_user`
- `idx_aster_forge_audit_logs_created_id`
- `idx_aster_forge_audit_logs_user_created_id`
- `idx_aster_forge_audit_logs_action_created_id`
- `idx_aster_forge_audit_logs_entity_type_created_id`

`drop_index_if_exists` 接受任意 SeaORM `ConnectionTrait`。migration 传入 `manager.get_connection()` 即可；SQLite/PostgreSQL 使用原生 `IF EXISTS`，MySQL 由 Forge 查询 `information_schema.statistics` 后再执行 `DROP INDEX ... ON ...`，产品不需要复制数据库 metadata 查询。MySQL 索引随业务表或字段改名时，使用幂等的 `rename_mysql_index_if_exists`；它只在源索引存在且目标索引不存在时执行重命名。

运行时写入：

```rust
let store = aster_forge_db::AuditLogDbStore::new(writer_db.clone());

store
    .record(aster_forge_db::AuditLogCreate {
        user_id: ctx.user_id,
        action: action.as_str().to_string(),
        entity_type: entity_type.as_str().to_string(),
        entity_id,
        entity_name: entity_name.map(ToOwned::to_owned),
        details: details.map(|value| value.to_string()),
        ip_address: ctx.ip_address.clone(),
        user_agent: ctx.user_agent.clone(),
        created_at: chrono::Utc::now(),
        correlation_id: ctx.correlation_id.clone(),
    })
    .await?;
```

`correlation_id` 是 `aster_forge_utils::correlation::CorrelationId`（1–64 字节 `[A-Za-z0-9._:-]`）。它把一条事件链上
不同时间写入的条目连起来：请求侧条目（带客户端 IP/UA）和之后 outbox 投递时写的邮件条目（系统动作，不带 IP/UA）
共用同一个 id，管理端用 `AuditLogQuery { correlation_id: Some(..), .. }` 或导出过滤找回整条链。邮件条目不复制
请求侧的 IP、UA 或 actor。

写入入口：

- `record_audit_log(&DatabaseConnection, request)` / `record_audit_logs(&DatabaseConnection, requests)`：单独提交。
- `record_audit_log_in(&DatabaseTransaction, request)` / `record_audit_logs_in(&DatabaseTransaction, requests)`：在产品
  事务里写，和它描述的业务变更一起提交或回滚。参数类型就是事务，autocommit 连接传不进去。
- `AuditLogDbStore::record` / `record_many`：同上（autocommit），首次调用先检查 schema。

产品需要 typed action 给 API schema 用时，在产品边界把 `AuditLogEntry.action` 转回产品 enum，不保留自己的
audit entity。

通用查询：

```rust
let page = store
    .find_with_filters_cursor(aster_forge_db::AuditLogQuery {
        user_id: filters.user_id,
        action: filters.action.as_deref(),
        entity_type: filters.entity_type.as_deref(),
        entity_id: filters.entity_id,
        correlation_id: filters.correlation_id.as_ref(),
        after: filters.after,
        before: filters.before,
        limit,
        cursor,
    })
    .await?;
```

`AuditLogQuery` 固定按 `(created_at, id)` 倒序 cursor 查询，并把 `limit` 限制在 `1..=200`。这样 account/admin audit log 列表不需要在每个产品里重复写 cursor 条件。

按页码的管理端列表用 `find_audit_logs_page(db, &AuditLogFilters, AuditLogOrder, limit, offset)`（或
`AuditLogDbStore::find_page`），返回 `AuditLogPage { items, total }`：过滤条件与导出相同，排序键见
`AuditLogSort`，同方向 `id` 兜底，可空键排最后，`limit` 限制在 `1..=200`。深 offset 需要扫过跳过的行，
导出用下面的 snapshot + keyset 分页。

导出用的 snapshot + keyset 分页（`aster_forge_audit` 的 CSV 导出建在它上面，产品也可直接用）：

- `audit_log_export_snapshot(db, &AuditLogFilters)`：取匹配行的最大 id 和该 id 以内的行数，没有匹配时返回 `None`。
- `find_audit_log_export_page(db, &filters, AuditLogOrder, snapshot, cursor, limit)`：返回 cursor 行之后的一页，
  始终以 `id <= snapshot.max_id` 为界，导出开始后分配的更大 id 不会混进来。id 在提交前分配，所以 id 较小、
  在 snapshot 之后才提交的行在 READ COMMITTED 下仍可能出现；要求一致结果时，在同一个
  `transaction::begin_read_snapshot` 事务里调用 snapshot 和所有分页（`aster_forge_audit` 的 CSV 导出就是这样做的）。
- `AuditLogSort`：`Id`、`CreatedAt`、`UserId`、`Action`、`EntityType`、`EntityName`、`IpAddress`；每个排序键后
  都接同方向的 `id`，可空键（entity name、IP）在两个方向上都把 `NULL` 排在最后。分页从不使用 `OFFSET`。

store 负责：

- 校验 `user_id >= 0`。
- 校验 `action`、`entity_type` 非空且不超过 64 字节。
- 校验 `entity_name`、`ip_address`、`user_agent` 长度。
- 单条和批量插入。
- 通用 cursor filter 查询。
- `[start, end)` 时间范围统计。
- action 范围统计。
- action 范围内 distinct positive user 统计。
- retention 删除。

产品侧仍然负责：

- `AuditAction` enum、group 和 action allowlist。
- detail JSON schema、脱敏和序列化。
- admin/account API 的权限过滤和 presentation。
- 统计口径，比如哪些 action 算登录活跃、Yggdrasil API 调用或管理操作。

## Mail Outbox

模块：`mail_outbox`

`MailOutboxDbStore` 提供 Aster 产品通用的 mail outbox 持久化状态机。`aster_forge_mail`
拥有 `MailOutboxStatus`、`MailTemplateCode` 和 `StoredMailPayload`；这个 crate 拥有表结构
和 SeaORM store。产品仍然负责模板 payload enum、模板渲染、发信审计和业务上下文。

表结构由 Forge 维护：

```text
aster_forge_mail_outbox
  id                     primary key
  template_code          shared Aster template code, varchar(64)
  to_address             recipient address
  to_name                optional recipient display name
  payload_json           stored template payload JSON
  status                 pending / processing / retry / sent / failed / superseded
  attempt_count
  next_attempt_at
  processing_started_at
  sent_at
  last_error
  created_at
  updated_at
  supersede_key          sha256 hex of (template code, normalized recipient), varchar(64), binary
  correlation_id         request correlation id, varchar(64), binary
  claim_token            random UUID written by each claim, varchar(36), binary
```

这张表（`aster_forge_mail_outbox`）的建表和索引由 Forge 交付：产品启用 `aster_forge_db_migration` 的 `mail-outbox` feature，`ForgeMigrator` 的条目 `m20261202_000102_mail_outbox` 建出最终形状和全部索引（见 `aster_forge_db_migration` 文档“Forge 自有表的 migration”）。产品 migration 不复制列定义，也不调用建表 builder；之后的列变更只以新的 Forge 条目交付。采用之前建过旧表 `mail_outbox` 的产品用 `aster_forge_db_migration::legacy::LegacyImport` 导入，旧 migration 改用 `legacy` 的冻结 builder。

后三列在 MySQL 上用 `utf8mb4_0900_bin`（按字节比较，`req-A` 和 `req-a` 是两个 id），PostgreSQL 和 SQLite 本来就
按字节比较；`idx_aster_forge_mail_outbox_supersede (supersede_key, id)` 支撑覆盖查询。`MailOutboxDbStore` 首次使用时
检查 schema（每一列），缺表或缺列返回 `DbError::SchemaOutdated(SchemaGap)`，启动时可调用 `verify_schema()`。

`template_code` 当前按 64 字节建列。这个长度刻意比现有最长的
`external_auth_email_verification` 更宽，避免新增共享模板名时为了一个 code 再做产品迁移。
已经存在的产品库如果历史上建成 32 字节，应在导入之前用已有的产品迁移放宽到 64（AsterDrive 和 AsterYggdrasil 已完成），不要修改历史迁移文件。

运行时接入：

```rust
let store = aster_forge_db::MailOutboxDbStore::new(writer_db.clone()).with_metrics(metrics.clone());
```

产品只通过 `MailOutboxDbStore` 和 `enqueue_mail_in` 使用 `aster_forge_mail_outbox`：entity、active model 和行结构是 crate
私有的，产品不构造行、不查询 entity、不对表写 SQL。

入队通常放在产品事务里，和触发它的业务变更一起提交或回滚：

```rust
let enqueued = aster_forge_db::enqueue_mail_in(
    txn,
    aster_forge_db::MailOutboxCreate::new(
        MailTemplateCode::PasswordReset,
        user.email.clone(),
        Some(user.username.clone()),
        payload.to_stored()?,
        Utc::now(),
    )
    .with_policy(policy_for(MailTemplateCode::PasswordReset)) // 产品配置：MailSendPolicy
    .with_correlation_id(Some(request_correlation_id.clone())),
)
.await?;
// 提交后：enqueued.record_metrics(metrics.as_ref());
```

`MailSendPolicy`（`aster_forge_mail`，字段私有，`delay()` / `supersede()` 读取）默认 `IMMEDIATE`（立即到期、不覆盖，
与旧行为一致）。`MailSendPolicy::new(delay, MailSupersede::{Never, ReplaceUnsent})` 和 `superseding(delay)` 在
`delay > MAIL_SEND_DELAY_MAX`（1 天）时返回 `MailSendDelayTooLong`，超限的策略无法构造。
`MailSendPolicy::superseding(delay)` 让新行在 `now + delay` 后到期，并在同一事务里把同一 supersede key（模板 code
＋ `aster_forge_validation::email::normalize_email` 规范化后的收件人）下所有更早的 pending/retry 行改成
`superseded` 并清空 payload。新行到期时间取 `now + delay` 和被覆盖行最早到期时间中的较早者，所以一串连续请求
最多比第一次请求晚 `delay` 发出，不会被无限推迟。例外：两条互相看不到对方未提交行的并发入队（PostgreSQL
READ COMMITTED）各自保留自己的到期时间，较新的行不会继承较早行的到期时间，dispatcher 仍只发较新的那条。

`MailOutboxEnqueued { row, superseded }` 只供产品内部使用（metrics、日志），不能改变对外响应：匿名流程无论是否
覆盖、是否在冷却期都返回同一响应。按地址的冷却（rate limit）不在 outbox 里实现，由调用方在入队前通过
`aster_forge_auth` 的 verification cooldown 原语判定（#150）。

覆盖不变量：同一 key 下只有 id 最大的行会被发送，除非更早的行在更新的行提交前已经被 claim（那时它正在发送，
不能收回）。两条互相看不到对方未提交行的并发入队由 dispatcher 兜底：带 key 的行
用一条 fenced `UPDATE` claim，条件里包含"同 key 下不存在更新的行"（`NOT EXISTS`，MySQL 上经物化的派生表读取同一张表），
所以 claim 语句执行前已提交的更新行一定会挡住 claim；没 claim 到时再用同样带 `EXISTS` 条件的 fenced update 改成
`superseded`。判断和状态切换在同一条语句里，不存在"先查后改"的窗口。入队时先锁定（覆盖）旧行再插入新行，
与 claim 的加锁顺序一致，入队和 claim 并发时只会等待，不会死锁；claim 遇到死锁或锁等待超时时返回 `Skipped`，
下一轮再处理。

processing 行：未过期的 claim 正在发送，入队和 dispatcher 都不碰它。过期的 processing 行（实例在记录结果前退出）
如果同 key 下已有更新的行，会被改成 `superseded` 而不是重新领取：重发会在新邮件之后再送出旧内容（例如已失效的
验证码）。没有更新行时照常 reclaim。

store 负责：

- `enqueue(...)` 在自己的事务里覆盖并插入（一起提交或回滚），提交后记录 metrics；
  `enqueue_mail_in(txn: &DatabaseTransaction, ...)` 在产品传入的事务里做同样的事，只接受事务，autocommit
  连接无法通过编译（覆盖和插入必须原子）。两者都做长度/空值校验。
- `list_claimable(...)` 找到 due pending/retry row 和 stale processing row。
- `claim(id, now, stale_before)` 返回 `MailOutboxClaim::{Claimed(MailOutboxClaimFence), Skipped, Superseded}`。supersede key
  从行本身读取（插入后不再变化），调用方无法绕过"同 key 下存在更新的行"的检查。
- `MailOutboxClaimFence` 是这次 claim 的凭证（行 id ＋ 每次 claim 写入 `claim_token` 列的随机 UUID，不依赖时钟）。
  `mark_sent(&fence, ...)`、`mark_retry(&fence, ...)`、`mark_failed(&fence, ...)` 只更新仍属于这次 claim 的行；
  行被重新 claim 后 token 不同（即使两次 claim 发生在同一微秒），旧 claim 的迟到结果更新 0 行并返回 `false`，
  不会改写新 owner 的状态。dispatcher 把 fence 原样传给结果回调，没有旁路映射表。
- `next_due_in(now, processing_stale_secs)` 返回最早一条 pending/retry 行到期、或 processing 行过期还要多久；已经
  到期的返回零，没有这类行返回 `None`。
- `delete_finished_before(before)` 删除 `updated_at < before` 的 sent/failed/superseded 行（按进入终态的时间，
  不是创建时间），pending/retry/processing 行不会被删。
- `count_active(...)` 统计 pending/retry row。
- `dispatch_due(...)` 运行一轮标准 outbox dispatch，内部复用 shared claim/supersede/retry/sent/failed 状态机，
  返回的 `DispatchStats` 带 `superseded` 计数和 `next_due_at`（`tokio::time::Instant`，绝对时间，消费方晚处理
  也不会把等待推迟）。投递语义是至少一次：SMTP 接受后、记录 sent 前进程退出，行过期后会被再投递。
- `with_metrics(...)` 时以 `MailOutboxEvent::{Enqueued, Superseded, Sent, Retried, Failed}` 记录
  `aster.mail.outbox.events{event, template}`，在每次状态转换成功后立即记录；标签里没有收件人地址。

常规产品接入应该直接调用 `MailOutboxDbStore::dispatch_due(...)`，只提供：

- `deliver(message)`：模板渲染和实际发送；`message` 是 `MailOutboxMessage`（id、模板、收件人、payload、attempt、
  correlation id），不是表的行；
- `on_sent(context, attempt_count, subject)`：发送成功后的产品审计；
- `on_failed(context, attempt_count, error_message)`：永久失败后的产品审计。

`context.correlation_id` 是入队时传入的 correlation id（重试后不变，覆盖后的新行带它自己的 id，旧行没有则为
`None`）。产品把它写进 `MailSend` / `MailDeliveryFailed` 审计条目的 `correlation_id`，审计条目本身仍是系统动作
（actor 0、无 IP/UA）。

不要在产品侧重复写 claim/retry/sent/failed 状态机。只有当产品没有使用 Forge 的
`aster_forge_mail_outbox` 表时，才需要直接接入 `aster_forge_mail::dispatch_mail_outbox(...)`。

## Cargo 接入

```toml
[dependencies]
aster_forge_db = { git = "https://github.com/AsterCommunity/AsterForge" }
```

默认 feature 只提供连接、retry、pagination、search、sort 和 transaction 这类基础数据库工具。共享表和 runtime 组件按需开启：

```toml
aster_forge_db = {
    git = "https://github.com/AsterCommunity/AsterForge",
    features = [
        "runtime-component",
        "runtime-lease",
        "scheduled-task",
        "system-config",
        "mail-outbox",
        "audit-log",
    ],
}
```

需要完整 Aster 平台数据库机械层的产品可以使用：

```toml
aster_forge_db = { git = "https://github.com/AsterCommunity/AsterForge", features = ["all"] }
```

### 测试专用 feature 与 release 构建

`test-support`（`database-container-tests` 也会隐式开启它）把活的 `pause_point!`、`interleave` 场景 API 和
`fail_commit` 提交失败注入编进二进制，只能在 `[dev-dependencies]` 里开启。若产品在普通 `[dependencies]` 里开启，
Cargo 的 feature 合并会把这些测试钩子带进发布产物，所以 `aster_forge_db` 的 `build.rs` 直接拒绝构建：

- **检测条件**：feature 开启（`CARGO_FEATURE_TEST_SUPPORT`）**且** Cargo 的 `PROFILE` 为 `release`。`PROFILE`
  对 `release`、内置的 `bench` 以及所有（直接或间接）`inherits = "release"` 的自定义 profile（例如模板的
  `profiling`、`release-performance`）都是 `release`；对 `dev`、`test` 和继承 `dev` 的 profile 是 `debug`。
  `cargo check`、`cargo clippy` 与 `cargo build` 行为一致。
- **不看 opt-level 和 debug assertions**：产品常在 dev profile 里调高 `opt-level` 加速测试，release 派生
  profile 也可能重新打开 debug assertions，两者都区分不了「会发布」和「不会发布」。从继承 `dev` 的 profile
  发布的产品不在这道检查之内，由 aster-automation 的测试专用 feature 守卫（CI 里的依赖图检查）覆盖。
- **报错**：构建失败并说明是哪个 crate 的哪个 feature、只能经 `[dev-dependencies]` 开启，以及用
  `cargo tree -e features -i aster_forge_db` 找出是哪条依赖边开启了它。
- **逃生口（仅限测试）**：确实需要在 release profile 下跑测试（`cargo test --release`、`cargo bench`）时设置
  `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`。只认 `1`，其他值视为未设置并在报错里指出；放行时输出一条
  Cargo warning。改变该变量会让 build script 重新运行，已缓存的构建不会掩盖新设置或取消的逃生口。
  产出发布产物的构建永远不要设置它。

## 连接与关闭

核心类型：

- `DatabaseConfig`
- `DatabaseUrl`
- `DbHandles`
- `aster_forge_metrics::DbMetricsRecorder`
- `aster_forge_metrics::NoopDbMetrics`

典型接入：

```rust
let db = aster_forge_db::connect_with_metrics(&config.database, metrics.clone()).await?;
let db_handles = aster_forge_db::DbHandles::single(db);
```

已有合法、已经 percent-encoded 的完整 URL 使用兼容模式：

```rust
let config = aster_forge_db::DatabaseConfig::new(
    "postgres://user:encoded-password@db.example/app",
);
```

部署系统提供原始 username/password 时，使用显式分离凭据模式。base URL 不能包含
userinfo，原始凭据不需要 trim 或预编码：

```rust
let config = aster_forge_db::DatabaseConfig::with_credentials(
    "postgres://db.example:5432/app?sslmode=require",
    Some("app-user".to_string()),
    Some(raw_password),
);
```

`DatabaseUrl::Url` 与 `DatabaseUrl::Credentials` 是互斥模式；完整 URL 不会再次编码。
`DatabaseUrl` 支持 untagged serde，因此产品配置可以继续使用字符串 URL，或使用包含
`base_url`、username/password 的结构化输入。结构化输入再次序列化时只保留 `base_url`，
不会输出原始凭据。
SQLite 继续使用完整 URL 模式，路径和 reader/writer pool 行为不变。结构化配置错误在进入
retry loop 前返回 non-retryable `DbError`。`DatabaseUrl` 的 `Debug` 会脱敏，但产品仍然不能
记录解析后含凭据的 URL 或把它放进 health detail。

如果产品已经使用 `aster_forge_runtime::AsterRuntime` component 模式，优先把数据库句柄注册成 runtime component：

```rust
aster_forge_runtime::AsterRuntime::builder()
    .component(aster_forge_db::database_component_after(
        db_handles,
        &[
            aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
            aster_forge_mail::MAIL_OUTBOX_COMPONENT,
            aster_forge_audit::AUDIT_MANAGER_COMPONENT,
        ],
    ));
```

`database_component_after()` 负责通用生命周期：注册 `database` 组件、注册标准 database ping health check、保存产品声明的 shutdown 依赖、在依赖组件关闭后消费 `DbHandles` 并调用 `close()`。产品仍然负责连接配置、migration、repository、额外业务健康检查和错误映射。

还没迁移到 `AsterRuntime` 的应用仍然需要在自己的关闭流程里直接关闭句柄：

```rust
db_handles.close().await?;
```

产品侧应把 `DbError` 映射到自己的启动错误或内部错误。不要吞掉 close 错误，至少要记录。`close()` 总是尝试关闭所有池：split SQLite 配置下即使 reader 关闭失败，writer 池也会被关闭（`close` 消费句柄，提前返回会让 writer 池泄漏且无法重试），返回的是首个失败。

## 健康检查

如果产品使用 `aster_forge_runtime::RuntimeComponentRegistry`，可以直接注册标准数据库 ping 检查：

```rust
registry.register_bundle(aster_forge_db::database_health_component(
    db_handles.reader().clone(),
));
```

这个检查注册在 `database` component 下，覆盖 readiness 和 diagnostics scope，默认 timeout 为 `DATABASE_HEALTH_CHECK_TIMEOUT`。它只做 `DatabaseConnection::ping()`，返回标准的 `HealthComponentReport`：

- 成功：`database ping succeeded`
- 失败：`database ping failed: ...`

产品仍然负责决定使用 reader 还是 writer 连接、是否还需要 migration 状态、replica lag、follower readiness 等更高层诊断。不要在产品侧重复写普通 ping health，除非确实有额外业务语义。

新产品接入时优先使用 `database_component_after(...)` 或 `database_health_component(...)`。低层 registry 注册函数是 crate 内部实现细节，不作为子系统 API 暴露。

## 重试

模块：`retry`

重试分三层，按优先级从高到低：

- 多语句事务：`transaction::with_transaction_retry`（见「事务」一节）。它重放完整
  `begin -> callback -> commit` 并分类 commit 结果，是唯一对事务安全的重试层。
- 幂等单语句（读取、upsert、按主键删除）：`with_sea_orm_retry` /
  `with_sea_orm_retry_timeout`。**禁止用在多语句事务内**：deadlock 会回滚整个事务，
  事后逐语句重跑会落在 autocommit 上，产生部分写入。
- crate 内部 `DbError` 工作流（连接启动等）：`with_retry`。

`RetryConfig` 是唯一的重试配置类型，通过画像构造再按需覆盖字段：

- `RetryConfig::connection()`（也是 `Default`）：连接/启动路径，3 次、100ms 基础、5s 上限。
- `RetryConfig::deadlock()`：deadlock/serialization 重试，3 次、5ms 基础、50ms 上限——
  锁竞争窗口很短，快退避才有效。`with_transaction_retry` 应该用这个画像。

延迟由 `aster_forge_utils::backoff` 的指数退避 + 50%–150% 乘性抖动 + 硬上限组成
（事务重试走无抖动的确定性退避）。产品侧决定哪些调用允许重试，尤其要区分：

- 幂等读取可以重试。
- 事务内写入一般不要在外层盲目重试。
- 已经产生外部副作用的流程不能简单重放。

### 结构化数据库错误

`database_error_kind(&sea_orm::DbErr)` 用于从 SeaORM/SQLx 驱动错误提取
产品无关、适合基础设施决策的错误分类。目前支持：

- `Deadlock`：MySQL `1213`、PostgreSQL SQLSTATE `40P01`；
- `SerializationFailure`：PostgreSQL SQLSTATE `40001`；
- `LockTimeout`：MySQL `1205`、PostgreSQL SQLSTATE `55P03`、SQLite `BUSY`(5)/`LOCKED`(6)
  家族（按扩展结果码低字节匹配，覆盖 `BUSY_SNAPSHOT` 等扩展码）；
- `UniqueConstraint`：SQLx `ErrorKind::UniqueViolation`；
- `ForeignKeyConstraint`：SQLx `ErrorKind::ForeignKeyViolation`。

分类读取驱动提供的错误号、SQLSTATE 或 SQLx 的跨后端 `ErrorKind`，不匹配本地化的错误文本。`DbErr::sql_err()`
只覆盖常见唯一键和外键约束；deadlock 等其他错误仍应通过 `RuntimeErr::SqlxError`
下钻到驱动错误。Forge 只提供分类，不会替产品决定是否重跑事务。

从 `sea_orm::DbErr` 构造 `DbError` 时统一走 `DbError::from`（自动携带分类），不要用 `DbError::database_operation`——后者会丢弃分类，让上层重试判断退化为"未分类错误不可重试"。audit_log helper、health check ping 和 PRAGMA 设置都遵循这条规则；只有携带产品自定义消息（无对应驱动错误）时才用 `database_operation`。

所有重试层的可重试判断都从 `database_error_kind` 派生，任何一层都不读取错误消息文本：

- 连接获取失败（`ConnectionAcquire`/`Conn`）始终可重试——语句还没执行，重放不会重复。
- 语句执行失败只在分类为 `Deadlock`/`SerializationFailure`/`LockTimeout` 时可重试
  （`DatabaseErrorKind::is_transient_locking()`）。
- 未分类错误不可重试：没有驱动证据证明操作以可安全重放的方式失败，应立刻让调用方看到
  失败。`DbError::is_retryable()` 遵循同一规则；连接启动路径把连接失败映射为
  `DbError::DatabaseConnection`，PRAGMA 等设置步骤走 `DbError::from` 自动分类，
  因此启动重试只覆盖连接失败和 SQLite 瞬时锁竞争。

```rust
use aster_forge_db::{DatabaseErrorKind, database_error_kind};

if database_error_kind(&db_error) == Some(DatabaseErrorKind::Deadlock) {
    // 只有确认回调没有外部副作用时，产品侧才应开启有界事务重试。
}
```

## 分页、排序、搜索

模块：

- `pagination`
- `sort`
- `search_query`

典型用途：

- 给 SeaORM query 添加 `limit/offset`。
- 按列和 id tie-breaker 排序。
- 生成 SQL LIKE 转义条件。
- 生成 SQLite FTS 或 MySQL boolean mode 查询。

LIKE 转义语义（三端一致）：`escape_like_query` 先转义 `\` 自身、再转义 `%` 和 `_`
（顺序不能换，否则已转义的 `\%` 会被二次转义成活通配符）；转义符约定为 `\`。MySQL 和
PostgreSQL 默认转义符就是 `\`，SQLite 没有默认转义符，所以自建条件必须显式配
`ESCAPE '\'` 子句（`search_query::lower_like_condition` 已通过
`LikeExpr::escape('\\')` 声明，三端渲染结果有测试锁定）。sea-query 只提供 ESCAPE
子句声明，不提供 pattern 内容转义，内容转义由 Forge 这一层负责。

产品侧仍然负责字段白名单和索引设计。

`sort::SortOrder` 直接重导出 `aster_forge_api::SortOrder`。API 查询参数和 repository
排序必须复用同一个方向类型，不要在产品仓库或 DB crate 里再定义一套等价 enum，也不需要
编写 `API SortOrder -> DB SortOrder` 转换 facade：

```rust
use aster_forge_api::SortOrder;
use aster_forge_db::sort::order_by_column_with_id;

let query = order_by_column_with_id(query, UserColumn::CreatedAt, order, UserColumn::Id);
```

`pagination::fetch_offset_page` 的错误类型是调用方选择的 `E`，要求
`E: From<aster_forge_db::DbError>`。产品 repository 可以直接返回自己的错误类型，不需要为
每一个分页查询重复 `.map_err(...)`：

```rust
pub async fn list_users(db: &DatabaseConnection) -> ProductResult<(Vec<User>, u64)> {
    fetch_offset_page(db, UserEntity::find(), 50, 0).await
}
```

## 事务

模块：`transaction`

事务 helper 用来统一 SeaORM transaction 调用形式。Forge 负责事务机械行为，包括 begin、commit、rollback、rollback 失败日志和未显式结束事务的 guard 记录；业务规则仍然留在 repository/service 层。

手动事务边界直接返回 `DbError`：

```rust
let txn = aster_forge_db::transaction::begin(db).await?;
repository::write(&txn, input).await?;
aster_forge_db::transaction::commit(txn).await?;
```

产品仓库通过 `From<DbError>` 在 service/repository 返回边界转换错误；不要为了保留旧 import
路径再包装一套同名 transaction facade。调用点可以直接 import Forge 模块：

```rust
use aster_forge_db::transaction;
```

`with_transaction` 更适合 service/repository 组合调用。它允许回调返回产品错误类型 `E`，并只把 Forge 自己创建的事务边界错误映射成 `E`：

```rust
impl From<aster_forge_db::DbError> for AsterError {
    fn from(value: aster_forge_db::DbError) -> Self {
        AsterError::internal(value)
    }
}

use aster_forge_db::transaction;

let user = transaction::with_transaction(
    db,
    async |txn| -> Result<User, AsterError> {
        let user = user_repo::create(txn, input).await?;
        audit_repo::record_user_create(txn, user.id).await?;
        Ok(user)
    },
)
.await?;
```

错误边界规则：

- begin、commit、rollback 失败是 Forge DB 边界错误，来源类型是 `DbError`。
- `with_transaction` 的回调错误是产品或子系统错误，会原样返回，不会包装成 `DbError`。
- `with_transaction` 的错误类型需要满足 `E: From<DbError> + std::fmt::Display`，这样 commit/begin 失败可以进入产品错误边界；诊断只记录阶段与分类，回调原始错误不进入日志。
- 回调失败后 rollback 如果也失败，函数仍然返回原始回调错误，同时记录 rollback 失败日志；不要用 rollback 失败覆盖业务失败。
- `with_transaction` 不会自动重跑回调。产品需要重试时，应在完整事务边界外重新 begin，
  并只对 `database_error_kind(...)` 识别出的可重试错误重跑；已经执行外部对象存储、邮件、
  HTTP 或消息副作用的步骤必须放在事务重试边界之外。

需要把完整事务边界纳入有限重试时，使用 `with_transaction_retry`。它重新执行的是完整的
`begin -> callback -> commit`，回调失败后会先 rollback；产品通过 `should_retry` 明确选择
可重试的错误分类：

```rust
use aster_forge_db::retry::RetryConfig;
let config = RetryConfig::deadlock();
use aster_forge_db::{DatabaseErrorKind, DbError};
let file = transaction::with_transaction_retry(
    db,
    &config,
    |txn| Box::pin(async move { file_repo::create(txn, input).await }),
    |error: &DbError| {
        error.database_error_kind() == Some(DatabaseErrorKind::Deadlock)
    },
)
.await?;
```

未能确认事务已经回滚的 commit 错误会转换成 `DbError::CommitOutcomeUnknown`，表示服务端
可能已经提交；即使产品的 `should_retry` 接受该分类，Forge 也不会重放结果不确定的事务。
产品侧不应在这种错误上删除外部对象或无条件重放副作用。已确认回滚且被产品选为可重试
的 commit 错误在重试耗尽后仍以其原始分类返回，例如 MySQL `1213` 表示事务已回滚，不会
被误标为结果不确定。Forge 只提供事务机械层和错误分类，具体后端、重试种类、清理策略仍
由产品决定。

所有提交入口（`commit`、`with_transaction`、`with_transaction_retry`、`with_effects`）对提交
失败使用同一分类：只有驱动错误能证明服务端已经回滚（死锁、序列化失败）时返回带分类的普通
数据库错误，其余一律返回 `DbError::CommitOutcomeUnknown`。

### 提交副作用

模块：`transaction`（`with_effects`、`TransactionEffects`、`TransactionOutcome`）

缓存失效、reload 广播、外部对象删除这类数据库之外的副作用，不要写在 `with_transaction(..).await?`
之后：提交结果未知时 `?` 会直接返回，失效被跳过，而事务可能已经提交。改为在事务里登记，由
Forge 按真实结局执行：

```rust
struct Effects { cache: Cache, storage: Storage, hashes: Vec<String>, blobs: Vec<i64> }

impl transaction::TransactionEffects for Effects {
    async fn finish(self, outcome: transaction::TransactionOutcome) {
        if outcome.may_have_committed() {
            // 幂等的后续动作：提交成功或结果未知都执行
            for hash in &self.hashes { self.cache.invalidate(hash).await; }
        }
        if outcome.is_committed() {
            // 不可逆的后续动作：只在确认提交后执行，其余交给持久化清理路径
            for blob in &self.blobs { self.storage.release(*blob).await; }
        }
    }
}

let deleted = transaction::with_effects(db, Effects::new(state), async |txn, effects| {
    asset_repo::delete_on(txn, effects, id).await
})
.await?;
```

规则：

- `finish` 对每次跑完的 `with_effects` 恰好执行一次，参数是 `Committed`、`CommitOutcomeUnknown`
  或 `RolledBack`。begin 失败、回调失败、已确认回滚的提交失败都是 `RolledBack`。
- 收集器在事务闭包外部，回调在失败语句之前登记的副作用，仍会按真实结局执行。
- 参与更大操作的代码接受 `(&txn, &mut effects)`，组合进调用方的事务，不自己开事务。
- `with_effects`、`with_effects_retry`、`with_read_snapshot`、`begin_read_snapshot` 只接受 `RootConnection`（即 `DatabaseConnection`）。传入已有事务会编译失败：在事务上 begin 只是 savepoint，内层「提交」不持久，读也会看到外层未提交的写入。
- `finish` 不能失败；问题写日志或持久化重试记录，因为事务结局已经确定。
- 返回的 future 在事务结束前被丢弃（任务取消）时，`finish` 不会执行，并记录 WARN。
- 提交已确认、`finish` 正在执行（例如清理对象存储）时 future 被丢弃（请求超时），剩余副作用直接中止，只记录
  WARN，之后不会自动恢复。必须最终完成的副作用要有不依赖这个 future 的持久化重试或对账路径（例如清扫任务）。
- 回调里的数据库错误要向上传播，不要吞掉：PostgreSQL 的事务在语句失败后已中止，Forge 会在 COMMIT 前探测到并
  按已回滚报告；MySQL 死锁回滚整个事务后再 COMMIT 无法被探测，会被误认成提交成功。
- `with_effects` 从不重试事务。错误语义与 `with_transaction` 相同，结果未知时先执行
  `finish(CommitOutcomeUnknown)` 再返回 `DbError::CommitOutcomeUnknown`。

需要有限重试时用 `with_effects_retry(db, &config, make_effects, operation, should_retry)`。每次尝试都由
`make_effects` 新建收集器，并按**该次尝试**的结局 `finish` 一次：被回滚的尝试拿到 `RolledBack`，登记的
副作用不会混进最终提交的那一次。重试规则与 `with_transaction_retry` 相同：只在已确认回滚、预算未用完且
`should_retry` 接受时重跑；结果未知从不重放。

测试「提交结果未知」时，开启 `test-support` feature，在事务回调里调用
`transaction::test_support::fail_commit(txn)`：它写入一行违反 deferred 外键的临时表数据，让真实的 COMMIT
失败，Forge 报告 `CommitOutcomeUnknown`，副作用收到同样的结局。服务端实际已回滚，所以测试应断言报告的
结局和副作用，而不是断言写入已持久化。支持 SQLite（需 `PRAGMA foreign_keys=ON`，Forge 的 `connect`
默认开启）和 PostgreSQL；MySQL 没有 deferred 约束，会直接返回错误。产品 repo 不需要改签名：

```toml
[dev-dependencies]
aster_forge_db = { workspace = true, features = ["test-support"] }
```

```rust
let error = transaction::with_effects(db, effects, async |txn, effects| {
    asset_repo::delete_on(txn, effects, id).await?;
    transaction::test_support::fail_commit(txn).await.map_err(AppError::from)
})
.await
.unwrap_err();
// 断言：缓存已失效（may_have_committed），对象未删除（!is_committed）
```

### 交错测试（pause points）

模块：`interleave`（`Scenario`、`PausePoint`、`Paused`、`ScenarioTask`），宏：`pause_point!`

竞态缺陷（读后写覆盖新快照、并发 claim、延迟递减复活旧代数）都依赖「A 停在两步之间、B 跑完」这一种交错。
不要用 sleep 碰运气：在生产代码里给这一步起名，测试里把交错固定下来。

```rust
async fn refresh(db: DatabaseConnection, snapshot: Arc<PolicySnapshot>, user: i64) -> Result<(), DbError> {
    let group = read_group(&db, user).await?;
    aster_forge_db::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}
```

- **零成本**：不开 `test-support` 时宏只展开为编译期的点名类型检查（一个匿名 `const`，块的值为 `()`），release
  构建里没有任何代码、符号或依赖，`pause_point!(42)` 在任何构建里都编译失败；开启后只多一次
  task-local 查询。产品照 `fail_commit` 的方式只在 `[dev-dependencies]` 里开 feature，`cargo build --release`
  不会带上它；误开在普通依赖里时 release 构建直接失败（见[测试专用 feature 与 release 构建](#测试专用-feature-与-release-构建)）。名字必须是字符串字面量；宏只能写在 async 函数或 async 块里（开启后的展开会 `.await`）。
- **作用域**：没有全局注册表。`Scenario::spawn` 在 Tokio task-local 上下文里运行 future，暂停点通过这个上下文
  找到所属场景。不属于任何场景的任务、或场景没有 arm 的点，都直接返回，所以并行运行的测试即使用同名暂停点
  也互不影响。上下文跟随 future（嵌套调用、`join!`、`select!` 都算），但**不会**跨越 `tokio::spawn`、
  `spawn_blocking` 或线程：被测操作自己 spawn 的子任务里的暂停点是 no-op，需要暂停时由测试通过场景 spawn
  这段操作。
- **超时**：测试侧的等待（`reached()`、`join()`）受场景超时约束（默认 `DEFAULT_TIMEOUT` = 10 秒，
  `with_timeout` 可改），需要 Tokio 时间驱动（`#[tokio::test]` 默认开启）。`reached()` 超时返回 `NotReached`；
  `join()` 超时返回 `TaskTimeout`：先 abort 任务，再最多等一个超时窗口让 future 被 drop，`dropped` 字段说明是否
  已 drop。只有 `dropped: true` 时任务持有的资源才已释放；在一次 poll 里阻塞、不让出的任务无法被 drop，报告
  `false`。两者都写明
  点名或任务名，并列出此刻停在哪些点上的任务。停住的任务本身没有超时，它一直等测试放行。
  没有仍在运行的场景任务时 `reached()` 立即返回 `Unreachable`，不等超时。
- **释放与生命周期**：`reached()` 按到达顺序认领下一次暂停，返回的 `Paused` 在 `release()` 或被 drop 时放行。
  `pass(n)` 让接下来 n 次命中直接通过（先放行已停住但未认领的命中），可以在命中发生之前调用。
  `disarm()` 或 drop `PausePoint` 后，新命中直接通过、未认领的命中被放行，已认领的仍等它的 `Paused`；
  之后可以重新 `arm`，命中编号从 1 开始。drop `ScenarioTask` 会 abort 任务，不会留下停住的任务。
- **失败**：`abort()` 或 drop `ScenarioTask` 立即把任务标为已取消，它的命中不再被 `reached()` 认领（Tokio 要到
  下一次 poll 才真正 drop future）；`join()` 返回 `TaskCancelled`。panic 的任务返回 `TaskPanicked` 并带 panic
  消息，其他停住的任务继续等待测试放行，不会死锁。`reached()` 只说明「没有任务还能到达」（`Unreachable`），
  要区分正常结束、取消和 panic，检查 `join()` 的结果。错误都是结构化变体，不要按消息文本判断。
- **`select!`**：暂停只挡住到达暂停点的那个 future。暂停点在 `select!` 的某个分支里、而另一个分支先完成时，
  该分支被 drop，任务继续执行，即使测试还持有 `Paused`。要求任务在放行前不能前进时，把暂停点放在操作的顺序路径上。

#### 示例：读后写覆盖快照

下面两个测试对应 AsterDrive#799 的策略组快照回写，完整代码在
`crates/aster_forge_db/src/interleave/tests/snapshot_race.rs`。

不加串行化时，A 读到旧值后停住，B 读到新值并写入，A 再写回旧值：

```rust
let scenario = Scenario::new();
let after_read = scenario.arm("policy_snapshot.after_read")?;

let a = scenario.spawn("a", refresh(db.clone(), snapshot.clone(), USER));
let a_paused = after_read.reached().await?; // A 已读到 g1
change_group(&db, "g2").await;
after_read.pass(1); // B 不在同一个点停下
scenario.spawn("b", refresh(db.clone(), snapshot.clone(), USER)).join().await??;
assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));

a_paused.release();
a.join().await??;
assert_eq!(snapshot.get(USER).as_deref(), Some("g1")); // 竞态复现：数据库已是 g2，快照却是旧值
```

按用户加锁后，读和写都在锁内，B 在 A 写完之前读不到数据。`lock_contended` 标出「锁已被占用、即将等待」的路径，
测试由此观察到 B 确实在等 A 的锁，再验证最终值：

```rust
async fn refresh_serialized(db: DatabaseConnection, snapshot: Arc<PolicySnapshot>, locks: Arc<KeyLocks>, user: i64) -> Result<(), DbError> {
    let lock = locks.for_key(user);
    let _serialized = if let Ok(guard) = lock.try_lock() {
        guard
    } else {
        aster_forge_db::pause_point!("policy_snapshot.lock_contended");
        lock.lock().await
    };
    let group = read_group(&db, user).await?;
    aster_forge_db::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}

let a = scenario.spawn("a", refresh_serialized(db.clone(), snapshot.clone(), locks.clone(), USER));
let a_paused = after_read.reached().await?; // A 持锁，已读到 g1
change_group(&db, "g2").await;
let contended = scenario.arm("policy_snapshot.lock_contended")?;
let b = scenario.spawn("b", refresh_serialized(db.clone(), snapshot.clone(), locks.clone(), USER));
// B 发现锁被 A 占用：竞态顺序已不可能。去掉锁后 B 不会走这条路径，这里以点名
// `policy_snapshot.lock_contended` 的 NotReached 失败
contended.reached().await?.release();
assert_eq!(after_read.hits(), 1); // B 还没读

a_paused.release();
a.join().await??;
let b_paused = after_read.reached().await?; // B 在 A 写完后才读到 g2
b_paused.release();
b.join().await??;
assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));
```

生产实现里按 key 的锁表要有淘汰或上限，示例为了简洁没有写。

#### 与 `fail_commit` 组合

`fail_commit` 固定「提交结果未知」，暂停点固定之后的交错。例如 A 的提交结果未知、在对账前停住，B 抢先提交同一行，
A 对账时必须按自己的 token 判断，而不是看到行存在就认为自己成功
（`crates/aster_forge_db/src/interleave/tests/commit_outcome.rs`）：

```rust
let claimed = transaction::with_effects(&db, effects, async |txn, _effects| {
    insert_claim(txn, token).await?;
    transaction::test_support::fail_commit(txn).await
})
.await;
if let Err(error) = &claimed && error.commit_outcome_is_unknown() {
    aster_forge_db::pause_point!("claim.before_reconcile");
    // 重新读取并按 token 对账
}
```

### 读快照

模块：`transaction`（`with_read_snapshot`、`begin_read_snapshot`）

一个响应由多条查询拼成、且这些查询必须彼此一致时（选择与投影、列表与总数），在同一个只读快照里执行：

```rust
let page = transaction::with_read_snapshot(handles.reader(), async |snapshot| {
    let rows = catalog_repo::select_published(snapshot, cursor).await?;
    let rounds = round_repo::published_for(snapshot, &ids(&rows)).await?;
    Ok::<_, AppError>(project(rows, rounds))
})
.await?;
```

- PostgreSQL/MySQL 以 `REPEATABLE READ READ ONLY` 开启；SQLite 不传选项，WAL 读事务本身保持首次读取时的快照。
  快照都不在 begin 时固定：PostgreSQL 在第一条语句时建立；MySQL（InnoDB）在第一次一致性读表时建立，`SELECT 1`
  这类不读表的语句不会固定它；SQLite 在第一次读取时建立。需要彼此一致的读取都放在快照内部执行。
- 传 reader 句柄。SQLite 的写池只有一个连接，快照会在整个生命周期占住它。
- 结束时总是 rollback，回调即使写入也不会持久化（SQLite 没有只读模式）。读取成功后的释放失败只记日志，不丢弃结果。
- 快照保证只读查询的结果对应某一个已提交状态，不保证响应发出时仍是最新状态。回调若先写入再读取（SQLite 允许），
  会读到自己尚未提交的写入；结束时的 rollback 撤销的是数据库里的写入，不会从回调返回值里移除它，所以快照内只做读取。

### 加锁读取

模块：`lock`（`LockingSelect`）

写入的前置条件（存在性、归属、状态、唯一性）要在写事务内加锁读取并复查。`LockingSelect` 按后端选择写法，
调用点不再 `match` 后端：

```rust
use aster_forge_db::lock::LockingSelect;

let user = user::Entity::find_by_id(id).one_for_update(txn).await?;
let rows = item::Entity::find().filter(item::Column::OwnerId.eq(owner)).all_for_update(txn).await?;
```

- PostgreSQL/MySQL 生成 `SELECT ... FOR UPDATE`。SQLite 没有行锁，查询保持原样：Forge 的 SQLite
  写池是单连接，写事务本身已与其他写者串行化。
- 只在写事务上调用。SQLite 下它本身不加锁，串行化来自写事务；在只读句柄上加锁读取什么也保护不了。
- 锁等待超时和死锁以驱动错误返回，由 `database_error_kind` 分类。需要自己组装查询时用
  `for_update_on(backend)`。

### Clippy 禁用清单

SeaORM 危险入口的禁用清单包括：直接开事务（`TransactionTrait::begin*`、`transaction*`）、直接提交（`commit`）、
手写 `lock_exclusive`、手写 `DbErr::sql_err` 判断。每一条都写明 Forge 替代原语。查询构建器、实体和迁移不在禁用范围内。

清单的唯一来源是 aster-automation 的 `contracts/clippy-disallowed-methods.json`，每条记录提供替代原语的首个
`aster_forge_db` 版本（`since`）。Forge 和产品的 `clippy.toml` 都只放一段受管区块：

- 产品在 `.github/aster-automation.json` 里配置 `"clippyContract": { "path": "clippy.toml" }`，`validate-repository`
  按 `Cargo.lock` 中的 `aster_forge_db` 版本检查区块是否一致，不会要求还没发布替代品的 lint。
- 升级 Forge 或 automation pin 后，用 pin 住的 aster-automation 运行
  `node scripts/clippy-contract.mjs sync <仓库路径>` 更新区块；产品自己的条目放在同一个 `disallowed-methods`
  数组的受管区块之外，同步不会改动。
- 确实需要底层入口的地方用 `#[expect(clippy::disallowed_methods, reason = "...")]` 豁免，理由留在调用点，失效时编译器会报。

只有对应的 Forge 原语已经发布，条目才进入清单。SeaORM 2 的 `#[sea_orm::model]` 宏展开会调用
`begin`/`commit`，采用这种实体写法的模块需要在模块级豁免；经典的 `DeriveEntityModel` 写法不受影响。

不要把校验错误、权限错误、协议错误等业务失败转换成 `DbError`。如果子系统有自己的错误类型，例如协议层错误，可以直接为该类型实现 `From<DbError>`，或者先转成产品错误再由子系统错误接收。

### 事务诊断

`with_transaction` / `with_transaction_retry` 保持原调用方式与错误返回语义，
同步 `#[track_caller]` 入口在构造 future 时捕获真实 caller，再执行 async body；不再把 helper
自身的 `transaction.rs` 行号作为业务调用点。每次边界有独立 `transaction_id`，retry 另有 attempt。
调用者需要稳定业务 operation 时，把**包含 helper 调用的外层 async block**放进静态 operation span：

```rust
use tracing::Instrument;
async {
    transaction::with_transaction(db, async |txn| {
        repository::claim(txn).await
    }).await
}.instrument(tracing::trace_span!("storage_claim", operation = "quota_claim")).await
```

用 `RUST_LOG=info,aster_forge_db::transaction=trace` 定向开启阶段日志；无需把全局 SQL/SDK 调为 DEBUG。
TRACE 记录 begin、callback、commit/rollback 的单调秒数、真实 caller 和稳定 outcome。
WARN 记录边界失败及 future drop；drop 不推断取消来源、不宣称回滚已完成，commit 错误不伪报成功。
这些是可观察的整个 begin/callback/finalization 耗时，不把 pool acquire、服务端锁等待等没有独立
测量的时间拆成假指标。helper 既不打印原始回调错误/DSN/SQL 参数，也不修改返回给产品的错误。
重试条件、结果不确定时禁止重放、rollback 失败不覆盖原 callback error 等语义保持不变。

## 错误边界

`DbError` 表达共享数据库基础设施失败，包括连接、关闭、重试耗尽、查询 helper 参数错误和事务边界失败。产品侧应该在启动、service 或协议边界映射成自己的错误类型。

推荐边界：

- repository 只表达数据库读写需要的输入输出，不构造 HTTP 或协议错误。
- service 使用产品错误类型组合 repository、事务、audit 和外部副作用。
- API handler 把产品错误映射为稳定响应码、状态码、审计字段和本地化文案。
- Yggdrasil/Authlib-injector 这类协议端点可以使用协议错误类型，但仍然应该在协议边界接收 `DbError`，不要让 Forge 错误文案泄漏到协议响应。
- 需要区分的领域失败用结构化数据表达，例如 `DbError::database_error_kind()` 和
  `DbError::system_config_error()`（见 [System config 错误边界](#system-config-错误边界)）；产品不要匹配 `to_string()` 文本。
- `DbError::SchemaOutdated(SchemaGap)`（`is_schema_outdated()`）表示 Forge 自有表缺表或缺列（按名字列出），
  不可重试；产品在启动时把它当作部署错误处理（先运行 `run_product_migrations`）。

## 测试要求

- SQLite 内存库至少覆盖连接、事务和基础 query helper。
- PostgreSQL/MySQL 原始凭据实连测试通过 `database-container-tests` feature 运行，密码应覆盖
  URL 保留字符，并同时断言连接错误和 debug 输出不泄露 secret。
- 产品 repository 要覆盖 token fence、状态转换和并发保护。
- 错误分类至少覆盖 MySQL `1213`/`1205`、PostgreSQL `40P01`/`40001`/`55P03`、SQLite
  `BUSY`/`LOCKED` 家族（含扩展结果码）、unique/FK 约束和非驱动/普通业务错误不误判。
- 事务重试测试要验证每次重试都会重新 begin，回调失败会 rollback，达到上限后返回最后一个
  数据库错误，并且非数据库错误不会进入重试。
- shutdown 测试要确认 `DbHandles::close()` 被调用或错误被记录。
- 提交副作用测试覆盖三种结局、回调失败前已登记的副作用、future 被取消时的 WARN，以及结果未知不重试。
- mail outbox 与 audit 的真实后端覆盖在 `tests/mail_audit_backends.rs`：catalog schema 检查、时间戳 `MIN` 聚合、
  两条互相看不到的并发入队只发最新一封、多 dispatcher 并发每行只投递一次、导出 keyset 分页与服务器排序规则一致。
- 竞态修复用 `pause_point!` 和 `interleave::Scenario` 固定交错，并同时保留「未修复时复现」和「修复后通过」
  的测试，不用 sleep 制造竞态。
- `test-support` 和 `database-container-tests` 只放在 `[dev-dependencies]`。release profile 下跑需要它们的测试时，
  只给这次测试命令设置 `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`。
- 读快照与加锁读取在 PostgreSQL/MySQL 上用 `database-container-tests` 真实验证：快照看不到并发提交，
  `FOR UPDATE` 阻塞并发写者，SERIALIZABLE 下提交时的 `40001` 被识别为已回滚。

## 参考项目

- AsterDrive：复杂 repository、跨数据库行为和 migration CLI。
- AsterYggdrasil：较轻服务启动/关闭链路和任务 repository token fence。

## 配置身份与连接诊断

`upsert_prevalidated` 更新已存在的行时，以实际 row 的身份保护 system visibility；数据库 collation 把不同拼写视为相等时，拒绝非原始拼写的更新，不写值或元数据。`ensure_defaults` 同样在修复该行元数据前拒绝与 registry 拼写冲突的历史 key，并返回不可重试错误；产品需显式迁移这些历史别名。不会自动修改历史 key 或数据库 collation。

`AuditLogCreate::validate()` 可在入队前复用共享字段约束，无模型复制和数据库 I/O。连接层在构造错误前移除完整数据库 URL 及原始/编码后的 userinfo，重试日志与返回错误均使用脱敏结果；`DatabaseUrl::Debug` 的既有脱敏保持有效。
