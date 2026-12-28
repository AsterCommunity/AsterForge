---
title: "aster_forge_audit"
---

> API 参考：[docs.rs/aster_forge_audit](https://docs.rs/aster_forge_audit)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_audit` 提供 Aster 产品共享的 audit runtime component，并拥有 audit log 表 `aster_forge_audit_logs`：表的 entity、store、Forge 迁移条目、旧表导入和缓冲写入器都在这个 crate 里（RFC 0001 领域自有表，audit 是第一个试点）。它不定义产品审计动作，也不接管 audit presentation；它把 Aster 服务里重复的 shutdown 生命周期、batch/delayed flush、queue overflow 和显式 writer ownership 收敛到统一实现。

## 选择入口

审计有两种写入语义，每种只有一个入口（[#272](https://github.com/AsterCommunity/AsterForge/issues/272)）：

| | **尽力而为**（默认） | **原子**（例外） |
| --- | --- | --- |
| 入口 | `AuditWriter`：后台队列，失败的写入有恢复文件并可重放 | `AuditLogStore::create_in(&impl InTransaction)` / `create_many_in` |
| 和业务事务的关系 | 无。产品在自己的事务提交之后再记录 | 同一个事务 |
| 审计失败时 | 记日志后吞掉；失败的写入保留并重放。**业务操作永远不会因此回滚** | 错误向上传播，业务事务回滚。**这是有意的**：没有审计记录的操作不能算数 |
| 用于 | 登录、下载、普通操作：几乎所有场景 | “没有审计就不能发生”的变更，例如角色或权限变更、存储策略提升、强制清除 |
| 可接受的丢失 | 业务提交之后、写入之前进程崩溃时还在队列里的记录。对尽力而为可以接受 | 无 |

“审计不能回滚业务”靠**选择尽力而为的入口**来保证，而不是在业务事务里捕获错误。没有第三种模式（“在调用方的连接上写，但吞掉错误”）：它夹在两种语义之间，是近似重复的入口，Forge 不提供，产品里已有的这类写法要删掉。`create_in` / `create_many_in` 里的任何错误，包括 `IdempotencyConflict`，都要让产品回滚业务事务：同一个 key 不同内容是产品 bug，对原子审计来说回滚是对的。`create_many` 用来重放 `AuditWriter` 未确认的记录。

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
| `store` | `aster_forge_audit_logs` 表：`AuditLogStore`（`ForgeStore`）、facade 类型、缓冲 `AuditWriter` 和流式 CSV 导出（`AuditLogStore::export_csv`）。只读写、不跑迁移的消费方只开这个，依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`（CI 的 `check-db-runtime-isolation.py` 检查）。 |
| `migrations` | 依赖 `store`；本领域的迁移集合 `migrations()` 和旧表导入 `legacy`。 |
| `tasks` | 依赖 `store`；审计日志的 upkeep `AuditLogStore::upkeep`（#706），一个产品注册进 leased group 的 scheduled task。 |
| `test-support` | 测试专用（只在 `[dev-dependencies]` 开；它打开 `aster_forge_db/test-support`，release profile 构建被拒绝）：测试支撑项统一从 `testing` 模块导出（`testing::AuditLogRetention` 给需要自己传 `limit` 的测试；writer 的故障注入控件 `testing::AuditWriterFaults` / `testing::AuditWriterFault` 由 `AuditWriter::faults()` 取得，见下文“故障注入”；`testing::accepted_record(request, created_at)` 给需要指定 key 的 `create_many` 重放/冲突测试构造带时间的 `AuditRecord`，时间按存储形式截断到微秒，不可存的时间返回错误）。 |
| `database-container-tests` | 测试专用：PostgreSQL / MySQL 容器测试，产品不要启用。 |

两个 feature 都不选数据库 TLS 后端（RFC 0001 未决问题 1）：产品在 `aster_forge_db` 上选一次（默认 `rustls`），Cargo 的 feature 合并会让整棵树用上它。这个 crate 不依赖 `aster_forge_mail`：关机顺序由产品显式传入（见下节）。

## Component

审计进 runtime 只有一条路（#606）：`AuditComponent`（feature `store`），一个组件 `AUDIT_COMPONENT`（`audit`），
围绕产品的 `AuditWriter`。旧的八个入口（`audit_component`、`audit_component_infallible`、
`shutdown_audit_component`、`server_start_audit_component`、`server_shutdown_audit_component`、
`audit_manager_component`、`audit_writer_component`、`audit_component_with_writer`）和组件名
`AUDIT_LOGS_COMPONENT`、`AUDIT_MANAGER_COMPONENT`、phase 名 `AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE` 已删除。

```rust
use aster_forge_audit::{AuditComponent, AuditLogDraft, ServerLifecycle};

/// 产品的生命周期条目：自己的 action 和 details；审计范围关闭时返回 `None`。
fn lifecycle_entry(state: &AppState, event: ServerLifecycle) -> Option<AuditLogDraft> {
    state.audit_enabled().then(|| match event {
        ServerLifecycle::Start => audit::system_entry(AuditAction::ServerStart),
        ServerLifecycle::Shutdown => audit::system_entry(AuditAction::ServerShutdown),
    })
}

AsterRuntime::builder()
    .component(AuditComponent::new(
        state.audit_writer.clone(),
        &[aster_forge_mail::MAIL_OUTBOX_COMPONENT, BACKGROUND_TASKS_COMPONENT],
        state.clone(),
        lifecycle_entry,
    ))
    .component(DatabaseRuntimeComponent::new(db_handles, &[/* .., */ aster_forge_audit::AUDIT_COMPONENT]));
```

生命周期条目是值，不是闭包：产品给一个普通函数 `fn(&S, ServerLifecycle) -> Option<AuditLogDraft>`
（`LifecycleRecord<S>`），和账号流程的 `flow_audit` 同一个模型；不带幂等 key，writer 在接纳时生成它。Forge 用 writer 记它。

phase 顺序（`AUDIT_COMPONENT` 内按注册顺序，组件之间按依赖）：

| 阶段 | phase | 内容 |
| --- | --- | --- |
| startup（required） | `AUDIT_WRITER_START_PHASE` | 启动 writer |
| startup（required） | `SERVER_START_AUDIT_PHASE` | 记 `ServerLifecycle::Start` 的条目 |
| shutdown | `SERVER_SHUTDOWN_AUDIT_PHASE` | `after` 里的组件（mail drain、后台任务组）全部关闭之后，记 `ServerLifecycle::Shutdown` 的条目 |
| shutdown | `AUDIT_WRITER_DRAIN_PHASE` | 在 drain timeout（默认 `DEFAULT_AUDIT_DRAIN_TIMEOUT` = 5 s，`.drain_timeout(..)`）内 drain 并停止 writer，join worker |

数据库组件把 `AUDIT_COMPONENT` 列为依赖，于是关机顺序是：后台任务停止 → mail drain → 审计关机记录 → writer drain → 数据库关闭。

生命周期条目失败的策略（定一次）：启动时 writer 拒收（`Invalid`、`Clock` 等，产品配错）让 required 的
`SERVER_START_AUDIT_PHASE` 失败，runtime 不启动；writer 已接收、只是还没写成（`DirectFailed`、
`DirectPending`）不算失败，writer 会重试（WARN）。关机时不再拒绝什么：关机条目失败记 WARN，phase 成功，drain 照常进行。关机条目只在启动条目已经记下（被接收或被保留重试）之后才写：启动在那之前中止的 runtime 不会留下没有对应启动记录的关机记录（#606 review）。

两处 drain 超时各管一段：组件的 `.drain_timeout(..)` 限制 runtime 关机时的 drain；`finish_audit(.., drain_timeout)` 在 runtime 返回之后调用，writer 通常已经停了，它只把剩下未确认的记录保全到恢复文件。启动阶段按注册顺序执行（依赖只决定关机顺序），所以先注册 `AuditComponent`，再注册 `after` 里那些在启动时就会记审计的组件。生产者先注册时启动期记的审计被拒为 `NotRunning`：writer 对一轮连续拒绝第一次记 WARN（重复 DEBUG、之后接受记录时 INFO），并计入 `refused_not_running`，不再静默丢失。
writer 自己的失败是 `AuditWriterPhaseError`：startup 时 writer 不在 `Created` 状态是 `NotStartable`，
drain 后仍有未确认记录是 `DrainIncomplete`（带剩余数量和失败分类，不带记录内容或数据库文本），
drain timeout 超出时钟范围是 `DrainTimeoutOutOfRange`，用 `downcast_ref` 从报告里取回。

`AuditComponent` 是一个 `RuntimeComponentBundle`：交给 `.component(..)`，
或在组件图测试里 `register_bundle`。`after` 总是显式写出（没有就 `&[]`）；Forge 不按 feature 隐式补依赖，
`MAIL_OUTBOX_COMPONENT` 这个常量不需要启用 mail 的 `runtime-component` feature。没有 mail outbox 的 follower
传 `&[BACKGROUND_TASKS_COMPONENT]` 这样的生产者依赖即可。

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
use aster_forge_db::schema::ForgeStore;

let forge = aster_forge_db_migration::ForgeMigrations::new()
    .extend(aster_forge_audit::migrations());
let ready = aster_forge_db_migration::run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
let audit = aster_forge_audit::AuditLogStore::connect(&ready, db_handles.clone())?;
```

- 条目以 `com.astercosm.forge.audit/m20261204_000001_audit_logs` 记录在 `aster_forge_migrations`；领域常量 `aster_forge_audit::DOMAIN` 同时是 store 的 `ForgeStore::DOMAIN`。
- 没有 extend audit 时，`AuditLogStore::connect` 在启动时失败（`StoreNotReady`），写明缺失的表和要 extend 的领域；列缺失时 `run_product_migrations` 返回 `ForgeMigrationsError::Schema`，逐列列出。同一领域 extend 两次是装配错误；历史里有本次构建不认识的 audit 条目时返回 `UnknownHistory`，不做任何修改。
- 只跑运行时、不跑迁移的消费方用 `SchemaPreflight::new(&db, clock.clone()).require::<AuditLogStore>().run().await?` 得到 `ForgeReady`。
- store 只在启动时构造一次，之后 clone（共享连接池）。

采用之前建过旧表 `audit_logs` 的产品：旧 migration 改用 `aster_forge_audit::legacy` 的冻结 builder（`create_audit_logs_table` 等，原来在 `aster_forge_db_migration::legacy`），再追加一条导入 migration：

```rust
async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    aster_forge_audit::legacy::import().run(manager).await?;
    Ok(())
}
```

导入保留 id（PostgreSQL 的序列会移到导入值之后），先检查再改动，校验行数后提交，最后删旧表，可重复执行；详细保证见 `aster_forge_db_migration` 文档的旧表导入一节。旧行没有幂等 key 和请求摘要，导入通过 `LegacyImport::derived_columns` 补齐，旧表本身从不修改：key 是 `legacy:<id>`，由数据库在复制语句里算出，并参与写入前的冲突检查，产品行已经占用某个 `legacy:<id>` 时整次导入以 `LegacyImportError::Conflicts` 拒绝，什么都不写；摘要由 Forge 在复制事务里按行内容计算（SQLite 没有 SHA-256），与 store 对新请求用的是同一个函数。

### Store

entity 和行类型是 crate 私有的，产品只能通过 `AuditLogStore` 读写（`compile_fail` doctest 保证外部无法引用 `Entity`、`Model`、`ActiveModel`、`Column`）：

原子审计（#272）在产品的业务事务里写，审计失败时整个事务回滚：

```rust
aster_forge_db::transaction::with_transaction(&db, async |txn| {
    product_repo::change_role(txn, user_id, role).await?;
    let draft = aster_forge_audit::AuditLogDraft {
        user_id: ctx.user_id,
        action: action.as_str().to_string(),
        entity_type: entity_type.as_str().to_string(),
        entity_id,
        entity_name: entity_name.map(ToOwned::to_owned),
        details: details.map(|value| value.to_string()),
        ip_address: ctx.ip_address.clone(),
        user_agent: ctx.user_agent.clone(),
        // 不带时间：store 用自己的时钟写 `created_at`（#394）。
    };
    let entry: aster_forge_audit::AuditLogEntry = audit
        .create_in(
            txn,
            draft.with_key(event.audit_key.clone()),
        )
        .await?
        .into_entry();
    Ok::<_, ProductError>(entry)
})
.await?;
```

`AuditLogDraft` 是同一个事件的字段集合：尽力而为的 `AuditWriter::record` 接收它并在接纳时生成 key；原子审计用 `with_key` 加上这个事件在第一次尝试前生成一次、每次重试都复用的稳定 key（也可以直接构造 `AuditLogCreate`）。

尽力而为的审计（登录、下载等）在业务提交之后交给 `AuditWriter::record`，见下文“Buffered writer”。

`_in` 方法收 `&impl InTransaction`（`DatabaseTransaction` 或借来的 `TransactionRef`），只用于原子审计（见上文“选择入口”）；尽力而为的审计走 `AuditWriter`。`create_many` 在 store 自己的连接上写，用来重放 writer 未确认的记录。

| 方法 | 说明 |
| --- | --- |
| `create_in(txn, ..)` | 按幂等 key 在产品事务里写一行，返回 `AuditLogCreateOutcome`，随产品数据一起提交或回滚，只用于原子审计：任何错误都让产品回滚业务事务（#272）。先是一条 `aster_forge_db::lock::insert_locked`（PostgreSQL 和 SQLite 上是不带目标的 `ON CONFLICT DO NOTHING`，任何唯一键被占都跳过这一行；MySQL 上是 `ON DUPLICATE KEY UPDATE id = id`，不用会吞掉其他错误的 `INSERT IGNORE`；批量写入仍是 `ON CONFLICT (idempotency_key) DO NOTHING`）。插入成功后才读 store 的时钟（生成 `ForgeReady` 时传入的进程时钟，#445；D1，#286），在行锁之下用一条 `UPDATE` 写 `created_at`（`Inserted::stamp`），失败是 `AfterInsert`（行已写入，回滚产品事务，绝不提交；`UPDATE` 本身的锁超时、死锁可重试，重跑产品事务即可）。`create_in` 失败或被取消后都要回滚事务，不能提交：insert 和 stamp 是两条语句，停在两者之间的创建会在事务里留下时间为 Unix epoch 的行。插入成功是 `Created(entry)`：不回读，返回值由请求、insert 报告的 id 和写入的时间构造，与之后读到的行在三个后端上完全相同。key 已被占用时用加锁读取已存的行并比较请求摘要：相同是 `AlreadyPresent(entry)`（已存的行，保留第一次的 `created_at`），不同是 `IdempotencyConflict`；两种情况都不写入。可重试的错误来自三条语句之一：insert 本身（锁超时、死锁），或者只在 insert 跳过这一行之后才执行的那次读取（锁超时；按 key 读不到行时是可重试的 serialization failure：该行在 insert 和读取之间被删掉，例如 `delete_expired` 并发清理了它，或者另一个唯一键冲突了，现实中是 PostgreSQL 落后的自增序列：每次尝试让序列前进一位，序列越过所有已占用的 id 之后重试才会成功，可能要重试多次），这两种都没有写入；或者 insert 写入之后的 stamp（`AfterInsert`），由产品回滚撤销。insert 写入成功的创建从不回读。insert 自身的响应丢失（连接断开）时结果未知、不归为可重试，但用同一个 key 和同一个请求重试是安全的：上次已写入就返回那一行，没写入就这次写入。 |
| `create_many` | 重放 writer 接受过的 `AuditRecord`（`unconfirmed()`）：每行写记录被接受时的时间（`AuditRecord::created_at`），不读时钟，重放多晚都一样。先校验全部记录并计算摘要：批内重复的 key 内容相同算一条（存第一条的时间）。然后按一条语句在这台服务器上能带的行数（绑定参数上限，MySQL 上还有 `max_allowed_packet`，按最大可能的行计算）按请求顺序分块，每块一个事务：一条多行 `INSERT` 跳过已占用的 key（`ON CONFLICT (idempotency_key) DO NOTHING`，MySQL 上是 `ON DUPLICATE KEY UPDATE id = id`），再用一次加锁读取取回这一块所有 key 的摘要逐个比较（PostgreSQL 和 SQLite 上 insert 写入的行数等于这一块的条目数时省去这次读取：没有 key 被占用，#449），key 属于另一个条目时（表里或同一批里），这一条改用 `conflict:<key 和内容的哈希>` 存储：每次尝试得到同一个 key，所以重试仍只存一次；条数在 `AuditLogBatchOutcome::key_conflicts`。某一块失败就停下，之前的块保持已提交；错误是 `AuditLogBatchError { error, unconfirmed }`，`unconfirmed` 按请求顺序列出所有未确认的请求（可能含提交结果未知、其实已写入的那一块），再写一遍是安全的。返回 `AuditLogBatchOutcome { entries, key_conflicts }`，`entries` 是批内不同条目的数量，都已存好（本次或之前写入）；不区分本次新建和之前已有，因为 MySQL 驱动把跳过的重复行也计入影响行数，一条多行语句报告不了。重试只补写缺的条目，前提是原来的行还在：保留期清理（`delete_expired`）删掉的条目会被重新写入。共享 key 的并发批次在 MySQL 上可能因 InnoDB 的重复键锁而死锁、在 PostgreSQL 上可能因 `ON CONFLICT DO NOTHING` 等待未提交的冲突插入而死锁，这个错误可重试，重试同样安全。空批次直接返回。 |
| `create_many_in(txn, ..)` | 原子审计的批量入口（#272）：在产品事务里写一批，随产品数据一起提交或回滚：检查和分块语句同 `create_many`，直接在 `txn` 里执行；每块在插入前读一次 store 的时钟，整块用这一个时间（MySQL 没有 `RETURNING`，一条多行插入说不出哪些行是它写的；`created_at` 没有过期语义，插入等锁只会让时间略早）。读数无法存储时是 `Clock`，这一块什么都没写。`txn` 是任何 `InTransaction`：自己持有的事务传 `&txn`，`with_transaction` 回调里直接传 `txn`；在 `AuthConnection` 的事务里先绑定 `let txn = auth.transaction();`（按值返回的 `TransactionRef`，`Copy`，#404）再传 `&txn`。借来的 `TransactionRef` 不能开 savepoint，所以这批写入没有 savepoint：出错时这批的部分行可能已经在产品事务里。只有非法请求和批内重复 key 的 `IdempotencyConflict` 在写入前就被拒绝；其他错误（包括与表里已有行的冲突）都要回滚产品事务（一个 key 用在两条审计上是产品 bug；`Database` 错误可能已经结束了事务，例如 MySQL 死锁），可重试的错误再重跑整个产品事务。错误是 `AuditLogStoreError`。 |
| `find_by_idempotency_key(key)` | 按幂等 key 查一行；没有返回 `None`。 |
| `find_record(record)` | 查 writer 接受过的 `AuditRecord` 已存的 `AuditLogEntry`：自己的 key 且请求摘要相同的行，或 key 属于别的请求时 writer 用派生冲突 key 存下的那一行（#457）；都没有返回 `None`。 |
| `count_created_between(start, end)` | 统计 `[start, end)` 内的行。 |
| `count_created_between_with_actions` | 同上，限定 action；action 列表为空返回 0。 |
| `count_distinct_users_created_between_with_actions` | 统计正数 user id 的去重数（系统事件 `0` 不计）。 |
| `upkeep(&settings, &retention)`（feature `tasks`，#706） | 审计日志的 upkeep：一个 scheduled task，产品注册进 leased group；每次运行读产品配置里的保留期（`RetentionDays`，0 表示永久保留，读不出来也按永久），最多删 10,000 行。删除本身（`AuditLogRetention::delete_expired`，只在 `test-support` 下导出给测试）：先读 store 的时钟（`now_unlocked(NoLock)`），删除 `created_at < 读数 - retention` 的行，最旧的先删，每次调用最多 `limit` 行，返回删除数（#412）。`limit` 是一次维护 tick 的预算：产品每个 tick 调用一次，积压超过预算时由之后的 tick 逐步清完。按每批最多 256 行分批，每批一个事务，先读出最旧的一批主键，再经 `lock::KeyOrdered` 按主键顺序逐行删除，`skip_locked`：别的事务持有的行留到下一个 tick（#543）。某一批读到的行少于请求数（已经没有过期行）、某一批一行也没删掉（被另一个清理持有）或预算用完时结束。在 PostgreSQL、MySQL 上从不等待产品事务，也不锁范围；SQLite 上每批事务以 `BEGIN IMMEDIATE` 开始，和其他写一样等写锁，也不会跳过任何行。产品只给保留期，不再自己算截止时间。保留期往回超过 Unix epoch 时什么都不删、不碰数据库；保留期为零删除读数之前的所有行，允许运维关闭保留期的产品自己跳过调用。读数不可存返回 `Clock`，什么都没删。 |
| `find_with_filters_cursor(AuditLogQuery { filter, order, limit, cursor })` | 按 `order`（`AuditLogOrder`，与 CSV 导出相同的七个排序 key、两个方向，默认 `CreatedAt` 倒序）keyset 分页，`filter` 是与 CSV 导出共用的 `AuditLogFilter`，`limit` 是 `aster_forge_api::PageLimit`，超过 `PAGE_LIMIT_MAX`（200，公开常量，#841）时截到它；产品的路由用同一个常量夹客户端的 `limit`（`limit_or(50, PAGE_LIMIT_MAX)`），两边不会不一致，返回 `aster_forge_api::CursorPage<AuditLogEntry, AuditLogCursor>`（`items`、`total`、夹过的 `limit`、`next_cursor`，#728）；错误是 `AuditLogQueryError`。 |
| `find_created_between(start, end, after, limit)` | 按 `(created_at, id)` 正序扫描 `[start, end)` 内的行，从 `after`（上一页的最后一条，第一页传 `None`）之后开始，至多 `limit` 条（限制在 `1..=1000`），空页表示结束。用于有界内存地聚合一个时间段：不计数、不开快照。 |
| `export_csv(filter, order, layout, product)` | 流式 CSV 导出，见下文“CSV 导出”。 |

幂等 key（`aster_forge_utils::idempotency_key::IdempotencyKey`）标识一次逻辑审计事件，不标识内容摘要。两条写入路径的 key 归属不同：

- **尽力而为（`AuditWriter::record`）**：产品传不带 key 的 `AuditLogDraft`，writer 在接纳时调一次 `IdempotencyKey::mint()`（随机 UUID v4）并把 key 保存在 `AuditRecord` 里，自己的缓冲重试、direct 重试和恢复重放都用同一个 key。因此每次 `record` 调用都是一条新事件：同一个事件再次 `record` 是第二条审计，不是幂等重试；`DirectFailed`/`DirectPending` 后不要重新 `record`（见下文 writer 一节）。
- **原子（`AuditLogStore::create_in` / `create_many_in`）**：调用方在第一次尝试前给事件生成一次稳定 key（已有的事件 id，或随事件生成并保存的 UUID，`IdempotencyKey::mint()` 也可以），该事件的每次重试都复用它，不要每次尝试重新生成。需要跨产品重试幂等或与业务数据同事务提交的事件才走这条路径。

`<action>:<request id>` 只在一个请求对每个 action 至多记一条审计时才可用，而且只覆盖同一请求内的重试（客户端重试是新请求、新的 request id）；`legacy:` 前缀留给导入的旧行，`conflict:` 留给 writer 和 `create_many` 在 key 被占用时为条目派生的 `conflict:<sha256>` key（`create_in`/`create_many_in` 的原子写入遇到同 key 不同内容直接失败为 `IdempotencyConflict`，不派生）。**不要用客户端能决定的值拼 key**，包括请求头里的 request id：两个请求带同一个 id 就是一个 key 用在两条审计上。key 按字节比较（`ddl::binary_key`），大小写不同就是不同的 key。请求摘要（`request_digest`）是 SHA-256，输入是带版本的标签 `com.astercosm.forge.audit/log-request/v1` 和全部内容字段（不含时间）（字符串带长度前缀，可选值带存在字节），所以晚些时候的重试（时钟读数不同）仍是同一条；编码由测试固定，改它需要新的版本标签和存量摘要的迁移。

错误类型是 `AuditLogStoreError`：

- `IdempotencyConflict`：key 已被另一个内容不同的请求占用（或同一批里同一个 key 内容不同）。单条创建和批内重复 key 的拒绝什么都没写；`create_many_in` 里与表里已有行的冲突可能让这批的部分行留在产品事务里，产品要回滚；只有原子入口返回它，writer 和 `create_many` 把这样的条目存到派生的 key 下。原样重试会同样失败，这是产品的 bug（一个 key 用在了两条审计上）；`Display` 不带 key 和任何值。
- `InvalidEntry { field: AuditLogField, problem: AuditLogFieldProblem }`：写入前的校验失败，不碰数据库，原样重试会同样失败。`problem` 是 `Empty`、`TooLong { max_characters }`、`Negative`（`user_id < 0`）、`ContainsNul`。只校验产品自己决定的字段：`user_id`、`action`、`entity_type`。请求不带时间，没有时间字段的校验；时钟读数无法存储时是 `Clock`（`create_many_in`）或 `AfterInsert(StampError::Clock)`（`create_in`）。按变体匹配，不要解析文案。

`created_at` 来自 store 的时钟，按微秒存储：时钟读数已是`Clock` 读数的存储形式（整微秒、不落在闰秒内、在 Unix epoch 到 `LATEST_STORABLE` 之间），`create_in` 的返回值、`create_many` 写入的行和之后的读取结果在三个后端上相同。

字段上限：`action`、`entity_type` 64 个字符，超出拒绝。可选文本由客户端决定，拒绝它等于让客户端把自己的操作挡在审计之外，所以从不拒绝，而是改到能存下（#457）：`entity_name` 255、`ip_address` 128、`user_agent` 512 个字符，超出按字符边界截断；`details` 65,535 字节，超出换成 `{"truncated":true,"original_bytes":<大小>}`；NUL 换成 U+FFFD。改过的字段和原始大小记在 `truncated` 列（`AuditLogEntry::truncated`，`AuditLogTruncation`；CSV 列 `AuditLogColumn::Truncated`）。字符数按 `VARCHAR` 的算法计（启动检查要求 `utf8mb4` / `UTF8`），测试对照迁移里的列定义。读 `details` 的产品代码要能接受这个标记对象。
- `Database(DbError)`：数据库操作失败。`Display` 固定为 “the audit log database operation failed”，不带驱动文本（驱动错误可能带出行里的值）；`DbError` 在变体里，也是 `source()`，保留驱动分类（可重试、提交结果未知、唯一约束、锁超时等）；驱动错误在它的 `DriverError` 里，`Debug` 和整条链都不打印驱动文本（#305）。

`find_with_filters_cursor` 在一个只读快照（`aster_forge_db::transaction::with_read_snapshot`）里先数总数、再取这一页，所以 `total`、`items` 和 `next_cursor` 来自同一个提交状态：`total` 数的是这个快照里所有匹配的行（不只是当前页），`items` 是同一快照里的这一页，`next_cursor` 与两者一致。并发写入只会在下一次查询的快照里出现。

### 有序分页与范围扫描

列表、范围扫描和 CSV 导出共用一条 keyset 查询：排序是全序（排序 key，再按 `id` 同方向），可空的 `EntityName`、`IpAddress` 两个方向都把 `NULL` 排在最后，每页严格从游标之后继续，不用 `OFFSET`。

- **游标。** `AuditLogCursor { direction, value: AuditLogSortValue, id }` 是某一个排序里的位置：`value` 的变体就是排序 key（`Id` 不带值，`CreatedAt(DateTime)`、`UserId(i64)`、`Action(String)`、`EntityType(String)`、`EntityName(Option<String>)`、`IpAddress(Option<String>)`），`order()` 给出它所属的 `AuditLogOrder`。游标可序列化（`Serialize`/`Deserialize`）：线形是 `{"direction":"desc","value":{"key":"created_at","value":"2026-08-20T12:00:00Z"},"id":7}`，`Id` 的 `value` 只有 `key` 没有 `value`，可空 key 的 `value` 为 `null`；反序列化只检查结构，归属排序仍由 store 用 `CursorOrderMismatch` 拒绝。
- **游标与排序绑定。** 游标只在自己的排序里有效：查询的 `order` 与 `cursor.order()` 不同（客户端换了排序却沿用旧游标）时，在读库之前返回 `AuditLogQueryError::CursorOrderMismatch { cursor, query }`，产品按 400 处理；数据库错误是 `AuditLogQueryError::Database(DbError)`。`Display` 是固定文本。
- **跨页一致性。** 每页在自己的快照里读当页和总数；页与页之间按 keyset 继续，所以一行不会列出两次，第一页之前已提交且之后没被删除的行恰好列出一次；两页之间新提交的行只有排在游标之后时才出现。范围扫描同理：扫描开始前已提交且未删除的行恰好返回一次，扫描期间提交的行只有排在已返回的最后一条之后时才会返回。
- **范围扫描。** `find_created_between` 返回完整的 `AuditLogEntry`，不另设投影类型：一行的 details 至多 64 KiB，一页的内存由 `limit` 封顶（Drive 的概览每页 1000 条）。它不复用列表接口，因为列表每页都要在快照里数一次总数，按页聚合整个时间段会把计数重复 N 次，而且列表的 `before` 是闭区间，聚合要的是 `[start, end)`。

### CSV 导出

`AuditLogStore::export_csv` 是审计日志的流式、防公式注入 CSV 导出（#143）。Forge 负责两个产品容易写得不一样的部分：选哪些行（与列表共用的 `AuditLogFilter`、全序的 `AuditLogOrder`、快照边界和 keyset 分页）、单元格编码（`aster_forge_utils::csv`：RFC 4180 引号和公式中和，产品列也一样经过它）、Forge 列的值格式和分块。产品负责 HTTP 路由、权限、行数上限、文件名、导出哪些列和表头文案（含 i18n），以及所有产品列（操作者用户名、details 及其脱敏）。

```rust
use aster_forge_audit::{
    AuditCsvLayout, AuditLogColumn, AuditLogFilter, AuditLogOrder, AuditLogSortKey,
};
use aster_forge_utils::csv::ByteOrderMark;

writer.flush(deadline).await?; // 队列里还没落库的记录先写进去
let layout = AuditCsvLayout::new(ByteOrderMark::Omit)
    .forge("id", AuditLogColumn::Id)
    .forge("created_at", AuditLogColumn::CreatedAt)
    .forge("actor_user_id", AuditLogColumn::UserId)
    .product("actor_username", ProductColumn::ActorUsername)
    .forge("action", AuditLogColumn::Action);
let export = audit
    .export_csv(
        AuditLogFilter { action: query.action.as_deref(), ..AuditLogFilter::default() },
        AuditLogOrder { key: AuditLogSortKey::CreatedAt, direction: SortOrder::Desc },
        layout,
        ProductColumns { state: state.clone() },
    )
    .await?;
if export.total() > PRODUCT_EXPORT_MAX_ROWS {
    return Err(ProductError::export_too_large(export.total()));
}
let body = futures::stream::try_unfold(export, |mut export| async move {
    Ok::<_, ProductError>(export.next_chunk().await?.map(|chunk| (Bytes::from(chunk), export)))
});
// actix: HttpResponse::Ok().content_type("text/csv; charset=utf-8").streaming(body)
```

- **列契约。** `AuditLogColumn` 是 Forge 拥有的列及其值格式（稳定契约）：`Id`、`UserId`、`EntityId` 写整数；`CreatedAt` 写 UTC 的 RFC 3339、毫秒精度（`2026-08-20T12:00:00.000Z`）；`Action`、`EntityType`、`EntityName`、`IpAddress`、`UserAgent` 写文本，没有值是空单元格。表头文案由产品给（建议用上面的 snake_case 名字，与 Drive 现有导出一致），Forge 列和产品列可以任意交错。`AuditCsvProductColumns` 是产品列：每页先调一次 `load_batch`（例如一次查出这一页所有操作者的用户名），然后每条记录调一次 `lookup(batch, entry)` 取出该条已加载的 `Row`，每一格再调 `cell(column, entry, row)` 返回 `CsvCell`；`lookup` 返回 `None` 时该条的 `row` 为 `None`，单元格按产品实现输出。行查询每条一次，不随产品列数重复。只有 Forge 列时用 `NoProductColumns`。
- **脱敏。** Forge 列按存储的值导出，只做公式中和：它们是产品记录的元数据，导出审计日志本来就是为了看它们。幂等 key 和请求摘要从不导出。details 不是 Forge 列：它的 schema 和哪些 key 是秘密属于产品，要导出 details 的产品自己提供这一列并在里面脱敏（Drive 按 key 名删除敏感字段，Yggdrasil 在写入时就把敏感配置值写成 `***REDACTED***`）。entity name 里可能有秘密的产品（Drive 的 share）同样用产品列替换。
- **单元格编码。** 文本单元格一律中和：首字符是 `=`、`+`、`-`、`@`、Tab、CR、LF 或全角 `＝＋－＠`（OWASP CSV Injection 的列表），或者这些字符前面只有空白时，加前缀 `'`；整数不中和（`-5` 是数据）。含 `,`、`"`、CR、LF 的字段按 RFC 4180 加引号、`"` 双写；保证针对按逗号分隔解析的读取方，按 `;` 分列的区域设置的局限见 `aster_forge_utils` 文档的 csv 一节。记录以 CRLF 结尾；只有一个空字段的记录写成 `""`。编码固定 UTF-8，是否带 BOM 由产品在 `AuditCsvLayout::new(ByteOrderMark)` 里选（Excel 打开不带 BOM 的 UTF-8 CSV 会按本地代码页显示中文；带 BOM 时有些程序化读取方会把它算进第一个表头）。
- **流式与内存。** `next_chunk` 依次返回 BOM 和表头、每页一块（每页至多 `AUDIT_CSV_BATCH_SIZE` = 500 行）、最后 `None`；没有匹配的导出只有表头。导出在两页之间只保留最后一行作为 keyset 游标，内存不随行数增长。它是普通的 async 拉取，crate 里没有 stream 或 HTTP 类型。`next_chunk` 在返回之前被取消（例如产品给它加了超时）时导出不前进，下一次调用重读同一页；出错后导出结束，再调返回 `None`；客户端断开时直接丢弃导出即可（不持有事务，DEBUG 日志记录写了多少行）。
- **排序。** `AuditLogOrder` 的 `key` 是 `Id`、`CreatedAt`、`UserId`、`Action`、`EntityType`、`EntityName`、`IpAddress` 之一，后面总跟 `id` 同方向，排序是全序；`EntityName`、`IpAddress` 两个可空 key 的 `NULL` 两个方向都排在最后。默认（`CreatedAt` 倒序）与 `find_with_filters_cursor` 的默认顺序一致；导出与列表走同一条 keyset 查询（见上文“有序分页与范围扫描”）。
- **快照与一致性。** `export_csv` 在一个只读快照里读出匹配行的最大 id 和总数（`total()`，是预检数：产品用它在发送任何字节前检查自己的行数上限，实际写出的行数可能因下面的并发变化与它不同）。之后每页在自己的查询里读 id 不超过这个上界的行，页与页之间不持有事务：一个慢的或卡住的客户端不能因此长时间占住连接池里的连接（SQLite 的写连接池只有一个连接）和数据库最老的快照。代价是两种并发变化会让 `rows_written()` 与 `total()` 不同：id 在快照前分配、事务在快照后才提交的行，只有排在已导出的行之后时才会被导出（总数里没有它），已经越过它的位置时不会导出；导出期间被删除（保留期清理）的行不会被导出。其余匹配的行都恰好导出一次。#165 曾把整个导出放进一个读快照来让总数精确，这里有意不这样做。
- **错误。** `AuditCsvExportError<E>`：`NoColumns`（布局没有列，读库之前拒绝）、`Store(AuditLogStoreError)`、`Product(E)`（产品的 `load_batch` 失败）。`Display` 是固定文本，原因在 `source()`。

### Buffered writer

启用 `store` 后，用 store 显式创建 `Arc<AuditWriter>` 放到产品资源里。构造不创建 worker、
timer 或执行数据库操作。默认 queue capacity 为 4096，batch size 为 100，部分批次延迟
1 秒；默认 overflow 为额外一个有界 direct-write slot。

```rust
use std::sync::Arc;
use aster_forge_audit::{AuditLogStore, AuditWriter};

// The store is connected with the handles: the writer opens its own connection from them.
let audit = AuditLogStore::connect(&ready, db_handles.clone())?;
let writer = Arc::new(AuditWriter::new(audit.clone()));
// Register it in the runtime through `AuditComponent` (above).
```

产品完成 action/entity/detail 到 `AuditLogDraft` 的映射后，调用
`writer.record(draft).await` 并处理结果；writer 在接纳时生成这条记录的幂等 key（每次 `record` 都是一条新事件）：

- `Queued`：仅接收到内存，不代表持久化。mandatory 策略不能仅检查此结果。
- `DirectPersisted`：仅本次 overflow 记录已提交，不代表 queued batch 提交。
- 错误为 `AuditRecordError`（`Invalid { field, problem }` / `NotRunning` / `Full` / `DirectFailed(WriteFailure<AuditLogStoreError>)` / `DirectPending`）。它**不携带记录内容**：被拒绝的记录直接丢弃，`Debug` / `Display` 打日志不会泄露 action、实体名或 details。
- 队列已满、slot 空闲时，`record` 最多等这条记录的第一次写入 5 s（`aster_forge_runtime::DIRECT_WAIT`，不论它排在一次慢写入后面还是自己慢），然后返回 `DirectPending`；slot 被占用时立即返回 `Full`。没有哪条路径会让请求等得更久。
- `NotRunning` / `Full`：未接受记录（被拒绝的记录没有 key、不占容量）。`Full` 时操作要不要在没有审计的情况下继续，由产品决定；修复数据库要用到的操作（管理员登录、健康检查、改配置）不能依赖审计队列，否则系统会把自己锁在门外。不要改走另一条写入路径；确实要再记录一次的产品在调用前 clone `AuditLogDraft`（再次 `record` 是一条新事件、新 key）。
- `DirectFailed(failure)`：已接受的 direct record 第一次写入失败，仍保留在 writer，在后台重试，key 已随 `AuditRecord` 保留；不要为同一个事件再次 `record`（那是第二条事件、另一个 key）。`WriteFailureCause::Persistence` 保留原始的 `AuditLogStoreError`（任意变体，包括 `IdempotencyConflict`），只有它的 `Database` 变体里才有 `DbError`。
- `DirectPending`：已接受的 direct record 5 s 内第一次写入还没结束（数据库慢），还没有失败，所以不带 `WriteFailure`。和 `DirectFailed` 一样仍保留在 writer，在后台写完；之后的失败由 writer 自己记日志并重试。调用方被取消也一样，记录不会丢，也不会写两次。

需要自定义容量、延迟、拒绝 overflow 或有界观测事件时，使用
`AuditWriter::with_config(store, config, OverflowPolicy, events)`。
每个 writer 有独立的队列、worker、取消 token、状态和计数。batch capacity 包含在途记录，
direct slot 仅允许一个未确认记录，两条 lane 由同一 worker 公平调度。

每批一个事务，批次大小不超过一条语句能带的行数。任何写入失败都保留整批、退避重写，直到成功（#457；退避、减半、
60 s 时限、告警和 drain 见 `aster_forge_runtime` 的 Buffered Batch Writer），产品不需要调用任何方法：

- **可以无限重写**：每条记录带幂等 key，`COMMIT` 应答丢失后重写会找到已提交的行，不会写第二遍。保留期清理（upkeep）在重试之前删掉的行会按原来的时间重新写入，下次清理再删掉。极少见的例外：条目已存在派生的 key 下但应答丢失，而占用原 key 的行恰好在重试前被清理，这条会再按原来的 key 存一次。
- **key 被另一个条目占用**：存到派生的 key 下，计入 `snapshot().key_conflicts`，第一次以及之后至多每五分钟一条 ERROR。
- **不隔离记录**：表能不能存下记录在 admission 就校验过，所以写入被拒绝是数据库的状态。给审计表加会拒绝某些记录的触发器或约束，会让 batch lane 停到它被撤销为止。
- **故障切换**：writer 的连接仍连着已降级的只读服务器时，要等连接被替换（sqlx 默认最长 30 分钟）才会恢复，见 #467。
- **崩溃窗口**：队列在内存里，审计不在业务事务中。进程被杀会丢掉所有未写入的记录：平时是最近 `delayed_flush_after` 内的，数据库故障期间是故障开始以来的全部。不能丢的审计用 `create_in`。
- **内存**：队列只按条数限制。默认 4,096 条，每条都带最大的 `details`（64 KB）时约 270 MB。

**连接数**：PostgreSQL 和 MySQL 上，writer 每个进程自用一条连接，**在 `pool_size` 之外**，部署时要算进服务器的连接上限。
它用 `DbHandles::open_dedicated()` 按产品的连接方式打开，指标照常记录；第一次写入时才打开，所以服务器没有空闲连接时是记录被保留，不是启动失败。
每次写入的事务里，等锁超过 20 s 的语句自行失败；PostgreSQL 上执行超过 30 s 的语句也是，所以单条插入总要 30 s 以上时永远写不成功。
服务器一分钟没有应答时这次写入记为失败，但仍占着这条连接，下一次写入等它结束，不另开连接，也不占用产品池。五分钟仍没有应答就关掉重连：对端悄悄消失时只能这样恢复。
写入拿不到这条连接时（例如归还时的检查没有应答）也会关掉它重连。连续关闭时等待时间每次翻倍，最长一小时，因为活着但卡住的服务器（例如 `COMMIT` 在等一台已经下线的同步备库）可能留着被关掉的会话，卡一整天大约留下 27 个，服务器恢复后消失。SQLite 用 store 的连接；`DbHandles::single`（没有连接配置，只给测试用）也是，生产环境用 `DatabaseConfig::opener().open()` 再 `attach_reader()` 得到的 handles。

**MySQL `max_allowed_packet`**：至少要放得下最大的一行（约 72 KB），否则 `AuditLogStore::connect` 返回 `StoreNotReady`。

`snapshot()` 返回 `AuditWriterSnapshot`：`writer` 是通用快照（主告警信号 `oldest_pending_age`），另有 `truncated` 和 `key_conflicts`；所有拒绝计数由 `snapshot.refusals()` 一次返回 `AuditWriterRefusals { full, not_running, invalid, clock }`（把 `writer.refused` 的 `full`/`not_running` 与审计自己的 `invalid`/`clock` 合在一起，带 `any()` 和饱和求和的 `total()`）。停止时仍未写入的记录由产品核对：把 `unconfirmed()` 或恢复文件里的记录交给 `AuditLogStore::create_many`，已提交的条目会被找到；中途失败时之前的块已确认，错误里的 `unconfirmed` 是剩下要再写的。

`snapshot()` 里的计数器是累计值。健康检查需要“自上次检查以来增长了多少”时用增量 API（#914）：`checkpoint()` 返回一个 `AuditWriterCheckpoint`，每次检查调用 `snapshot_since(&mut checkpoint)` 返回 `AuditWriterDelta`。`refused`（`AuditWriterRefusals`，四个拒绝原因各自的自上次读取以来的增量，饱和相减）、`truncated`、`key_conflicts` 是自上次读取以来的增量，同时带当前 `state` 和两条 lane 当前的失败类别 `batch_failure` / `direct_failure`（`Option<WriteFailureClass>`，不是增量）。调用会把 checkpoint 推进到本次读数，所以连续增量之和等于累计变化，一次历史拒绝不会让健康检查一直停在 degraded；checkpoint 属于产生它的 writer，传给另一个 writer（writer 被重建）时按新 writer 至今的总数计增量并接管它。`snapshot()` 的累计语义不变。

**故障注入（feature `test-support`，只在 `[dev-dependencies]` 开，#913）**：`writer.faults()` 返回可 clone 的 `testing::AuditWriterFaults` 句柄，`arm(testing::AuditWriterFault::{Full, NotRunning, WriteFailure(class)})` 按需注入故障，`clear()` 恢复，`armed()` 查看当前故障。`Full` / `NotRunning` 在 `record` 的 admission 处（校验与时钟之后、入队之前，因此非法记录仍然是 `Invalid`，被拒绝的记录不计 `truncated`）返回对应的 `AuditRecordError`，并计入 `snapshot().writer.refused.full` / `.not_running`（与 buffered writer 自己的拒绝数相加，`snapshot_since` 的增量同样包含它们；注入的拒绝不发送 observer 事件）。`WriteFailure(NotCommitted | UnknownCommit)` 让每次写入尝试在到达数据库之前以该 class 失败（`reason` 为 `injected_fault`），已接受的记录留在 writer 里由后台重试，`batch_failure` / `direct_failure`（以及 overflow 记录的 `DirectFailed`）随之出现，不触碰 `aster_forge_audit_logs`。没有 arm 故障时 writer 和生产完全一致。测试支撑项只从 `testing` 模块导出（RFC 0004），不在 crate 根下。

`unconfirmed()` 返回 `AuditRecord`：原始请求加上 writer 接受它时 store 时钟的读数（`request()`、`created_at()`；没有公开构造函数，只有 writer 和 `recovered` 生成，调用方不再传时间。行的时间来自 store 配置的时钟，而时钟由产品在生成 `ForgeReady` 时传入，所以这只是让请求不带时间，不是防篡改保证），stop 后快照稳定；恢复文件同样记下这个时间。

手工生命周期调用使用 Tokio `Instant` deadline：

```rust
writer.start().await?; // 只允许一次；使用 component 时不要重复调用
writer.record(request).await?;
writer.flush(tokio::time::Instant::now() + Duration::from_secs(5)).await?;
let report = writer.stop(tokio::time::Instant::now() + Duration::from_secs(5)).await;
let remaining = report.snapshot.queued + report.snapshot.direct_pending;
```

stop 停止 admission，写入失败就每 250 ms 重写，直到全部写完或到 deadline，再取消并 join worker；数据库故障期间 stop 会用满整个 deadline。
超时时返回未确认记录数和原始错误，runtime phase 同时说明 worker 已 join、数据库可进入
后续关闭阶段。部分失败时继续 drain 另一条正常 lane；重复、并发 stop 安全。取消 direct
等待方或 flush future 不会丢弃已接受记录。取消 stop 等待方后仍需另一次 stop 完成 join。
产品应保留 writer 句柄，在失败退出前获取 `unconfirmed()` 并执行自己的恢复策略。

启用 `store` 后，可使用
`preserve_unconfirmed(writer, directory)` 将残留记录写入私有的
`audit-<uuid>.json`。文件包含 `version: 2`、队列/失败分类和完整记录（版本 2 起每条记录带
`idempotency_key`），并使用临时文件加 rename 原子发布；Forge 永远不会自动重放这些记录。核对是运维的事（重启之后文件是 writer 未确认记录唯一剩下的东西）：`recovered(path)` 读回文件，检查 `version` 为 2、`requires_database_reconciliation` 为真、每个 key 能解析、每个时间是三个后端都能存的 RFC 3339 时间，任何问题以 `AuditRecoveryError` 拒绝且不返回记录（`Display` 只写问题和记录序号，不含记录内容）；返回的 `AuditRecord` 交给 `create_many`，每行用 writer 当初接受它的时间写入，已提交且行还在的条目不会重复；保留期清理已删掉行的记录会被重新写入，下次清理再删掉。`recovered` 是运维核对的入口，不是产品写入自定义时间的接口：产品记审计仍走 `AuditWriter` 或 `_in` 方法，由 store 定时间。
进程在临时文件 sync 之后、rename 之前被杀会遗留 `0700` 目录里的 `0600` 文件 `.audit-<uuid>.tmp`：它是崩溃遗留（不是已发布的恢复文件），可直接删除；也可改名为 `audit-<uuid>.json` 交给 `recovered` 重放（写了一半的文件会被当作格式错误拒绝）。发布成功路径不会自动清扫这类 `.tmp`，因为同目录可能正有另一个发布者在写自己的临时文件。
`finish_audit(result, writer, directory, timeout)` 在返回前完成 stop 和保全，结果类型是 `Result<T, AuditFinishError<E>>`：服务自己的错误保留原类型（`Service(E)`，或作为 `Preserved` / `PreserveFailed` 的 `service` 字段和 source），残留记录的恢复路径和数量是字段（`Preserved { path, remaining, service }`），保全失败带 `io::Error` source（`PreserveFailed`），drain timeout 超出时钟范围是 `DrainTimeoutOutOfRange`；`Display` 是固定文本。目录路径必须不含符号链接，已有恢复目录须属于当前用户且权限为 `0700`；macOS 还拒绝扩展 ACL，其他非 Unix 平台保守返回 Unsupported。祖先目录由产品/OS 信任，不防御相同 UID 的恶意进程。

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
| `aster_forge_db::AuditLogDbStore::new(db)` | `AuditLogStore::connect(&ready, db_handles)`（`ready` 来自 `run_product_migrations` 或 `SchemaPreflight`） |
| `create_audit_log_row` / `create_audit_log_requests` / `create_audit_log_rows` 等自由函数 | `AuditLogStore` 的方法；事务内写入用 `create_in` / `create_many_in` |
| `AuditLogDbStore::create_many(Vec<ActiveModel>)`、`create_many_requests` | `create_many(Vec<AuditLogCreate>)` |
| `audit_log::Model`（查询结果） | `AuditLogEntry` |
| `aster_forge_db_migration` 的 `audit-log` feature 与 `audit_log_migrations()` | `aster_forge_audit` 的 `migrations` feature 与 `aster_forge_audit::migrations()` |
| 条目 `com.astercosm.forge.audit/m20261202_000103_audit_logs` | `com.astercosm.forge.audit/m20261204_000001_audit_logs`（#170 之后的条目都未发布，不做兼容） |
| `aster_forge_db_migration::legacy::{create_audit_logs_table, …, AUDIT_LOG_*}` | `aster_forge_audit::legacy::{…}`，内容不变 |
| `LegacyImport::audit_logs()` | `aster_forge_audit::legacy::import()` |
| `AuditWriter::new(DatabaseConnection)` | `AuditWriter::new(AuditLogStore)`，store 用 `AuditLogStore::connect(&ready, db_handles)` 连接（#606）；PostgreSQL、MySQL 上每个进程在 `pool_size` 之外多用一条连接（#457） |
| 返回 `aster_forge_db::DbError`（校验失败是 `non_retryable` 文本） | 返回 `AuditLogStoreError`：校验失败是 `InvalidEntry { field, problem }`，数据库失败是 `Database(DbError)`；writer 的 `flush`/`stop`/`snapshot` 和 `WriteFailure` 都改用它 |
| `AuditRecordError::Invalid(DbError)` | `AuditRecordError::Invalid { field, problem }` |
| `created_at` 超出 1000-01-01 到 9999-12-31（UTC）：MySQL 报数据库错误，PostgreSQL、SQLite 照存 | 返回 `InvalidEntry { field: CreatedAt, problem: OutOfRange }`，不写入 |
| 字符串里的 NUL 字符：PostgreSQL 报数据库错误，SQLite、MySQL 照存 | `action`、`entity_type` 含 NUL 返回 `InvalidEntry { field, problem: ContainsNul }`，不写入；其他文本里的 NUL 换成 U+FFFD 并标记（#457） |
| `create` / `create_in` 在没有 `RETURNING` 的后端（MySQL；SQLite 取决于 sea-orm 的 `sqlite-use-returning-for-3_35` 是否被 feature 合并打开）插入后再按 id 回读；行已提交而回读失败（锁超时、断连）时报可重试的 `Database(..)`，重试会写出第二行 | 一条 `INSERT`，不回读，返回值由请求和 insert 报告的 id 构造（#211） |
| `created_at` 的亚微秒部分：SQLite 原样存纳秒，MySQL 向下截断，PostgreSQL 驱动按距 2000-01-01 的微秒数向零截断（2000 年以前的时间因此进位） | 三个后端写入前统一向下截断到微秒 |
| `details` 不限长度（PostgreSQL、SQLite 接受任意长度；MySQL 超过 65,535 字节时报错或截断） | `details` 最多 65,535 字节，超出换成标记对象并标记条目（#457） |
| feature `db-writer` / `db-writer-native-tls` | `store`（不再选 TLS 后端） |
| feature `mail-outbox-dependency` 和按它补默认依赖的构造函数 | 每个构造函数显式传 `shutdown_dependencies`；原来的 `*_after` 变体改名为不带后缀的名字 |

### 迁移：幂等 key 归属（#1011）

| 旧形态 | 新接入方式 |
| --- | --- |
| `AuditWriter::record(AuditLogCreate)`，调用方为尽力而为的记录造 key，writer 冲突时按同一 key 重放/派生 | `AuditWriter::record(AuditLogDraft)`：writer 在接纳时调 `IdempotencyKey::mint()` 生成一次 key 并保留在 `AuditRecord` 里；再次 `record` 是另一条事件。`AuditLogCreate` 仍保留给 `create_in`/`create_many_in` 的原子写入和明确指定 key 的测试 |
| `LifecycleRecord<S> = fn(&S, ServerLifecycle) -> Option<AuditLogCreate>` | 返回 `Option<AuditLogDraft>`，无需自带 key（`AuditLogDraft::with_key` 用于原子路径） |
| 测试需要指定 key 时自己凑 `AuditRecord` | `testing::accepted_record(request, created_at)`（feature `test-support`）由 `AuditLogCreate` 构造带时间的 `AuditRecord`，时间截断到微秒，不可存返回 `TimestampProblem` |

`record` 调用点的两种形状（#1035）：

- **有意记一条新事件**（登录、下载等普通操作）：每个事件调一次 `record`；`DirectFailed` / `DirectPending` 后 writer 仍持有那条记录并会自己重试，**不要**再调 `record`，用 `unconfirmed()`（或 `flush`）观察 writer 保住了什么；未被接纳的拒绝（`Full`、`NotRunning`、`Invalid`）什么都没写，克隆 draft 后可以再记。
- **同一逻辑事件跨产品重试幂等**（或要与业务数据同事务提交）：第一次尝试前给事件一个稳定 key（`AuditLogDraft::with_key`），经 `create_in` / `create_many_in` 在产品事务里原子写入，或走以同一 key 重放的幂等入队；不要把 `record` 当重试入口。

### 迁移：幂等写入（#232）

| 旧形态 | 新接入方式 |
| --- | --- |
| `AuditLogCreate` 没有 key；insert 响应丢失后重试会写出第二条审计 | 必填 `idempotency_key: IdempotencyKey`，每个审计事件在第一次尝试前生成一次并在重试中复用，不要每次尝试重新生成，不要用 `legacy:` 前缀（`<action>:<request id>` 只在一个请求每个 action 至多一条时可用） |
| `AuditLogStore::create`（在 store 自己的连接上写单条） | 删除（#272）：尽力而为的审计走 `AuditWriter`，原子审计在产品事务里用 `create_in` |
| `create` / `create_in` 返回 `AuditLogEntry` | 返回 `AuditLogCreateOutcome`（`Created` / `AlreadyPresent`），用 `match` 或 `.into_entry()` |
| `create_many` / `create_many_in` 返回 `()` | 返回 `AuditLogBatchOutcome { entries }`；`create_many` 按绑定参数上限分块、每块一个事务，错误是 `AuditLogBatchError { error, unconfirmed }`；`create_many_in` 直接在产品事务里执行（不开 savepoint）、错误是 `AuditLogStoreError` |
| 新错误变体 | `AuditLogStoreError::IdempotencyConflict`：按产品 bug 处理（一个 key 用在两条审计上） |
| `AuditLogCursorSlice` | `aster_forge_api::CursorPage<AuditLogEntry, AuditLogCursor>`（`items`、`total`、`limit`、`next_cursor`） |
| `AuditLogEntry` | 新增 `idempotency_key` 字段 |
| 恢复文件 `version: 1` | `version: 2`，每条记录带 `idempotency_key` |

### 迁移：共享过滤条件与 CSV 导出（#143）

| 旧形态 | 新接入方式 |
| --- | --- |
| `AuditLogQuery { user_id, action, entity_type, entity_id, after, before, limit, cursor }` | `AuditLogQuery { filter: AuditLogFilter { user_id, action, entity_type, entity_id, after, before }, order: AuditLogOrder::default(), limit, cursor }`（`cursor` 按下一行改成 `AuditLogCursor`）；同一个 `AuditLogFilter` 也是 `export_csv` 的过滤条件 |
| `AuditLogQuery { filter, limit, cursor: Some((created_at, id)) }`，返回 `CursorSlice<AuditLogEntry>` | `AuditLogQuery { filter, order: AuditLogOrder::default(), limit, cursor: Some(&AuditLogCursor { direction: SortOrder::Desc, value: AuditLogSortValue::CreatedAt(created_at), id }) }`，返回 `CursorPage<AuditLogEntry, AuditLogCursor>`（`items`、`total`、`limit`、`next_cursor`），错误是 `AuditLogQueryError` |
| Drive 的 offset 分页 `find_with_filters` | 改成游标分页：`AdminAuditLogSortBy` 一一映射到 `AuditLogSortKey`，`order: AuditLogOrder { key, direction }`，翻页用 `next_cursor` |
| Drive 的 `find_action_page_in_range(start, end, after, limit)` | `find_created_between(start, end, last.as_ref(), limit)`，`last` 是上一页的最后一条 `AuditLogEntry`，空页结束；batch_delete 的 details 从 `entry.details` 读 |
| 产品自己的 CSV 导出（Drive `services/ops/audit/export.rs` 的分页、快照、`csv` crate 和 `neutralize_csv_formula`） | `AuditLogStore::export_csv`，产品列实现 `AuditCsvProductColumns`；其他 CSV（例如 Drive 的 workspace activity 导出）直接用 `aster_forge_utils::csv::write_record` |

## 产品边界

产品侧通常保留：

- typed `AuditAction` 和 `AuditEntityType`。
- `should_record(action)` 和 runtime config 映射。
- detail struct、serde schema 和脱敏规则。
- admin API 的查询、权限、分页和展示模型；CSV 导出的路由、权限、行数上限、文件名、列选择、表头文案和产品列。
- 哪些 action 归入登录活跃、Yggdrasil API 调用或管理操作。
- 多租户 / namespace 隔离：`AuditLogFilter` 只按 `user_id`、`action`、`entity_type`、`entity_id` 和 `created_at` 过滤，其中 `action`、`entity_type` 均为单值精确匹配；审计表没有 namespace/tenant 列。列表与 CSV 导出一次只接受一个 `AuditLogFilter`，因此把租户编进 `action` / `entity_type` 的产品无法用一次查询或一次导出取得该租户跨多个 action/entity_type 的完整记录；`count_created_between` 只接收时间范围；`count_created_between_with_actions` 与 `count_distinct_users_created_between_with_actions` 支持多个 `action`，但不支持 `entity_type` 列表，也不能与租户范围组合。共享内核当前不提供租户范围原语，产品不能绕过 `AuditLogStore` 直接查 Forge 表；需要按租户完整列表、导出或统计时，须由共享内核增加租户范围过滤与列（见跟踪 issue #952）。

Forge 侧承接：

- shutdown component 名称、依赖和 phase。
- `server_shutdown` hook 与 manager flush 的顺序。
- 调用方持有的 `AuditWriter`、显式生命周期、默认 buffering policy 和分类失败恢复边界。
- `aster_forge_audit_logs` 表：entity、`AuditLogStore`、迁移条目、旧表导入。
- 任意排序的 cursor 列表、按创建时间的范围扫描、count、distinct user count、delete 和写入。
- 审计日志的 CSV 导出：过滤、排序、快照边界和分页，单元格编码，Forge 列的值格式。

测试覆盖：表由本 crate 的迁移经 `run_product_migrations` 建出（不用 `create_table_from_entity`），在 SQLite、PostgreSQL、MySQL 上验证启动契约（extend 后可 connect、未 extend 时缺表、删列后缺列、重复 extend、未知历史）、schema 与 entity 一致、facade 往返和各操作的边界、按保留期删除（读数减保留期正好落在的行保留、往回超过 epoch 的保留期什么都不删、不可存的读数返回 `Clock`）、`create_in` 的返回值等于重新读取的行（含 1970、2000 年前和范围两端的亚微秒时间）、幂等写入（同一请求两次只有一行且重建的 `created_at` 不影响、逐字段的不同内容冲突且不写入、大小写不同的 key 各自成行、在 insert 之后被取消的原子创建（暂停点 `audit_log_create.after_insert`）随事务回滚、重试只写一行、更早快照里的事务内重试、八个并发创建只有一个 `Created`、批次重试不新增行、部分重叠只补缺的条目、批内重复 key、冲突批次整批回滚（在借来的 `TransactionRef` 产品事务里由产品回滚，批内重复 key 不写入）、并发批次各条只存一次、超过所有后端绑定参数上限的 6,000 条批次在 store 连接上分块写入、在产品事务里写入且重放不新增、中途失败的块之前的块保持已提交且 `unconfirmed` 正好是剩下的请求）、有序分页（七个排序 key 两个方向、每页 7 行跨越并列值和末尾 `NULL` 的翻页、过滤与排序组合、产品按字段重建的游标、换了排序的游标被拒绝）、范围扫描（`start` 处的行包含、`end` 处的行不包含、并列时间戳之间翻页、空区间、`limit` 限制在 `1..=1000`）、旧表导入（派生的 `legacy:<id>` key 和摘要、key 已被产品行占用时拒绝且旧表不加列）、CSV 导出（0、1、500、501 和超过两页的行数下每页至多 500 行并逐页交给产品、与列表相同的过滤结果、七个排序 key 两个方向跨页的顺序、快照之后提交的行不导出且导出中删除的行被跳过、上界和总数来自同一个快照（暂停点 `audit_log_export.after_max_id`）、PostgreSQL / MySQL 上晚提交的较小 id 会被导出、产品列与 Forge 列交错并同样中和、产品失败的传播、BOM、空结果只有表头、只记计数的 DEBUG 日志）；writer 侧覆盖用 key 重新写入的记录只存一次、配置的批次超过一条语句的上限时被截到上限、key 被占用的条目存到派生 key、数据库拒绝写入后自动恢复、自用连接（指标、拒绝连接、超时的写入与重试重叠时各条只存一次）、构造无后台工作、startup 边界、threshold/delayed/manual flush、overflow 和在途容量、批次原子失败、原始错误、取消、drain timeout、并发 producer/stop、observer 隔离及数据库关闭顺序。

运行 `cargo test -p aster_forge_audit`、`cargo test -p aster_forge_audit --features migrations`（SQLite）、
`cargo test -p aster_forge_audit --all-features`（含 Docker PostgreSQL / MySQL 测试与 doctest）、
`cargo test -p aster_forge_runtime --all-features` 和相关 crates 的 Clippy。这个边界避免 Drive、Yggdrasil 和后续 Aster 服务在表结构、shutdown 顺序、批量写入和索引名上继续分叉，同时不把业务审计语义塞进共享 crate。

## 入队前字段校验

`AuditWriter::record` 把 `AuditLogDraft` 转成带新 key 的 `AuditLogCreate` 并复用 `AuditLogCreate::validate()`，在队列和 direct-overflow admission 前拒绝确定性非法字段，返回 `AuditRecordError::Invalid { field, problem }`，记录被丢弃。非法记录不占容量、不触发数据库 I/O，也不阻塞后续正常审计。调用方穷尽匹配必须处理新变体。真正的数据库失败仍按原语义保留记录，永久失败和未知提交不会自动重放。
