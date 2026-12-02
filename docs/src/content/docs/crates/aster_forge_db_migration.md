---
title: "aster_forge_db_migration"
---

> API 参考：[docs.rs/aster_forge_db_migration](https://docs.rs/aster_forge_db_migration)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_db_migration` 提供产品无关的 SeaORM migration 并发协调、执行包装、schema helper，以及 Forge 自有基础设施表的 migration 列表 `forge_migrations()`。产品仓库继续拥有自己的 migration 名称与顺序、`forge_migrations()` 在 Migrator 中的位置、历史兼容策略、业务表定义、数据回填和应用 schema 判定。

## 适用场景

- 多个服务实例同时启动时，串行执行数据库 migration。
- 在同一个跨进程锁内运行标准 `MigratorTrait`，或运行产品自有的 migration history callback。
- 在 PostgreSQL、MySQL 和 SQLite 上幂等删除索引，以及按 MySQL 语义重命名索引。
- 构建通用 bigint 自增主键、UTC 时间列和 JSON text 分阶段迁移列。
- 构建 SQLite FTS5、PostgreSQL trigram 和 MySQL ngram full-text 的 migration 语句。

这个 crate 不接管产品 migration 列表、产品 entity、历史版本识别、升级策略和业务数据回填。

## Forge 自有表的 migration

Forge 自有基础设施表（`runtime_leases`、`scheduled_tasks`、`mail_outbox`、`audit_logs`、`system_config`）的建表和后续 schema 变更都由 Forge 以 migration 列表 `forge_migrations()` 交付。产品在 Migrator 里**注册一次**，之后升级 Forge 会自动带上新的 Forge migration，不再手写调用 Forge builder 的 migration。

### 产品规则

SeaORM（`sea-orm-migration` 2.0）把历史当作集合：pending = 列表里有、`seaql_migrations` 里没有的名称，按列表顺序执行；历史里有、列表里没有的名称是启动硬错误；默认只有 PostgreSQL 把每条 migration 包在事务里。由此：

1. `migrations.extend(forge_migrations())` 永远是产品 migration 列表的**最后一行**，新的产品 migration 写在它前面。
2. 产品 migration 不依赖 Forge 自有表：不建指向它的外键、不对它做 DDL、不往里回填数据。全新数据库上所有产品 migration 都先于任何 Forge 条目运行，这类依赖只会在全新安装时出错。Forge 表的变更只通过 Forge 发版交付。
3. Forge 条目永不改名、删除或重排（已应用但列表缺失的名称会让启动失败），因此**不支持**把 Forge 降级到某条已应用 migration 之前的版本。每个追加了 `forge_migrations()` 条目的 Forge 发版都会在 CHANGELOG 的 **Migrations** 中写明。
4. Forge 条目只做扩张（expand-only），按滚动部署安全的标准编写：新实例执行 migration 时旧实例仍在新 schema 上服务，所以条目只会新增表、nullable 或带默认值的列和索引。删除、改名、收窄类型、无默认值的 `NOT NULL` 走 expand/contract：版本 N 增加新形状并双写，产品完成采用，之后的版本再用新条目移除旧形状。
   **滚动部署的支持范围**：Forge 发布 1.0 正式版之后，才保证 Forge 条目可以滚动部署；产品则从它自己的首个正式版开始保证。在此之前，Forge 或产品的某次发版可能要求所有实例一起升级（例如产品接入时一次性规范化已有数据的 migration），这种发版会在 release notes 里写明。
5. 启动时用 `run_product_migrations` 在跨进程 migration 锁内运行 Migrator，再校验 Forge 条目都已注册并已应用：

```rust
use aster_forge_db_migration::{MigrationLockOptions, run_product_migrations};

impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations: Vec<Box<dyn MigrationTrait>> = vec![
            Box::new(m20260606_000001_foundation_schema::Migration),
            // ... 产品 migration（新的写在这里）...
        ];
        migrations.extend(aster_forge_db_migration::forge_migrations()); // 永远最后一行
        migrations
    }
}

// 启动、测试和测试模板构建统一调用它，不直接调用 `Migrator::up`。
run_product_migrations::<Migrator>(&db, &MigrationLockOptions::new("aster_product:database_migrations"))
    .await?;
```

`run_product_migrations` 失败时返回 `ForgeMigrationsError`：`Migration(DbErr)`（锁或 migration 失败）、`History(DbErr)`（读取历史失败，包括历史里有列表没有的名称）、`Pending(ForgeMigrationsPending { not_registered, not_applied })`。只想校验（例如只读副本、诊断命令）时调用 `verify_forge_migrations_applied::<Migrator, _>(&db)`；它只读，不会建 `seaql_migrations`。

产品用自己的 migration 名建过 Forge 表时，校验仍要求对应的 Forge 条目已经运行：表存在不能代替条目。Forge 条目在已有表上只补缺失的部分，代价很低，并且保证后续追加到这张表上的 Forge 条目有一致的起点。

产品目前只调用 `up`。`down`、`fresh`、`refresh`、`reset` 没有加锁版本；确实需要时（例如运维命令）在 `with_migration_lock` 的 callback 里调用，并在该调用点用 `#[expect(clippy::disallowed_methods, reason = "...")]` 说明原因。

### 表的选择

`runtime_leases` 总是包含在列表里；其他表各有一个 Cargo feature，产品只启用自己用到的表：

| Feature | 表 |
| --- | --- |
| （默认） | `runtime_leases` |
| `scheduled-task` | `scheduled_tasks` |
| `mail-outbox` / `mail-outbox-native-tls` | `mail_outbox`（与 `aster_forge_db` 相同的 TLS 选择） |
| `audit-log` | `audit_logs` |
| `system-config` | `system_config` |

列表按表分组，组的顺序固定，组内条目只追加。后来启用一个 feature 会把这组条目作为 pending 加入；条目已经运行后再关闭 feature 不受支持（历史里会出现列表没有的名称）。

### 当前列表

名称和组内顺序是持久契约，只会追加：

| 名称 | Feature | up | down |
| --- | --- | --- | --- |
| `forge_m20261201_000001_runtime_leases` | 默认 | 表不存在时用 `create_runtime_leases_table` 的原始形状建表 | no-op：表可能由产品自己的 migration 创建并负责删除；留下的空租约表无害，再次 up 会识别它 |
| `forge_m20261201_000002_runtime_lease_generation` | 默认 | 先确保表存在，再在缺少时添加 64 位 `generation NOT NULL DEFAULT 0`；已有 row 为 0，升级后第一次获得变为 1 | 存在时删除该列；重新添加后 generation 从 0 开始，只应与使用它的二进制一起回滚 |
| `forge_m20261202_000100_scheduled_tasks` | `scheduled-task` | 表不存在时建表；逐个按名称补齐 `idx_scheduled_tasks_namespace_name_unique`、`idx_scheduled_tasks_next_run` | no-op |
| `forge_m20261202_000101_mail_outbox` | `mail-outbox` | 同上；索引 `idx_mail_outbox_due`、`idx_mail_outbox_processing`、`idx_mail_outbox_sent_at` | no-op |
| `forge_m20261202_000102_audit_logs` | `audit-log` | 同上；基础索引（created_at、action、user_id）和查询索引（action_created_user、created_id、user_created_id、action_created_id、entity_type_created_id） | no-op |
| `forge_m20261202_000103_system_config` | `system-config` | 同上；索引 `idx_system_config_key_unique` | no-op |

- 每个 up 都先查 catalog（`SchemaManager::has_table` / `has_column` / `has_index`），**每一步**都幂等：MySQL 和 SQLite 没有事务性 DDL，中途失败后整条条目会从头重跑。可在全新数据库、产品用自己的 migration 名建过表（含只建了部分索引）的数据库上运行，重复运行不改变数据，也不动产品自己加在 Forge 表上的索引。三种后端行为一致。
- 表缺失时选择**创建**而不是跳过：Forge 拥有这张表，跳过会让 store 遇到半迁移的 schema。
- 建表条目的 `down` 都是 no-op：表可能属于产品 migration，再次 up 会识别它。
- 已经用自己的 migration 建过这些表的产品保留那些 migration，只追加 `forge_migrations()`。AsterDrive 和 AsterYggdrasil 建表用的就是 Forge builder 和相同索引名，Forge 条目只会补缺失的索引。
- 需要 schema 变更的 store 在第一次操作时检查自己依赖的结构并返回命名缺失 Forge migration 的类型化错误（例如 `RuntimeLeaseDbStore::verify_schema()` 返回 `RuntimeLeaseStoreError::SchemaOutdated { missing, migration }`），从不降级到旧 schema；整份列表是否注册并应用由 `verify_forge_migrations_applied` 在启动时统一检查。
- 滚动升级：先运行 migration，再滚动部署新版本。混合版本期间旧节点获得 lease 时不递增 `generation`，旧节点 release 时还会**删除** lease row，之后的获得会让 generation 从 1 重新开始，正在运行的旧任务手里的 fence 可能再次匹配。因此依赖 fencing 之前：确认旧版本节点全部退出；停止并排空混合版本期间启动的 leased 任务，丢弃它们的 fence；之后只用重新获得的 fence 启动受保护任务（例如所有节点升级后整体重启一次 scheduler，或等一次正常的 lease 交接）。

## Cargo 接入

```toml
[dependencies]
aster_forge_db_migration = {
    git = "https://github.com/AsterCommunity/AsterForge",
    package = "aster_forge_db_migration",
}
```

## Migration 并发协调

迁移历史没有额外兼容分支的产品，可以直接运行 migrator：

```rust
let options = aster_forge_db_migration::MigrationLockOptions::new(
    "aster_product:database_migrations",
);
aster_forge_db_migration::run_migrator_with_lock::<migration::Migrator>(
    writer_db,
    &options,
    None,
)
.await?;
```

需要自行检查历史 migration 的产品，保留本地策略并传入 callback：

```rust
aster_forge_db_migration::with_migration_lock(writer_db, &options, |connection| {
    Box::pin(apply_supported_product_migrations(connection))
})
.await?;
```

PostgreSQL 使用私有单连接 pool 的 session advisory lock。等待时通过 `pg_try_advisory_lock` 每 25ms 重试，每次语句都在 autocommit 下结束，不在等待事务内保留 snapshot，避免与另一个实例的 `CREATE INDEX CONCURRENTLY` 形成等待环。session 锁与相同 key 的旧 transaction advisory lock 互斥，保留跨版本锁域。

默认 PostgreSQL callback 仍在事务内执行，失败时回滚。如果 migrator 包含并发建索引或需要每批独立提交的回填，显式关闭外层事务：

```rust
let options = aster_forge_db_migration::MigrationLockOptions::new("aster_product:database_migrations")
    .with_postgres_transaction(false);
```

此时 SeaORM 仍按每个 migration 的 `use_transaction` 决定内部事务。产品必须让非事务 migration 可恢复、可重试，并处理 PostgreSQL 并发建索引失败留下的 invalid index。

PostgreSQL 在成功、错误或取消时关闭私有 session，释放 session lock，不把带锁连接放回产品 writer pool。MySQL 在同一条连接上执行 `GET_LOCK` 和 `RELEASE_LOCK`。SQLite 不额外申请进程级锁，但 callback 仍在事务内执行。

锁标识是持久化部署契约。已经有 migration lock 的产品接入时必须保留原 PostgreSQL advisory key 和 MySQL namespace，避免滚动升级期间新旧实例使用不同锁：

```rust
let options = aster_forge_db_migration::MigrationLockOptions::new(
    "aster_product:database_migrations",
)
.with_postgres_advisory_key(EXISTING_PRODUCT_LOCK_KEY)
.with_mysql_timeout_seconds(300);
```

MySQL namespace 必须为 1 到 64 字节且不得包含 NUL。timeout 必须能转换为有符号 64 位整数。非法配置会在打开事务前返回 `DbErr`。

## Schema helper

Migration 专用 helper 由 crate 直接导出：

```rust
aster_forge_db_migration::drop_index_if_exists(
    manager.get_connection(),
    "background_tasks",
    "idx_background_tasks_due",
)
.await?;

manager
    .create_table(
        Table::create()
            .table(Example::Table)
            .col(aster_forge_db_migration::big_integer_primary_key(Example::Id))
            .col(
                aster_forge_db_migration::utc_date_time_column(
                    manager,
                    Example::CreatedAt,
                )
                .not_null(),
            )
            .to_owned(),
    )
    .await?;
```

`big_integer_primary_key` 统一构建 signed 64-bit、非空、自增主键。`utc_date_time_column` 在 MySQL 使用 `datetime(6)`，在 PostgreSQL 和 SQLite 使用 SeaORM 对应的带时区时间表示。

`json_text_column_for_final_schema` 会避开 MySQL 不兼容的 TEXT 默认值，同时在 PostgreSQL 和 SQLite 上保留 `{}` 默认值。`nullable_json_text_column_for_backfill` 用于先加 nullable 列、完成数据回填、再收紧 `NOT NULL` 的分阶段 migration。

`drop_index_if_exists` 在 PostgreSQL 和 SQLite 使用原生 `IF EXISTS`；MySQL 会先查询 `information_schema.statistics`。`rename_mysql_index_if_exists` 仅用于 MySQL，并在源索引不存在或目标索引已经存在时保持幂等。

## 搜索加速 helper

SQLite FTS5 同步、PostgreSQL trigram extension/index 和 MySQL ngram full-text builder 也属于 migration 机械层。产品只保留具体表名、字段名、索引名和 trigger 名：

```rust
let config = aster_forge_db_migration::SqliteFtsConfig {
    virtual_table: "documents_search_fts",
    source_table: "documents",
    columns: &["name", "description"],
    insert_trigger: "trg_documents_search_fts_ai",
    delete_trigger: "trg_documents_search_fts_ad",
    update_trigger: "trg_documents_search_fts_au",
};
let statements = aster_forge_db_migration::sqlite_fts_up_statements(&config)?;
aster_forge_db_migration::execute_sqlite_statements(
    manager,
    statements,
    "create document search acceleration",
)
.await?;
```

`sqlite_fts_up_statements` 以源表的 `id` 列作为 FTS `rowid`。以其他整数列为键的表（例如 `user_profiles.user_id`）改用 `sqlite_fts_up_statements_with_rowid(&config, "user_id")`，该列用于回填和三个同步 trigger，并与其他 identifier 一样校验；查询时把同一列传给 `aster_forge_db::search_query::sqlite_fts_match_condition`。down 语句与 rowid 列无关。

生成 raw SQL 的 builder 会拒绝空字段列表，以及包含 ASCII 字母、数字和下划线以外字符的 identifier，避免把不受约束的字符串直接拼入 migration SQL。

## 错误边界

Callback 失败且清理成功时，原始 callback `DbErr` 会保持不变。锁申请、锁释放、commit 和 rollback 失败属于基础设施错误，由产品启动边界映射成产品日志或退出错误。Callback 与 MySQL lock release 同时失败时，返回错误会同时保留两部分信息。

产品不需要再包一层只做透传的 migration helper。只有注入稳定 lock key、选择 migration history 分支、记录产品指标或映射产品启动错误时，才保留产品侧 adapter。

## 测试

```bash
cargo test -p aster_forge_db_migration --lib
cargo test -p aster_forge_db_migration --test coordination_containers
cargo test -p aster_forge_db_migration --all-features --test forge_tables
cargo clippy -p aster_forge_db_migration --all-targets --all-features -- -D warnings
```

单元测试覆盖配置边界、SQLite commit/rollback、跨数据库 SQL 生成、索引幂等行为和非法 identifier。容器测试使用真实 PostgreSQL 与 MySQL，验证相同 namespace 的并发串行化，以及 callback 失败后锁可以继续获取。产品仓库仍需通过本地 Cargo patch 保留 migration history、fresh database 和滚动升级兼容测试。

## 标识符与 SQL 语句边界

extension 名称作为单个双引号 PostgreSQL identifier 输出；索引名称按目标数据库转义内嵌引号，包含公开 PostgreSQL index builders。PostgreSQL helper 允许合法带引号、连字符或非 ASCII 的名称，不把名称当作 SQL 片段。`rename_mysql_index_if_exists` 的表名和新旧索引名则仅接受非空 ASCII 字母、数字和下划线，其他名称会被 `validate_mysql_identifier` 拒绝。产品继续拥有 migration 清单和名称来源；`execute_sqlite_statements` 明确执行调用方提供的 SQL，不是参数化查询入口。
