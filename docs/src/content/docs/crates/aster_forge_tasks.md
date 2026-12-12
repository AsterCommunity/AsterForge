---
title: "aster_forge_tasks"
---

> API 参考：[docs.rs/aster_forge_tasks](https://docs.rs/aster_forge_tasks)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_tasks` 是 Forge 里边界最重的 crate。它拥有后台任务的共享机械部分：step 状态、payload/result 序列化、retry 分类、任务 spec adapter、registry 宏、runtime worker、lease guard、heartbeat、lane claiming、dispatch stats、drain loop 和任务临时目录。

它故意不拥有产品数据库实体、SeaORM repository、task kind enum、业务 task payload/result、runtime config、metrics label 或具体任务实现。

## 适用场景

- 产品已有后台任务表，想复用 lease/heartbeat/dispatch 生命周期。
- 产品想用 typed task spec，避免 payload/result 手写 JSON 分散在多个 service。
- 产品需要按 lane 限制并发。
- 产品需要统一 shutdown、periodic task、dispatch backoff。
- 产品需要 task step 进度状态。
- 产品需要计划任务或入队请求的 dedupe key，避免多实例 leader 切换窗口重复创建任务。
- 请求路径按需触发后台生成（缩略图、预览），需要“同一目标最多一个活动任务”的幂等入队。
- 产品需要持久化的 scheduled task catalog，由数据库行协调“哪个进程跑这一次触发”。

不适合放在这里的内容：

- `BackgroundTaskKind` 的业务枚举。
- 某个 task 的业务 payload/result。
- 任务 repository 的 SQL。
- 管理端 task API。
- 任务审计。

## Cargo feature

```toml
[dependencies]
aster_forge_tasks = { git = "https://github.com/AsterCommunity/AsterForge" }
```

可选 feature：

- `openapi`：给 step/status 等类型派生 OpenAPI schema。
- `runtime`：启用 `TaskConsumer`、`BackgroundTasks` 和 periodic task。
- `runtime-component`：启用 `BackgroundTaskComponent`（后台任务组和 `TaskConsumer` 作为一个 runtime component，#604、#607），并自动启用 `runtime`。
- `store`：`aster_forge_scheduled_tasks`、`aster_forge_tasks` 和 `aster_forge_task_lanes` 表（RFC 0001，这个 crate 拥有）：`ScheduledTaskDbStore` 与 `TaskStore`（都是 `ForgeStore`）、`ScheduledTaskStoreError`、`TaskStoreError`、`DOMAIN`，以及跑在它和 runtime lease 表上的 leased scheduled runtime（`LeasedScheduledRuntimeConfig`），自动启用 `runtime` 和 `aster_forge_runtime/store`。只读写表、不跑 migration 的运行时只开这个。
- `migrations`：表的 Forge migration 集合 `migrations()` 和旧表导入 `legacy`（冻结的 `scheduled_tasks` builder 与 `legacy::import(renames)`；产品 `background_tasks` 表的 `legacy::import_tasks`，#695），自动启用 `store`。只开 `store` 时依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`。
- `store` 和 `migrations` 都不选数据库 TLS 后端：产品在 `aster_forge_db` 上选一次。
- `test-support`（隐含 `store`，仅测试用，只在 `[dev-dependencies]` 里开；`database-container-tests` 隐含它）：`ScheduledTaskDbStore::find(&key)` 返回 `ScheduledTaskSnapshot`（`display_name`、`next_run_at`、行上持有的 `claim`（与 claim 返回的 `ScheduledTaskClaim` 相同，续期后 `claim_expires_at` 前移；完成或释放后为 `None`）、`last_claimed_at`、`last_finished_at`），产品测试据此观察运行时是否执行了任务，不必用 SQL 读表；`TaskWakeup::observe()` 返回 `WakeObserver`，产品测试据此断言自己的代码唤醒了消费者（见下文 ensure_active_task）。它同时启用 `aster_forge_db/test-support`，release profile 构建会被其 build script 拒绝。

## 模块地图

源码按三个领域分组；模块都是私有的，下面的 API 都从 crate 根导出（`aster_forge_tasks::X`）。

持久任务队列（`queue/`，产品自己的任务表）：

- `queue::consumer`：`TaskConsumer`、`TaskConsumerConfig`、`TaskRuntimeStatus`；runner 本身是 crate 私有的，由 `BackgroundTaskComponent::consumer` 运行（`runtime` feature）。
- `queue::dispatch`：原子 lane claim 契约、dispatch stats；测试用的按轮 drain（`test-support`）。
- `queue::ensure`：`ensure_active_task(...)`、`TaskLifecycleState`、`LifecycleTaskRecord`、`TaskEnqueueOutcome`、`EnsuredTask`。
- `queue::lifecycle`：任务生命周期状态机 `TaskState::next`（#695），见下文「Forge 拥有的任务表」。
- `queue::store`：`aster_forge_tasks` / `aster_forge_task_lanes` 表和 `TaskStore`（feature `store`，#695）。
- `queue::execution`：claimed task 的完整执行生命周期。
- `queue::heartbeat`：`TaskHeartbeatStore`、`spawn_task_heartbeat_with_interval`。
- `queue::lease`：`TaskLease`、`TaskLeaseGuard`、`TaskExecutionContext`。
- `queue::registry`：`TaskRecord` 和 `task_registry!`。
- `queue::retry`：`TaskRetryClass` 和默认 retry delay。
- `queue::spec`：typed task spec、payload/result codec、erased adapter。
- `queue::steps`：task step 状态。

定时运行时任务（`scheduled/`，`aster_forge_scheduled_tasks` 目录表）：

- `scheduled::dedupe`：`scheduled_task_dedupe_key(...)`，返回共享的 `aster_forge_utils::idempotency_key::IdempotencyKey`。
- `scheduled::metadata`：`RuntimeTaskDefinition`、`RegisteredRuntimeTaskKind`、`RuntimeTaskName<K>` 和 `runtime_task_registry!`。
- `scheduled::schedule`：`LeasedScheduledRuntimeConfig`、`ScheduledRuntimeTaskGroup`（feature `store`）。scheduled task 的存储 trait 是 crate 私有的（#640）：唯一的实现是 `ScheduledTaskDbStore`，它的 ensure / claim / renew / release / complete 都是自己的方法。
- `scheduled::key`：`ScheduledTaskKey`、`ScheduledTaskName`。
- `scheduled::store`：见下文「Scheduled task 表」（feature `store`）。

领域的 migration 集合（`migrations`，feature `migrations`）在 crate 根：三个表的冻结 entry 和旧表导入 `legacy`。

进程里跑任务的部分（`runtime/`）：

- `runtime::loops`：`run_periodic_task`、`BackgroundTasks`。需要 `runtime` feature。
- `runtime::component`：`BackgroundTaskComponent`（`runtime-component` feature）。
- `runtime::wakeup`：`TaskWakeup`（`runtime` feature）。
- `runtime::temp`：任务临时目录布局和准备/清理：`task_temp_dir(temp_root, task_id)`（`<temp_root>/tasks/<task_id>`）、
  `task_token_temp_dir(temp_root, lease)`（再加 `/<processing_token>`）、`prepare_task_temp_dir(temp_root, lease)`
  （只在创建目录失败时返回 `TaskCoreError::Io`）、`cleanup_task_temp_dir_for_lease(temp_root, lease)`、
  `cleanup_task_temp_dir_for_task(temp_root, task_id)`（两个清理都是 best-effort，不返回错误：目录不存在不算错，
  其他失败记 WARN，留给下次清理；#640 去掉了从不出错的 `Result` 和遗留的 `_in_root` 后缀）。布局只在这里定义；
  通用的 best-effort 清理（`cleanup_temp_dir`、`cleanup_runtime_temp_root`）直接用 `aster_forge_utils::fs`，
  本 crate 不再转发（#183）。

## Forge 拥有的任务表（#695）

队列表从产品搬进 Forge：`aster_forge_tasks`（每个任务一行）和 `aster_forge_task_lanes`（每个 lane 一行，claim 锁它来串行化集群配额），entry 为 `com.astercosm.forge.tasks/m20261211_000001_tasks`、`m20261211_000002_task_lanes`。这一步（PR 1）只加表、状态机、`TaskStore` 和旧表导入；产品侧的 `TaskKind` / `TaskHandler` / `TaskQueue` 在下一步（PR 2）接上，接上之前现有的产品 trait 不变。

### 生命周期状态机

`TaskState { phase: TaskPhase, token: ProcessingToken, attempts }` 是一个任务被转移读取的全部存储维度；`TaskPhase` 让「只有 `Processing`/`Canceling` 有 lease、只有结束态有完成时间」不可表示为别的组合。唯一的转移函数是纯函数 `TaskState::next(&TaskEvent, now) -> TaskTransition`（`Applied { state, effects }`、`Purged`、`Refused(TaskRefusal)`）。

| Event | From → To | Refused |
| --- | --- | --- |
| `Claim { lease_ttl }` | `Pending`/`Retry` 到期 → `Processing`，token + 1；lease 已结束的 `Processing`/`Canceling` → 同一 phase，token + 1（不计 attempt） | `NotDue`、`Leased`、`Finished`、`TokenExhausted` |
| `Heartbeat`、`Progress` | `Processing` → `Processing`，续 lease | `Canceling` 时 `CancellationRequested`；否则 `Stale` / `Finished` |
| `Succeed` | `Processing` → `Succeeded` | 同 `Heartbeat` |
| `Fail { class, max_attempts, retry_delay }` | `Processing` → `Retry`（`Auto` 且 attempts + 1 < max），否则 `Failed`；attempts + 1 | 同 `Heartbeat` |
| `Release` | `Processing` → `Retry` 立即到期，不计 attempt | 同 `Heartbeat`（release 不会抹掉取消请求） |
| `AcknowledgeCancel` | `Canceling` → `Canceled` | `Processing` 时 `NotRequested`；否则 `Stale` / `Finished` |
| `RequestCancel` | `Pending`/`Retry` → `Canceled`；`Processing` → `Canceling` | `AlreadyRequested`、`Finished` |
| `ManualRetry` | `Failed`（`Manual`）→ `Pending`，attempts 归零 | `NotRetryable`、`NotFailed` |
| `Purge { finished_before }` | 在边界前结束的任务 → 删除 | `Retained` |

不变量（`queue/lifecycle/tests.rs` 对每个 phase × event 以及从排队任务出发深度 8 的每条序列检查）：过期 token 不改任何东西；结束态只接受 `ManualRetry` 和 `Purge`；`Canceling` 只接受确认和 reclaim，取消请求不会丢；lease 存在当且仅当 `Processing`/`Canceling`；只有 `Claim` 改 token 且恰好 + 1；attempts 只由 `Fail` 增加、只由 `ManualRetry` 归零；`Retry` 只来自自动类且未用完预算；每个 `outcome: Some(_)` 都落在结束态。

### 执行器与存储

`TaskStore`（feature `store`）用 `TaskStore::connect(&ready, instance)` 从 `ForgeReady` 构造（`instance` 是进程的 `RuntimeId`，claim 写进 `claimed_by` 给运维看）。表的文本列都用 #713 的尺寸档 helper：JSON 列和失败消息是 `ddl::large_text`（MySQL 上 `mediumtext`），名字、状态文本、错误码是 `ddl::short_text`。`MySQL` 上 store 要求 `max_allowed_packet` 至少 16 MiB（一次写入最多带三个 4 MiB 的 JSON 值，服务器默认 64 MiB）。唯一的写入路径是执行器：锁任务行（`one_for_update`）→ 锁后读时钟（D1）→ `next` → 按 id 一条 `UPDATE` 写回（purge 是一条 `DELETE`），不回读（#211）。按 id 施加的变更里没有 `Claim`：只有 lane 的 claim 在 lane 锁和配额之内构造 `Claim`，crate 外也调不到执行器（`TaskStore` 文档里有 `compile_fail` 示例）。

每次转移在同一条语句里写本次运行的列：成功写最终进度、steps、saved state 和结果，并清掉之前尝试留下的 `error_code` / `last_error`；失败写 steps（当前 step 标为失败）、错误码和消息（消息按字节截到 65,535，在字符边界截断），清掉进度文本；release 和确认取消清掉进度文本；所有结束 lease 的转移都清掉 `processing_started_at` 和 `last_heartbeat_at`（`claimed_by` 留给运维）；运维重试从头开始一次运行：`progress_current`、`started_at`、进度文本、结果和错误都清空，kind 有 steps 时写回初始 steps。

claim 先锁 lane 行，锁后读时钟，统计该 lane 各 kind 仍持有有效 lease 的任务作为集群配额占用，再按 `(next_run_at, id)` 的 keyset 分页只读候选的 id（翻页在 SQL 里比较上一行的 key 和 id，不解码任何时间、不绑定 id 列表），逐个 `SKIP LOCKED` 加锁、单独解码这一行，再走 `Claim`（claim 和 purge 共用同一个候选遍历）；整个 claim 事务遇到死锁或序列化失败会重跑。lane 行不存在时 claim 不在自己的事务里插入它（`MySQL` 在 `REPEATABLE READ` 下对不存在的键加锁读会拿 gap lock，两个实例的第一次 claim 在同一事务里插入会互相死锁），而是结束事务、用一个独立的短事务确保 lane 行（`ensure_lane`，consumer 启动时也调用），再重跑 claim；空闲轮询只有一次加锁读，不写任何东西。被别的事务持有的行和 lifecycle 拒绝的行跳过且不占名额（每次 claim 或 purge 逐行检查，最多跳过 256 行）。加锁后解码失败的行被**隔离**（quarantine）：在同一事务里只按 id 写它自己的 `quarantined_at` 列（这条 `UPDATE` 不需要别的列能解码），之后 claim 和 purge 的候选都排除它（加锁读时再确认一次标记），所以坏行只花一次加锁和一次写入，不占跳过名额；每次 claim 或 purge 最多隔离 1024 行。对坏行的正确处理只靠隔离，候选查询没有任何"能否解码"的 SQL 条件。解码失败包括：lifecycle 不认识的值（未知 status、attempt 数不在 `0..=i32::MAX`、未知的重试决定、终态行没有 `finished_at`、排队或持有中的行 token 已是 `i64::MAX`、lease 晚于 `updated_at` 加最长 lease），以及驱动读不出来的值（SQLite 上超过 `i32::MAX` 的 int、`'2024-01-01'` 这类时间文本、BLOB 或非 UTF-8 文本、整数列里的 REAL，非严格 `sql_mode` 下写入的 MySQL 零日期，PostgreSQL 的 `infinity` 和超出 chrono 范围的年份），后者由 `aster_forge_db::is_row_decode_failure` 和连接/语句错误区分开。集群配额只统计没被隔离、lease 未过期且不晚于"现在加最长 lease"的任务；lease 更远的行会成为候选、解码失败后被隔离，不会永久占着名额。执行器（`apply`、`apply_in`）和 fence（`fence_in`）遇到这样的行只返回 `CorruptRow`，什么都不写，由下一次遇到它的 claim 或 purge 隔离。规则是：claim 或 purge 遇到一个未标记、解码失败的行就隔离它；标记一直保留到 purge 的重查能解码它为止；修好后又坏掉的行会再次被隔离。purge 在它的事务提交之后对账：先重新解码这个 namespace 最多 256 个被隔离的行（按 id 分批轮转，到末尾回到开头），能解码的清掉标记，运维原地修好的行在下一次 purge（被隔离的行多于一批时是之后几次）后就能被 claim，不用重启；再统计这个 namespace 被隔离的行数（`(namespace, quarantined_at)` 索引）。WARN 只有一条路径：claim 或 purge 隔离了行时记一条（带行数），purge 的统计只对本进程还没报过的行（例如重启前隔离的）记 WARN，降到 0 时记 INFO，各 namespace 互不影响；重查或统计失败只记 WARN，purge 照常返回删除数。**每个 namespace 都要定期跑 purge**，不管保留期多长，否则修好的行不会被放回（PR 2 的队列句柄负责）。已接受的限制：claim 和 purge 都碰不到的坏行（终态但没有 `finished_at`、`next_run_at` 在极远的将来、未知 status）不会被隔离或计数，只在列表的 `undecodable` 里可见。`find` 对坏行返回 `CorruptRow`；列表一条语句读一页，读不出的行进 `undecodable`，不会整页失败；一页最多 `TASK_LIST_LIMIT_CEILING`（1000）条，这只是防溢出的上限，产品用自己更小的 limit（Drive 的 `task_list_max_limit` 设置，范围 1..=1000；Ygg 的 100）。

产品事务里的 fence（`fence_in`）在锁住的任务行上检查 token、`Processing` 和锁后时钟下 lease 未结束；行锁让其他 claim、结果和取消都等到产品事务结束，所以产品写入只在 worker 仍持有任务时提交。

锁顺序：lane 行先于任务行，任务行先于产品事务里碰的产品行。

`TaskStoreError`：`InvalidEntry { field: TaskField, problem: TaskFieldProblem }`（空的 display name；空或超过 191 字符的 dedupe key / target / subject；payload、输出、saved state 或 steps 超过 4 MiB 时为 `TooLarge`，在任何语句之前拒绝；名字、状态文本、错误码和失败消息经 `aster_forge_utils::text::FreeText` 按列截断、NUL 换成 U+FFFD，不拒绝）、`Clock`、`AfterInsert`（行已写入但打时间戳失败，回滚）、`CorruptRow { id, column }`（`column` 为 `None` 时是驱动读不出的值）、`Database`。

### 旧表导入

`legacy::import_tasks(manager, &LegacyTaskTable { table: "background_tasks", namespace, subject })` 在产品 migration 里调用（排在 Forge migration 之后）：一个事务里 `INSERT ... SELECT` 复制所有不在 Forge 表里的任务，保留 id、token、status、attempts、steps、`runtime_json`（→ `state_json`）、结果和时间；`failed` 行的 `failure_can_retry` 变成 `manual` / `never`；只有 `processing`/`canceling` 保留 lease（没有 lease 的立刻可被 reclaim）；结束态缺完成时间时用 `updated_at`；`target` 留空（升级后第一次 ensure 可能多排一个任务）；`subject` 取 `SubjectColumn` 列表里第一个非 `NULL` 的列加前缀（Drive：`team:` 优先于 `user:`；Ygg：`user:`）。定时任务的运行历史（kind `system_runtime`）不导入。核对插入行数，不符就回滚；`PostgreSQL` 上序列推进到最大 id 之后。旧表保留，由产品自己的 migration 把 `creator_user_id` 等归属列复制进它的侧表、把外键改指 `aster_forge_tasks.id`（`ON DELETE CASCADE`）之后再删。某个旧任务的 id 已被另一个 namespace 的任务占用时，在写入任何东西之前以 `LegacyImportError::Conflicts`（key `id`）拒绝。`PostgreSQL` 的序列只会前进：`GREATEST(最大 id + 1, nextval)`，重跑不会把序列拨回到已经发出去的 id。可重复执行：重跑全部计为 `already_present`，旧表删掉后为 `NoLegacyTable`。

## 产品侧最小模型

产品仓库通常需要保留：

- task 数据库实体。
- task kind enum。
- lane enum 和 lane 配置。
- payload/result enum。
- repository 函数。
- metrics labels。
- 管理 API。

然后为 Forge 实现 trait：

- `TaskRecord<Kind>`
- `ClaimableTaskRecord<Kind>`
- `ExecutableTaskRecord<Kind>`
- `TaskClaimStore<Task, Kind, Lane>`
- `TaskHeartbeatStore`
- `ClaimedTaskExecutionStore<Task, Kind>`

## 注册 task spec

推荐用 `task_registry!` 生成 registry：

```rust
aster_forge_tasks::task_registry! {
    pub(super) mod registered {
        state: crate::runtime::AppState;
        task: crate::entities::background_task::Model;
        config: crate::config::RuntimeConfig;
        context: aster_forge_tasks::TaskExecutionContext;
        error: crate::errors::AsterError;
        kind: crate::types::BackgroundTaskKind;
        lane: crate::services::task_service::dispatch::TaskLane;
        payload: crate::services::task_service::types::TaskPayload;
        result: crate::services::task_service::types::TaskResult;
        specs {
            SYSTEM_RUNTIME: super::SystemRuntimeTask => crate::types::BackgroundTaskKind::SystemRuntime,
        }
        lanes {
            crate::services::task_service::dispatch::TaskLane::Fallback => [
                crate::types::BackgroundTaskKind::SystemRuntime,
            ],
        }
    }
}
```

宏只注册映射关系，不替产品定义业务类型。

AsterDrive 已直接使用 Forge typed spec、payload/result codec、erased adapter 和
`task_registry!`。Drive 只保留 `StoredTaskPayload`/`StoredTaskResult` 包装、业务 envelope
以及 presentation 组装，不再维护本地 adapter 或 kind/lane 双份 match。

## 注册 runtime task 元数据

如果产品有一组系统运行时任务，通常会同时维护：

- 存在 payload 里的 wire value；
- 管理端展示名；
- 前端/i18n presentation code；
- 从历史 wire value 解析回 enum 的逻辑。

这类逻辑在 Drive 和 Yggdrasil 都会重复，但任务列表本身是产品语义，所以 Forge 只提供元数据注册宏：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SystemRuntimeTaskKind {
    SystemHealthCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskPresentationCode {
    RuntimeTaskSystemHealthCheck,
}

aster_forge_tasks::runtime_task_registry! {
    mod registered_runtime_tasks {
        kind: SystemRuntimeTaskKind;
        presentation: TaskPresentationCode;
        tasks {
            SystemRuntimeTaskKind::SystemHealthCheck => {
                wire: "system-health-check",
                display: "System health check",
                presentation: TaskPresentationCode::RuntimeTaskSystemHealthCheck,
            },
        }
    }
}

assert_eq!(
    registered_runtime_tasks::wire_value(SystemRuntimeTaskKind::SystemHealthCheck).as_str(),
    "system-health-check"
);
assert_eq!(
    registered_runtime_tasks::from_wire_value("system-health-check"),
    Some(SystemRuntimeTaskKind::SystemHealthCheck)
);
```

宏会生成一致的 lookup 函数，并在测试里检查 wire value、display name、presentation code 和反向解析是否一致。每个 wire value 都在一个 `static` 里构造成 `ScheduledTaskName`，所以不合法的 wire value（例如含 `:`、大写字母或超过 62 字节）在编译期失败，即使没有代码调用 `wire_value`；任何 kind 都能直接作为 scheduled task 的名字，不需要运行时校验。产品仍然自己决定：

- runtime task enum 有哪些 variant；
- 哪些任务被实际调度；
- task payload/result 的 schema；
- task presentation code 的 i18n 含义；
- runtime task 记录写入数据库的策略。

如果 runtime task payload 需要保存“已知任务或历史任务字符串”，可以让产品 enum 实现
`RegisteredRuntimeTaskKind`，然后直接使用 `RuntimeTaskName<SystemRuntimeTaskKind>`：

```rust
impl aster_forge_tasks::RegisteredRuntimeTaskKind for SystemRuntimeTaskKind {
    fn wire_value(self) -> &'static aster_forge_tasks::ScheduledTaskName {
        registered_runtime_tasks::wire_value(self)
    }

    fn display_name(self) -> &'static str {
        registered_runtime_tasks::display_name(self)
    }

    fn from_wire_value(value: &str) -> Option<Self> {
        registered_runtime_tasks::from_wire_value(value)
    }
}

type RuntimeTaskName = aster_forge_tasks::RuntimeTaskName<SystemRuntimeTaskKind>;

let known = RuntimeTaskName::from(SystemRuntimeTaskKind::SystemHealthCheck);
let legacy = RuntimeTaskName::from("removed-maintenance-task");

assert_eq!(known.as_str(), "system-health-check");
assert_eq!(known.known(), Some(SystemRuntimeTaskKind::SystemHealthCheck));
assert_eq!(legacy.known(), None);
assert_eq!(legacy.display_name(), "removed maintenance task");
```

这样产品侧不需要重复写 serde、display、legacy fallback，但仍然保留自己的 task enum 和
payload/result schema。数据库里已有的旧 wire value 也可以继续反序列化并原样保存。

## Claimed task execution

如果产品已有“先 claim，再执行，再 mark succeeded/retry/failed”的流程，`TaskConsumer::execute` 里接：

- `process_claimed_task`
- `ClaimedTaskExecutionStore`
- `ClaimedTaskExecutionConfig`

（`run_claimed_task_batch_with_store` 跑一整批，只在 `test-support` 下给产品测试用。）

这样可以把 heartbeat、lease lost、shutdown release、retry/permanent failure、failed step 标记这些共享逻辑交给 Forge。

产品 store 负责：

- 调业务 processor。
- 根据产品错误判断 lease lost / timeout / shutdown。
- 写数据库状态。
- 记录 metrics。
- 唤醒 dispatcher。

### 时钟（#273、#404）

Forge 不直接读系统时钟，也不直接读 `TimeSource`（共享 clippy 契约禁止）。原则是**store 自己管自己的时间**：产品实现的
trait 从 Forge 那里只拿到时长，从不拿到读数；实现在自己的锁之后用自己的 `aster_forge_db::clock::Clock` 读（产品启动时建的
那一个句柄，也是生成 `ForgeReady` 时传入的那一个）。Forge 读时间的地方只剩 runtime runner 对任务体开始/结束时间的测量。

| 入口 | Forge 给什么 | 谁读时钟、读来做什么 |
| --- | --- | --- |
| `claim_due_for_lane(store, lane, slots, lease_ttl, task_lane)` → `TaskClaimRequest { lane, max_claim, lease_ttl }` | `LeaseTtl` | claim store 在锁住额度行之后 `clock.now(&quota)`，由这一个读数推出到期行（`<= now`）、可回收行（`lease_ttl.stale_before(now)`）和新 lease 的到期时间（`lease_ttl.expires_at(now)`） |
| `TaskHeartbeatStore::touch_task_heartbeat(lease, lease_ttl)`；`spawn_task_heartbeat_with_interval(.., lease_ttl)` | `LeaseTtl` | heartbeat store：一条带围栏的 `UPDATE`，`now_unlocked(WaitBound::RowLocksOf(..))`，写 heartbeat 时间和 `lease_ttl.expires_at(now)`；读数因等待变旧只会让 lease 变短 |
| `TaskRetryUpdate { retry_delay, .. }` | 重试延迟 | `mark_task_retry`：一次读数决定 `retry.retry_at(now)`、`updated_at` 和失败步骤的时间 |
| `TaskPermanentFailure`（不带时间） | 无 | `mark_task_failed`：一次读数决定 `finished_at`、`updated_at`、保留期 `expires_at` 和失败步骤的时间 |
| `ClaimedTaskExecutionConfig::new(heartbeat_interval, lease_ttl, retry_delay_secs)` | 无时钟 | 内存续约超时由 `lease_ttl.renewal_timeout(heartbeat_interval)` 推出；心跳间隔为零、超过半个 lease，或不短于这个超时（第一次心跳在一个间隔之后，会让健康的任务超时）时返回 `TaskCoreError::HeartbeatTooSlow`：心跳至多每半个 lease 一次 |
| `PeriodicTask.clock: Clock` | Forge 自己读 | 任务体的开始/结束时间（`now_unlocked(WaitBound::NoLock)`，交给 record hook）；读数不可存时跳过记录，按边沿记日志（第一次 WARN，持续 DEBUG，恢复 INFO）。scheduled task 缺开始时间只跳过记录，仍用结束时间完成这次 firing |
| `ScheduledTaskDbStore` 的时钟（`ForgeReady` 带来的那个） | Forge 自己读 | scheduled task 任务体的开始/结束时间，与 store 自己的时间同源；completion 的 `finished_at`（存为 `last_finished_at`），`next_run_at` 由 store 自己的读数加 `interval` 算出（#418）；`LeasedScheduledRuntimeConfig::new` 不再接收时钟 |
| `initial_task_steps_from_specs`、`set_task_step_*`、`mark_active_step_failed`（最后一个参数 `at: DateTime<Utc>`） | 纯函数 | 调用方用自己锁之后的那次读数 |

`TaskClaimRequest::at`、`task_lease_expires_at`、`task_lease_renewal_timeout` 和 `ClaimedTaskExecutionStore::failed_steps_json`
已删除，没有替代的别名：store 不再需要在等锁之后“刷新”Forge 给的时间，因为 Forge 根本不给。常量 lease
用 `LeaseTtl::secs::<N>()`（`const fn`，`secs::<0>()` 在编译期失败，#435），例如
`const LEASE: LeaseTtl = LeaseTtl::secs::<300>();`；只在运行时才知道的值（反序列化得到的 `NonZeroU32` 配置）用
`LeaseTtl::from_secs(NonZeroU32)`。没有接收 `u32` 并返回 `Option` 的构造函数。lease 最长一天：`secs::<N>()` 超过 86 400 在编译期失败，`from_secs` 超过时返回 `LeaseTooLong`，产品在启动读配置时拒绝；store 据此把晚于 `updated_at` 加一天的 lease（2038、2099 这类哨兵值）视为写在 store 之外的坏行并隔离，集群配额也不计它。

`ScheduledTaskDbStore` 自己读时钟：用 `ForgeReady` 带来的 `Clock`（见下文“Scheduled task 表”），请求里不带 `now`。

AsterDrive 常驻消费把 `TaskConsumer` 交给 `BackgroundTaskComponent::consumer`；测试里按轮推进队列用 `test-support` 的 `drain_dispatcher`。
两者共享 `claim_due_for_lane`、`process_claimed_task`、Forge `TaskLease`/`TaskExecutionContext`。Drive 只保留 SeaORM store、
稳定 API error code 映射、metrics，以及 task context 到产品 storage cancellation 的适配。

## 独立消费者与原子认领（强制迁移）

普通任务消费与调度领导权分开。每条 lane 是一个 `TaskConsumer`，产品把它们加进一个
`BackgroundTaskComponent`，Forge 为每个 consumer 起一个 runner；共享调度组仅负责定时 firing。
单机把两者组合进同一个进程，不维护第二套 handler。产品不调用 runner，也不为 consumer 建
cancellation token（#604）。

```rust
let consumers = TASK_LANES.into_iter().fold(
    aster_forge_tasks::BackgroundTaskComponent::new("task_consumers"),
    |component, lane| component.consumer(ProductLaneConsumer { state: state.clone(), lane }, consumer_config),
);
// 每个 consumer 一个 status，按加入顺序；产品把它们聚合成角色级 readiness/liveness。
let lane_statuses = consumers.consumer_statuses();
let runtime = aster_forge_runtime::AsterRuntime::builder()
    .component(http_component(.., lane_statuses))
    .component(consumers);
```

`TaskRuntimeStatus` 只能由 Forge 创建：每个 consumer 的 runner 一个（`consumer_statuses()`），每个
`LeasedScheduledRuntimeConfig` 一个（`config.status()`）。产品读它，不能新建或在 runner 之间共享，
所以“一个 status 对应一个 runner”由类型保证。产品测试需要一个永不启动的 status 时用
`TaskRuntimeStatus::unstarted()`（feature `test-support`）。

关机：组件的停止 token 是 runtime 的 shutdown token，服务停止时取消；consumer 立即停止 claim，在
`drain_timeout` 内等运行中的任务结束，之后请求协作取消，再等 `cancellation_timeout`。组件的关机阶段
`BACKGROUND_TASKS_SHUTDOWN_PHASE` 取消 token 并 join 每个 worker，所以把这个组件的**名字**列为依赖的组件
只会在所有 claim 停止、所有运行中的任务结束之后才关闭。组件之间的顺序只按名字：一个组件只等它列为依赖的
组。mail outbox 的 consumer 不放进这里的组：`MailOutboxConsumer` 有自己的 runtime component
`MAIL_OUTBOX_COMPONENT`（#605），它运行、停止 claim 并 drain 这个 consumer，audit 的关机记录等的正是它。
`TaskConsumerConfig` 的总预算超过 24 小时时，该 consumer 不会运行，组件注册一个必需的启动阶段
`task_consumer_config`，返回 `TaskCoreError::ShutdownBudgetTooLong`，runtime 不会启动。runner 停止时在
INFO 记一行完整统计（`claimed`、`succeeded`、`retried`、`failed`、`canceled`、各类错误数和 abandoned 数）。

`TaskConsumer` 的 `concurrency()` 是本进程上限；runner 按空槽 claim，单个任务完成即可补位。claim、release 和 handler 分别由 runner 内部的 JoinSet 持有；慢存储调用不会阻塞其他工作或 shutdown deadline。claim 在 shutdown 期间完成时，未启动的 lease 会 fenced release；release 也受最终关闭期限约束。最终期限到达后全部 abort 并 join，再允许关闭 audit/DB；未知结果的 claim 只能等待 lease 到期。runner 被丢弃时也会 abort 自己持有的任务，避免后台继续认领。空队列和 claim 错误保留轮询退避。
不允许先 claim 再等 semaphore，也不等待整批最慢任务。定时轮询保证最终发现，
`TaskWakeup` 通知只优化延迟；`idle_max_interval()` 给出无通知时的轮询上界。

### 可靠唤醒与本地诊断

`TaskConsumer::wakeup()` 返回实例拥有的 `TaskWakeup`；替换原来的
`async notified()` / 共享 `Notify::notify_one()`。进程内的多条 consumer 可以共用
同一个 `TaskWakeup`，每个 runner 会在 startup claim 前独立订阅。持久化入队或配置提交后
调用 `wakeup.notify()`，所有已订阅 runner 都会看到变化；没有正在等待 `changed()` 时也保留未读
变化，claim I/O 期间不会丢通知。重复通知合并，不为每个事件累计内存队列。

```rust
use aster_forge_tasks::TaskWakeup;
let wakeup = TaskWakeup::default();
// 把同一个 wakeup.clone() 注入每条产品 TaskConsumer。
// product_repository.insert(...).await?; // durable commit 必须先成功
wakeup.notify();
```

可运行的双 consumer 示例（内存队列仅作适配演示）：

```bash
RUST_LOG=info,aster_forge_tasks=trace cargo run -p aster_forge_tasks --features runtime-component --example consumer_wakeup
```

新订阅不会重放旧通知；runner 每次启动必做 claim，因此启动前入队不会等计时器。
它是进程内优化，不是跨进程消息总线或队列权威；其他进程写入仍通过有界 polling 发现。
产品必须给 `TaskConsumer::name()` 提供静态 lane 名（没有默认值），`error_kind()` 提供安全、有界的错误分类。
`TaskConsumer::Error` 是 `std::error::Error`：runner 在 DEBUG 记录它的错误链（`EscapedChain` 转义；文本属于产品，
可能含个人数据），WARN 只带 `error_kind`。不要用用户输入、payload 作诊断字段。trait 方法返回
`impl Future + Send`，实现里直接写 `async fn`，不需要 `async_trait`。

不需要 OTLP collector 即可使用本地 tracing。定向过滤示例：

```text
RUST_LOG=info,aster_forge_tasks=trace,aster_forge_db::transaction=trace
```

- INFO：consumer 启动、容量变化、stop，以及一次故障后 claim 恢复；`consumer_id` 为每次 runner 独立 UUID。
- DEBUG：draining、成功领取的 task ID/`task_kind`/processing token、handler 完成及结果、重试或失败的决定
  （`decision`、`max_attempts`、`retry_class`、`retry_delay_ms`）、开始前已取消、周期任务迭代结束。
- TRACE：通知发送/接收、startup/timer/notification/completion/refill 原因、退避毫秒数、本地
  active/reserved/available、claim sequence、claim start/end/count/耗时、handler 开始。空队列轮询不在
  INFO/DEBUG 刷屏。
- WARN：边沿触发（#294 P3）——一次故障里 claim、heartbeat（按 lease）和 scheduled task tick（按任务）
  第一次失败记 WARN，重复记 DEBUG，恢复记 INFO（consumer 的任务执行失败也一样，#604）；drain 超时进入取消阶段（`executing`、
  `drain_timeout_ms`）；lease 丢失或续约超时导致 worker 停止、忽略已执行的旧 worker。仅有界失败类别、
  控制阶段和耗时，不写 callback/SDK 原始错误；heartbeat 的错误以 `&dyn Error` 记录。
- `claim_due_for_lane` 返回的失败（store 错误、claim 契约被拒）只记 DEBUG，由调用方报告，不会和
  consumer 的 WARN 重复。

spawn 出来的 claim、execution、release 和 heartbeat 保留父 consumer span 和 subscriber；
同一 consumer 的 `claim_sequence` 关联 claim 与后续执行，`task_execution` span 包含 `task_id`、`task_kind`、
`processing_token`、`attempt` 和 consumer 测得的 `queue_delay_ms`。周期 worker 的迭代在 `periodic_task`
span 里，scheduled task 的 tick 在 `scheduled_task` span 里。

lane 是产品的 enum，实现 `DispatchLane`（`as_str()` 返回静态 `snake_case` 名），`claim_due_for_lane`
把它记为 `lane` 字段，不打印 `Debug`。
handler 返回与权威成功确认仍是两个阶段；drop 记录 outcome unknown，不能伪称取消或成功。
日志中的高基数 ID 只用于关联，不会自动注入 metrics label。

产品 adapter 仍需在同一父 span 下记录 enqueue commit、共享 quota、候选选择与 CAS 的实际阶段；
Forge 只能观察整个 store claim 的开始、返回和结果，不能从空结果推断“额度满”还是“没有候选”，
也不能把 store 总耗时说成数据库锁等待时间。使用 `aster_forge_db::transaction` 时，
claim 的 consumer/lane/sequence 可与真实 caller/transaction ID、begin/callback/commit/rollback 阶段关联。

旧 `TaskClaimStore` 的分步查询接口已移除。产品实现唯一的
`claim(TaskClaimRequest) -> Vec<(preclaim_snapshot, new_lease)>`：

1. 在同一事务内锁共享额度行（`SystemConfigStore::lock_key_in` 返回它的见证），之后用自己的时钟读一次：`now = clock.now(&quota)`。
2. 用这个读数重新读权威额度，按有效 processing lease 计数，限制为本地空槽与剩余额度的较小值。
3. 选择候选并加行锁（支持时 `SKIP LOCKED`）：到期的可执行行（pending/retry 且 `next_run_at <= now`），或 lease 已失效的 processing 行（heartbeat 早于 `request.lease_ttl.stale_before(now)`）；lease 仍有效的 processing 行不走到期分支。CAS 更新 token、状态和 lease（到期 `request.lease_ttl.expires_at(now)`）。
4. 返回认领前快照及 token+1 的 lease；事务外不得先选候选或先数额度。

`TaskLaneConfig.limit` 是本进程容量，`cluster_limit` 是产品提供的可选共享额度。
`fast_continue`、旧锁 key 与 `.worker()` 已移除；单 owner worker 显式使用
`.singleton_worker()`。事务 SQL、quota 配置和产品状态仍由产品拥有。

默认 shutdown：立即停止 claim，等待已启动任务 20 秒，再协作取消 5 秒；总预算不得超过24小时。
超时遗弃 future 时不提前释放 lease：blocking I/O 可能仍在退出，后续 owner 要等租约到期。
产品组件外层 grace 应大于内部预算，并在关闭 audit/DB 前等待消费者。
`TaskRuntimeStatus.ready()` 需要初始化、无 claim 错误且未 draining，空队列和健康 standby 都健康；
`is_running()` 只表达本地活性，不把短暂数据库故障变成 liveness 失败。

## 协作式持久化取消

产品定义可取消状态、权限、取消 API 和持久化状态机。Forge 要求实现：

- `ExecutableTaskRecord::cancellation_requested()`：接管时已取消的快照不调用 handler。
- `ClaimedTaskExecutionStore::confirm_task_succeeded`：在权威数据库确认同 task ID、同 processing token 的 Succeeded；处理函数返回 Ok 本身不足以报告成功。心跳持续到取消确认和结果处理完成，成功终态无需继续允许 heartbeat 更新 Processing 行。处理函数返回 Ok 后 runtime 先调用它，`true` 就是最终结果，只有 `false` 才调用 `cancel_task_if_requested`（#449）；所以同一条语句必须排除已持久化的取消请求：在成功之前提交的取消要让它返回 `false`。状态只有一列、成功只从执行中状态写入、成功之后拒绝取消请求，就满足这一点；取消请求另存一列的 store 必须在这里同时检查两者。处理函数返回 Err 时仍然先检查取消。
- `TaskHeartbeatStore` 返回 `TaskHeartbeatOutcome::{Renewed, Lost, CancellationRequested}`；它的 `Error` 实现 `std::error::Error + 'static`，heartbeat 失败时连同 source 链记录。
- execution store 实现 typed cancellation 分类和同 token 的 `cancel_task_if_requested`。
- `mark_task_retry`、`mark_task_failed` 和 `release_task_for_shutdown` 必须在**同一条 fenced CAS 或同一事务**中检查 task ID、processing token、可执行状态及没有持久化取消请求。事务方案必须通过共享行锁或等价机制串行化取消与结果写入；只检查 token，或读取取消后无条件写入，均不符合契约。产品用 `Canceling` 表达取消时，写入条件必须排除该状态；用独立取消字段时，必须同时检查该字段。
- handler 在有副作用的边界调用 `ensure_active()`，等待 I/O 时选择 `stop_requested()`；
  它同时被进程关闭、lease 丢失、续约超时和用户取消唤醒。

执行结束、失败/retry CAS 竞争和进程 shutdown 前均检查持久化取消；取消优先，不伪报成功。
结果写入的返回协议是：`Ok(true)` 仅表示本次迁移已提交；取消或旧 lease 导致未写入时返回 `Ok(false)`，保留原有状态、attempt、steps、lease 和相关业务数据，不执行对应终态清理。runtime 随后用同一 lease 调用 `cancel_task_if_requested`：返回 `true` 才计入 canceled；返回 `false` 则按旧 owner 忽略，不记录 retry/failure/success。数据库错误必须返回 `Err`，不能伪装为 CAS 未命中。
取消和结果写入按事务提交顺序决定胜者：取消先提交，后续 retry/failure/release 不得覆盖；retry 先提交，则后续取消按产品的队列取消规则处理。runtime 的事前、事后检查不能替代 adapter 内部的原子条件。产品须用真实持久化测试验证取消先提交、结果先提交、旧 token 和正常更新，并检查未命中时没有业务副作用。
取消保留已提交的产品变更，Forge 不提供回滚承诺。外部副作用仍是至少一次语义。
产品需把 publication receipt/checkpoint 与文件、配额、版本或业务变更放在同一 fenced 事务内。
执行尝试只能清理 `cleanup_task_temp_dir_for_lease` 对应的 token 目录；
整条 task 目录的删除属于终态保留期或显式清理。

组件可 `.named("task_consumers")` / `.named("task_scheduler")` 分别挂载；
元数据用 `.with_definition_filter(...)` 只注册实际运行定义。
请求拥有的本地维护用 `.after_service()`，保持运行直到 HTTP producer 停止，随后才关闭依赖。

## Runtime worker

`BackgroundTasks` 管理 tokio task handles 和 shutdown token。产品 runtime 层接入用 `run_periodic_task`、
`TaskConsumer`（交给 `BackgroundTaskComponent::consumer`）和 `LeasedScheduledRuntimeConfig`。
它们之下的零件（dispatch 退避、scheduled runner、heartbeat loop、jitter 计算）是 crate 私有的；
`run_dispatch_worker`、`run_leased_background_tasks`、`dispatch_lanes` 和 `boxed_task_future` 已删除，没有产品调用
（API 审计，#604）。按轮推进的 pass 引擎 `drain_dispatcher` 和 `run_claimed_task_batch_with_store` 只在
`test-support` 下提供，给产品测试一步步推进队列：它每一轮都会 claim 新任务，生产的关机不这样排空，
而是由组件的关机阶段停止 claim、等运行中的任务结束并 join。

接入时注意：

- `BACKGROUND_TASKS_COMPONENT` 是稳定组件名，默认 API 可用，方便 database、mail、audit 这类 crate 声明 shutdown 依赖而不启用 runtime worker。
- `BackgroundTasks`、`run_periodic_task` 和 leased scheduled runtime 需要 `runtime` feature；`BackgroundTaskComponent` 需要 `runtime-component` feature。
- 一个组件一个名字：`BackgroundTaskComponent::new(name)`，再链式加 `.spawn(|stop| tasks)`（产品 worker，可多次）、
  `.consumer(consumer, config)`（可多次）、`.definitions(iter)`（静态任务描述，可过滤：
  `.definitions(TASKS.iter().filter(|task| task.kind == Kind::Cleanup))`）和 `.after_service()`。旧的四个
  `background_task_component*` 构造器及其四个类型已删除（#607）。
- 注册到 `AsterRuntime::builder().component(..)` 时 worker 立即启动，停止 token 是 runtime 的 shutdown token；
  `.after_service()` 换成组件自己的 token，到组件关机阶段才取消，给服务停止期间仍要运行的进程维护任务用。
  产品测试可以把同一个组件 `register_bundle` 进一个 `RuntimeComponentRegistry` 来检查组件图，没有服务，
  worker 在关机阶段停止。
- periodic task 的记录逻辑由产品传入 hook。
- panic outcome 由产品决定如何持久化。
- periodic 和 scheduled 的睡眠时长对零间隔钳到 1 秒下限，防止配置事故让 runner 热 spin、scheduled 版打爆数据库；非零的亚秒间隔不干预（快速测试、内存轮询是合法用法）。
- `BackgroundTasks::shutdown` 会 drain 所有 worker 句柄：panic 退出的 worker 逐条记 `aster_forge_logging::error!`（只带 `task_id` 和 `error_kind = "panic"`；payload 可能是产品文本，只在 DEBUG 转义记录）；被 `abort_all` 取消的 worker 不逐条记日志，但 grace 超时时 shutdown 会记录一次组级 `aster_forge_logging::warn!`。

多实例服务的 process-level singleton worker 和定时任务都走 `LeasedScheduledRuntimeConfig::run`（见下文
「Scheduled task」）：它获得 runtime lease 后启动 `BackgroundTasks`，失去 lease、本地 deadline 到达或进程
shutdown 时按统一规则关闭这组 worker。

## Dedupe Key

runtime lease 能让正常情况下只有一个实例运行 scheduler，但 leader 切换、短暂 split-brain、进程重试或重复提交仍然可能让同一个计划触发点尝试创建多条任务。因此任务表应该有一个 nullable unique dedupe key：

```text
background_tasks.dedupe_key UNIQUE NULL   -- ddl::binary_key(backend, "dedupe_key", 191)
```

key 的类型是 `aster_forge_utils::idempotency_key::IdempotencyKey`（最多 191 字节、不含空格的可打印 ASCII），列用 `aster_forge_db_migration::ddl::binary_key` 按字节比较。

推荐策略：

- 普通用户手动创建任务：`dedupe_key = NULL`，允许创建多条。
- 计划任务触发：使用 `scheduled_task_dedupe_key(...)`。
- 外部幂等请求：使用产品自己的稳定 key。

```rust
const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.yggdrasil");

let key = aster_forge_tasks::scheduled_task_dedupe_key(
    &NAMESPACE,
    "audit-cleanup",
    scheduled_at,
)?;
```

`scheduled_task_dedupe_key` 的格式是 `schedule:<namespace>:<task_name>:<RFC 3339 秒级时间>`。namespace 是产品的反向域名 `ReverseDns`（和 `ScheduledTaskKey`、`LeasedScheduledRuntimeConfig` 用的同一个），不接受字符串；任务名含空格、控制字符或非 ASCII 时返回 `IdempotencyKeyError::InvalidCharacter`，总长超过 191 字节时返回 `TooLong`。产品从旧 namespace（`aster_drive`）换成反向域名时，key 的格式不变但值变了：横跨升级的同一次触发会得到不同的 key，可能多插入一行，所以要停掉所有实例再升级。

产品 repository 应该在 unique conflict 后按 `dedupe_key` 查询并返回已有 row。这样就算两个进程同时认为自己可以 enqueue，同一个逻辑触发点也只会落一条任务记录。

这层和 task processing lease 不冲突：

```text
dedupe key              -> 防重复创建任务
processing_token lease  -> 限定当前 owner 可提交的状态；崩溃后仍可能再次执行
runtime lease           -> 防多个实例同时运行调度器/维护循环
scheduled task claim    -> 防多个实例同时运行同一个计划触发点
```

## 幂等入队：ensure_active_task

请求路径触发后台生成（配合 `202 + Retry-After` 端点）时，同一目标会被反复请求。`ensure_active_task` 固化“查最新任务 → 按状态派发 → 必要时入队 → 唤醒”的契约；任务表、查询和插入仍归产品，通过两个闭包注入，唤醒也是闭包（通常是 `|| wakeup.notify()`），不需要 `runtime` feature，也不装箱 future。

产品为自己的 row 实现 `LifecycleTaskRecord`，用穷举 `match` 把产品状态映射到 `TaskLifecycleState`（产品新增状态时编译失败，直到明确归类）。row 还要实现 `TaskRecord<Kind>`：ensure 的结果以 DEBUG 记录 `task_kind` 和 `outcome`，从不记录 dedupe key 或目标。映射示例：

```rust
impl aster_forge_tasks::LifecycleTaskRecord for background_task::Model {
    fn lifecycle_state(&self) -> aster_forge_tasks::TaskLifecycleState {
        use aster_forge_tasks::TaskLifecycleState as State;
        match self.status {
            BackgroundTaskStatus::Pending => State::Pending,
            BackgroundTaskStatus::Processing => State::Processing,
            BackgroundTaskStatus::Canceling => State::Canceling,
            BackgroundTaskStatus::Retry => State::Retry,
            BackgroundTaskStatus::Succeeded => State::Succeeded,
            BackgroundTaskStatus::Failed => State::Failed,
            BackgroundTaskStatus::Canceled => State::Canceled,
        }
    }
}

let outcome = aster_forge_tasks::ensure_active_task(
    || background_task_repo::find_latest_by_kind_and_display_name(db, kind, &display_name),
    || async {
        let task = insert_typed_task_record(state, db, create).await?;
        Ok(aster_forge_tasks::TaskEnqueueOutcome::Inserted(task))
    },
    || state.task_wakeup().notify(),
)
.await?;
```

状态契约（共享状态集是 Drive 的七态；Yggdrasil 没有 `Canceling`，只是永远不会产生它）：

| 目标的最新任务 | 结果 | 唤醒 |
| --- | --- | --- |
| `Pending` / `Processing` / `Canceling` / `Retry` | `AlreadyActive` | 是 |
| `Failed` | `PreviouslyFailed`，不重建 | 否 |
| 无 / `Succeeded` / `Canceled` | 入队，`Enqueued` | 是 |

- `Failed` 不重建，避免请求流量无限重建确定性失败的任务；管理员手动 retry 让该 row 回到活动态后，ensure 重新返回 `AlreadyActive`。
- `Canceling` 视为活动：worker 仍持有该 row，新建任务会与它竞争。
- `enqueue` 必须在插入持久化后才返回，因为随后立即唤醒消费者。闭包错误原样返回；lookup 失败时不会调用 enqueue，任何失败都不唤醒。
- 每个结果都带着决定它的 row，产品可以记录 task id 或失败原因。

**与 dedupe key 的关系。** ensure 是“先查后插 + 状态派发”，dedupe key 是插入时的唯一约束，两者互补：

- 不带 dedupe key 时，两个并发首请求都看到“无任务”，各自入队，目标多出一个冗余任务；工作幂等（写同一个不可变对象）时可以接受，这是 Drive 缩略图与 Yggdrasil 材质预览当前的选择。
- 带 dedupe key 时，数据库只接受一条插入。输掉竞争的 `enqueue` 必须返回持有该 key 的 row：`TaskEnqueueOutcome::Deduplicated(row)`，而不是错误；ensure 用同一张表给这条 row 分类，于是竞争收敛为一个 `Enqueued` 加一个 `AlreadyActive`。
- 唯一索引没有状态谓词：终态 row 会一直占着 key。产品不在任务到达终态（或管理员 retry 前的 `Failed`）时释放 key，后续入队就会撞上这条终态 row。持有者是 `Succeeded` / `Canceled` 时 ensure 返回 `DedupeKeyHeld(row)` 且不唤醒，让产品看见 key 生命周期问题，绝不为了绕过它重新入队；持有者是 `Failed` 时返回 `PreviouslyFailed`。

产品保留 display name 与 dedupe key 命名、payload、lane、retry 策略，以及 `EnsuredTask` 到 HTTP 响应（202 / 404 等）的映射。

**测试唤醒契约。** `TaskWakeup::subscribe` 是 crate 私有的；产品测试用 `test-support` 的 `TaskWakeup::observe()` 得到 `WakeObserver`，在调用产品的 ensure 路径之前创建，之后用 `take()` 断言是否唤醒。`take()` 和 runner 一样合并通知：两次调用之间的任意次数通知读作一次 `true`，之后在新通知到来前是 `false`；创建前的通知看不到，和晚订阅的 runner 一样。Forge 自己的 `tests/ensure_wakeup.rs` 用它覆盖上表每个状态、dedupe 冲突的每种持有者和失败路径。

```rust
// [dev-dependencies] aster_forge_tasks = { ..., features = ["test-support"] }
let mut runner = state.task_wakeup().observe();
let outcome = ensure_texture_preview(&state, hash).await?;
assert!(matches!(outcome, EnsuredTask::AlreadyActive(_)));
assert!(runner.take());

// 最新任务是 Failed：PreviouslyFailed，不唤醒。
let mut runner = state.task_wakeup().observe();
let outcome = ensure_texture_preview(&state, failed_hash).await?;
assert!(matches!(outcome, EnsuredTask::PreviouslyFailed(_)));
assert!(!runner.take());
```

## Scheduled Task Catalog

`LeasedScheduledRuntimeConfig` 里每个 `runtime.scheduled(...)` 任务由 Forge 的 scheduled runner（crate 私有）执行，是比普通 `run_periodic_task` 更适合多实例服务的周期任务入口。它会：

- runner 启动时通过 `ScheduledTaskDbStore::ensure_scheduled_task` 确保 catalog row 存在（失败则下一 tick 重试），之后不再每个 tick 都确认（#449）。claim 没拿到时再确认一次：row 被删掉的话会重新插入，并在同一个 tick 里认领。
- 用 `ScheduledTaskDbStore::claim_scheduled_task` 原子 claim 当前 due firing。
- 只有 claim 成功的进程执行业务函数。
- 业务函数执行期间，runner 按 claim TTL 的三分之一（下限 10ms）周期性调用 `renew_scheduled_task_claim` 延长 claim，任务运行超过 `claim_ttl` 也不会被其他实例重复认领执行。
- 记录结果后用 `complete_scheduled_task` 推进 `next_run_at`（store 完成时的读数加上任务的 interval）并释放 claim。
- 如果进程在执行中崩溃，续约随之停止，其他进程会在 `claim_ttl` 过期后重新 claim——崩溃恢复语义不变。

续约循环的错误语义和后台任务 heartbeat 对齐：

- `Ok(false)` 表示 ownership 谓词（task id + owner id + claim 时间戳）不再匹配，即 firing 已被其他 runtime 认领，续约循环停止；任务体不会被中止，`complete_scheduled_task` 的 ownership 检查仍然是最后防线。
- `Err(_)` 视为瞬时存储错误，记录 warn 后下一 tick 重试。
- 续约失败永远不中止业务函数——产品任务体跑到一半被强制取消可能比偶发重复执行更危险。

`ScheduledTaskDbStore` 的续约只更新 `claim_expires_at`/`updated_at`，且谓词与 completion 相同：其他 runtime 已认领的 firing（新 owner 或更新的 `last_claimed_at`）无法被续约"复活"。过期但无人争抢的 row 可以被原 owner 续约续上，避免 DB 瞬时故障恢复后 firing 被重复执行。

默认的 `aster_forge_scheduled_tasks` 表和 `ScheduledTaskDbStore` 在这个 crate 里（见下文“Scheduled task 表”）。

产品 runtime 侧优先使用 `LeasedScheduledRuntimeConfig::new(...).run(...)`。这个入口同时承接：

- process-level runtime lease；
- lease-scoped `BackgroundTasks` group；
- 以进程的 runtime id（`aster_forge_utils::id::RuntimeId`，产品在启动时 `RuntimeId::generate()` 生成一次，同一个值也交给 mail outbox）持有 lease 和每个 scheduled task claim；
- scheduled task catalog store；
- scheduled task claim TTL；
- task panic 映射；
- task outcome record hook；
- 失去 lease、本地 deadline 到达或进程 shutdown 时的整组 worker 关闭（`RuntimeLeaseConfig::safety_margin(...)` 调整 deadline 余量，默认 TTL 的 1/5）。

产品侧只声明常驻 singleton worker 和 scheduled task 列表。namespace（scheduled task catalog 里所有 key 的 namespace）和 runtime lease id 都是 `ReverseDns` 常量，写错在编译期失败：

```rust
const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.yggdrasil");
const BACKGROUND_TASKS_LEASE: ReverseDns =
    ReverseDns::new("com.astercosm.yggdrasil.background-tasks");

let config = aster_forge_tasks::LeasedScheduledRuntimeConfig::new(
    NAMESPACE,
    // The one way to configure the lease (#640): its id, owner, TTL and intervals.
    aster_forge_runtime::RuntimeLeaseConfig::new(BACKGROUND_TASKS_LEASE, instance.clone())
        .ttl(Duration::from_secs(30))
        .renew_interval(Duration::from_secs(10))
        .standby_retry_interval(Duration::from_secs(5)),
    lease_store.clone(), // RuntimeLeaseDbStore
    // Its clock dates each body's start and finish.
    schedule_store.clone(), // ScheduledTaskDbStore
    state,
    |panic_message| RuntimeTaskRunOutcome::failed(Some("Task panicked".to_string()), panic_message),
    record_scheduled_task_outcome,
)
.claim_ttl(Duration::from_secs(120));
// The group's runner status, for the product's role health (one per group, made by Forge).
let scheduler_status = config.status();

config
    .run(shutdown_token, |runtime| {
        runtime.scheduled(
            SystemRuntimeTaskKind::MailOutboxDispatch,
            mail_outbox_dispatch_interval,
            None,
            run_mail_outbox_dispatch,
        );
        runtime.scheduled(
            SystemRuntimeTaskKind::AuditCleanup,
            maintenance_cleanup_interval,
            Some(Duration::from_secs(30)),
            run_audit_cleanup,
        );
    })
    .await;
```

`scheduled(...)` 用 group 的 namespace 和任务 kind 的 wire 值（`RegisteredRuntimeTaskKind::wire_value()`）组成 `ScheduledTaskKey`。wire 值本身就是 `runtime_task_registry!` 在编译期校验过的 `ScheduledTaskName`，所以注册不会失败、没有返回值：名字不合法的 kind 根本编译不过，服务不可能在缺少某个计划任务的状态下启动。

有破坏性副作用的 scheduled task 从 group 取出本次获得的 fence，在提交副作用的事务里检查。把注册写进**同一个** `run` 闭包（`run` 会消耗 config 并等待 supervisor 退出，同一个任务组不要启动两次）；下面是上例闭包的扩展写法：

```rust
config
    .run(shutdown_token, |runtime| {
        let fence = runtime.lease_fence();
        runtime.scheduled(
            SystemRuntimeTaskKind::BlobCleanup,
            blob_cleanup_interval,
            None,
            move |state| run_blob_cleanup(state, fence.clone()),
        );
    })
    .await;
```

group 在每次获得 lease 时重建，闭包捕获的 fence 总是属于同一次获得的 worker。`runtime.shutdown_token()` 在失去 lease、deadline 到达或 shutdown 时取消，长任务可以捕获它提前退出。取消是协作式的：runner 在 claim 前后检查 token；claim 返回时 token 已取消则不启动任务体，并用 `release_scheduled_task_claim` 按 claim 的所有权谓词释放它（保留 `next_run_at`），下一个 leader 立刻可以执行这次 firing，已被他人接管的 claim 不会被清掉。取消与任务准入并非严格互斥，任务体应自己观察 `runtime.shutdown_token()`。

`runtime.singleton_worker(...)` 只用于确实需要全局单 owner 的常驻维护。普通持久化任务消费者必须独立启动，不能放进这个组，否则扩副本仍然只有一个进程消费。`runtime.scheduled(...)` 适合 mail outbox dispatch、audit cleanup、health check 这类固定周期任务。

scheduled runner 不再公开（`run_scheduled_periodic_task`、`ScheduledPeriodicTask`、`run_scheduled_claim_renewal_loop`、`scheduled_claim_renew_interval` 都是 crate 私有的）：产品入口不要手写 owner id、lease supervisor、scheduled task registrar 这类 glue。

### Scheduled task 表

源码：`src/scheduled/store.rs`（feature `store`），migration：`aster_forge_tasks::migrations()`（feature `migrations`，源码 `src/migrations.rs`）

`ScheduledTaskDbStore` 是 scheduled task catalog 的数据库 store，用来协调多实例服务里的固定周期任务。表、crate 私有 entity、store、migration 条目和旧表导入都在这个 crate；它不替产品执行任务，也不替代产品自己的 `background_tasks` 表。

claim 生命周期有四个条件更新，分两类谓词：

- 首次认领 `claim_scheduled_task` 不要求 owner：条件是 task id、`next_run_at <= now`，以及 claim 可用（没有 owner、没有过期时间，或 `claim_expires_at <= now`）。PostgreSQL 和 SQLite 上是一条 `UPDATE ... RETURNING`；MySQL 没有 `RETURNING`，先读一次，到期才更新，并要求读到的 `next_run_at` 未变。
- renew、release、complete 以 task id + owner id + `last_claimed_at` 为 ownership 谓词，只有当前 claim 的持有者能更新。

- `claim_scheduled_task`：原子认领 due firing，fresh claim、未到期或不存在的 row 返回 `None`。
- `renew_scheduled_task_claim`：任务体执行期间延长 `claim_expires_at`，谓词不匹配（firing 已被其他 runtime 认领）返回 `false`，不更新任何 row。
- `release_scheduled_task_claim`：任务体没启动时释放 claim，保留 `next_run_at`，谓词不匹配返回 `false`。
- `complete_scheduled_task`：把 `next_run_at` 推进到 store 的读数加上 completion 的 `interval`，并释放 claim，谓词不匹配返回 `false`。

这些 trait 方法就是这张表对产品的全部 facade。

**时间**（#273）：请求不带时间。store 每次调用在语句之前读一次 `ForgeReady` 带来的 `Clock`（`now_unlocked(WaitBound::RowLocksOf(..))`：每个写都是一条自动提交语句，之前不持锁，可能等的只有同一行其他单语句写入的行锁），用它判断是否到期、claim 是否过期，并写 `last_claimed_at`、`claim_expires_at = now + claim_ttl`（TTL 向上取整到微秒，正的 TTL 不会让 claim 在读数当刻就过期）、`updated_at`；新任务以这个读数作为第一次到期时间。读数不可存返回 `ScheduledTaskStoreError::Clock`（什么都没写）；`now + claim_ttl` 超过 `LATEST_STORABLE` 返回 `ClaimExpiryOverflow`。completion 同样由这个读数定时间（#412）：`updated_at` 是读数，`next_run_at` 是读数加上 completion 的 `interval`（同样向上取整到微秒），所以 record hook 跑多久都不会让这两个时间滞后；超过 `LATEST_STORABLE` 返回 `NextRunOverflow`；不晚于所认领的到期时间（store 的时钟比给 firing 定时的时钟慢出 interval 以上，或 interval 为零且读数没动）返回 `InvalidEntry { field: NextRunAt, problem: NotAfterScheduledAt }`，两种都什么都不写，claim 留到过期。completion 只带一个时间：runner 用 store 自己的 `clock()` 量出的任务体结束时间 `finished_at`，存为 `last_finished_at`，和交给 record hook 的 `finished_at` 相同。

每个任务由 `ScheduledTaskKey { namespace: ReverseDns, name: ScheduledTaskName }` 标识。`ScheduledTaskName` 是一段反向域名的规则（小写字母开头，只含 `[a-z0-9_-]`，不以 `-` 结尾），最长 `SCHEDULED_TASK_NAME_MAX_LEN`（62）字节；两部分都不可能含 `:`，所以持久化的 id `<namespace>:<name>`（`ScheduledTaskKey::id()`）没有歧义：`("a:b", "c")` 和 `("a", "b:c")` 这样会撞在同一行的两个 key 根本构造不出来。长度按列宽定：namespace 最长 128（`REVERSE_DNS_MAX_LEN`）+ 1 + 62 = 191（`SCHEDULED_TASK_ID_MAX_LEN`，id 列宽）。常量 key 写错在编译期失败：

```rust
const CLEANUP: ScheduledTaskKey = ScheduledTaskKey::new(
    ReverseDns::new("com.astercosm.drive"),
    ScheduledTaskName::new("trash-cleanup"),
);
```

表结构：

```text
aster_forge_scheduled_tasks
  task_id           primary key, ScheduledTaskKey::id() = namespace:task_name (191)
  namespace         reverse-DNS product namespace (128)
  task_name         task name, one reverse-DNS segment (62)
  display_name      operator-facing display name
  next_run_at       next due time
  claim_owner_id    current runtime owner
  claim_expires_at  claim takeover deadline
  last_claimed_at
  last_finished_at
  created_at
  updated_at
```

建表和索引由这个 crate 的 migration 集合交付：产品 extend `aster_forge_tasks::migrations()`，条目 `com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks` 建出最终形状和全部索引。之后的列变更只以新的条目交付。采用之前建过旧表 `scheduled_tasks` 的产品：旧 migration 改用 `aster_forge_tasks::legacy` 的冻结 builder，再追加一条产品 migration 调 `aster_forge_tasks::legacy::import(RENAMES).run(manager)`，保留每个任务的 `next_run_at`。旧表里的 namespace（`aster_drive`）不是反向域名，产品用 `NamespaceRename` 给出映射：

```rust
const RENAMES: &[NamespaceRename] = &[NamespaceRename::new(
    "aster_drive",
    ReverseDns::new("com.astercosm.drive"),
)];
```

导入先读出全部旧行并逐一检查，任何一项不通过都不改动任何东西，并把问题全部报出来：没有映射的 namespace（`UnmappedNamespaces`）、不合法的旧任务名（`InvalidTaskName`）、重命名后落到同一个 key 的多行（`Collisions`，只报告，绝不合并）、有歧义的映射（同一个旧 namespace 出现两次，或旧 namespace 又是某个映射的目标）和放不进旧表 64 字节 namespace 列的目标（`RenameTooLong`）。检查通过后在一个事务里把旧表里每行的 `namespace` 和 `task_id` 改成新 key，再由 `LegacyImport` 复制进 Forge 表并删掉旧表。中途中断后重跑：已经改名的行（namespace 已是映射目标）照常认作已改名，只做剩下的改名和复制。

启动接入：

```rust
let ready = run_product_migrations::<Migrator>(
    &db,
    ForgeMigrations::new()
        .extend(aster_forge_runtime::migrations())
        .extend(aster_forge_tasks::migrations()),
    &options,
    clock.clone(),
)
.await?;
let lease_store = aster_forge_runtime::RuntimeLeaseDbStore::connect(&ready, ())?;
let schedule_store = aster_forge_tasks::ScheduledTaskDbStore::connect(&ready, ())?;
```

不跑 migration 的运行时用 `SchemaPreflight::new(&db, clock.clone()).require::<RuntimeLeaseDbStore>().require::<ScheduledTaskDbStore>().run().await?`，再从同一个 `ForgeReady` 分别建两个 store。store 在启动时建一次，clone 进 `LeasedScheduledRuntimeConfig`；没有别的构造函数，entity 不公开。

错误是 `ScheduledTaskStoreError`：`InvalidEntry { field, problem }`（只剩类型表达不了的值：display name 为空、超长，零 TTL；owner id 是 `RuntimeId`，由类型保证合法，completion 没有推进计划时间；key 由类型保证合法。请求没有触达数据库，原样重试结果相同）、`ClaimExpiryOverflow`、`Database(DbError)`。

ensure 语义：先读 row（#449：直接 `INSERT` 已有的 row 必然失败，PostgreSQL 每次都记一条 ERROR）。row 已存在时，display name 变了才更新（计划时间不变），返回 `false`。不存在时是一条 `INSERT`，返回 `true`，之后不再读回 row，所以插入已经提交之后不会再有失败把它报告成错误（#211）。插入失败时（另一个 runtime 抢先插入）再读一次，有 row 就按已存在处理，没有就返回插入的错误。

claim 语义：

- row 不存在：由 runner 先 ensure catalog row。
- `next_run_at` 还没到：不执行。
- row 已到期且没有 fresh claim：当前 runtime 写入 `claim_owner_id` 并执行。
- row 被其他 runtime fresh claim：跳过本轮。
- claim 过期：其他 runtime 可以接管，适合进程崩溃恢复。
- completion 要求 claim owner 和 claim timestamp 匹配，然后把 `next_run_at` 推进到 store 的读数加 interval，并清理 claim。

推荐配合 `background_tasks.dedupe_key` 使用。`aster_forge_scheduled_tasks` 解决“谁跑这一次计划触发”，`background_tasks.dedupe_key` 解决“这一次触发最多写一条历史/业务任务 row”。

这张表不替代产品的 `background_tasks` 表。推荐分工是：

- `aster_forge_scheduled_tasks`：计划目录、下一次触发时间、当前 claim owner。
- `background_tasks`：面向 admin UI 的运行历史，或者真正需要异步消费的业务任务。
- `background_tasks.dedupe_key`：把一次 scheduled firing 映射到唯一 history/task row。

Drive 那类更复杂的后台生成任务，比如缩略图、预览、离线下载、归档处理，应该继续作为产品业务任务注册到 typed task registry。Forge 承接的是调度、claim、lease、heartbeat、retry、dedupe、step 和 runtime worker，不承接文件/存储/媒体业务语义。

推荐入口形态：

```rust
aster_forge_runtime::AsterRuntime::builder()
    .component(
        aster_forge_tasks::BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT)
            .definitions(registered_runtime_tasks())
            .spawn(move |stop| spawn_runtime_background_tasks(state.clone(), stop)),
    );
```

这让 Forge 持有通用生命周期：组件名、shutdown phase、取消 token、等待 worker 退出、超时 abort 和 shutdown report。产品只保留任务目录、调度策略、具体 worker body 和运行结果持久化。

如果产品需要在 runtime descriptor 里暴露任务目录，应该先用
`runtime_task_registry!` 生成 `RuntimeTaskDefinition` 目录，再交给 `.definitions(..)`（一个组只挂目录的一部分时
在迭代器上过滤）。不要在产品侧再写一层只循环 `wire_value/display_name` 的 registrar，也不要为了拿 runtime
shutdown token 自己实现 `AsterRuntimeComponent`。

## Step 状态

常用 API：

- `initial_task_steps_from_specs`
- `set_task_step_active`
- `set_task_step_succeeded`
- `set_task_step_skipped`
- `mark_active_step_failed`

步骤状态只表达 UI/进度语义，不替代数据库 task status。

AsterDrive 已直接使用 Forge 的 `TaskStepStatus`、`TaskStepInfo`、`TaskStepSpec` 和
step mutation helpers。产品侧只保留稳定 step key、`steps_json` parse/serialize，
以及 `AsterError` 到 `TaskRetryClass` 的业务分类。不要在产品 crate re-export
Forge 类型，也不要保留同签名转发 helper。

## 错误边界

Forge 使用 `TaskCoreError` 表达 lease lost、renewal timeout、shutdown requested、cancellation requested 等共享控制错误。产品应在 service 边界映射为自己的错误类型，并提供判断函数给 `ClaimedTaskExecutionStore`。

`TaskCoreError` 遵守 #307 的错误约定，没有携带消息文本的变体：`Codec { step, kind, task_id, source }` 的 source 是
脱敏的 `aster_forge_utils::json::JsonCodecError`（只显示编码/解码方向、serde_json 的错误类别和行列号，没有 `source()`；
serde_json 原文会引用 payload 里的值，只能经 `serde_error()` 取，不要记日志），`Io { operation, source }` 的 source 是
`std::io::Error`；claim 契约违约是 `ProcessingTokenOverflow`、`ClaimOverCapacity`、`InvalidClaim`，解码时 kind 不符是
`KindMismatch`，未知 step 是 `UnknownStep { key }`，消费者停机预算超限是 `ShutdownBudgetTooLong`。因为带类型化 source，
它不再实现 `Clone`、`PartialEq`、`Eq`，测试用 `matches!` 比较。

不要保留无意义薄封装，例如只把 `TaskExecutionContext` 包一层但不增加产品语义。直接用 Forge 类型。

## 测试要求

接入 task 系统时，至少覆盖：

- task kind 与 registry 双向一致。
- claim 使用 processing token fence。
- heartbeat lost lease 后不会写成功状态。
- shutdown 停止 claim；协作退出时 fenced release 到 retry，超时遗弃时保留 lease 到期接管。
- 用户取消与 retry/shutdown 竞争、过期 Canceling 接管、旧 token 不得确认取消。
- 单 worker 容量、持续补位、多个消费者、动态降容、集群额度和空队列健康。
- retryable/permanent/manual failure 分类。
- step JSON parse/serialize 和失败 step 标记。
- dispatch lane 并发限制。
- runtime worker shutdown 不重复 await handle。
- 使用 `ensure_active_task` 时：产品状态到 `TaskLifecycleState` 的映射，以及 `EnsuredTask` 到响应的映射；状态矩阵、唤醒时机、dedupe 竞争和错误传播由 Forge 覆盖。

## 参考项目

- AsterYggdrasil：当前最清晰的 Forge task 接入参考。业务 kind/payload/repository 留在产品侧，lease、dispatch、runtime 直接走 Forge。
- AsterDrive：已直接使用 Forge 的 typed spec/registry、step/retry、claim、
  lease/heartbeat、claimed execution、drain 和 task temp primitives；产品侧只保留 task API、
  SeaORM store、稳定错误码、storage cancellation、双 temp root 规则、presentation、
  存储迁移任务和运行时任务记录等业务语义。

## 本地验证与下游迁移

公共任务 API 变更应同时验证消费者。Forge 提供从当前 workspace manifest 生成 patch 的脚本：

```bash
uv run --project ../AsterForge ../AsterForge/scripts/local-consumer-patch.py > /tmp/forge-local.toml
cargo test --config /tmp/forge-local.toml --lib
```

命令在下游仓库执行。遇到共享 sccache 服务导致本地 target 权限错误时，可临时加
`--config 'build.rustc-wrapper=""'`。本地 patch 只验证当前源码，不能作为已发布 Git revision 的证据；
发布后统一更新下游 revision，并在去掉 patch 后重新生成/验证 Cargo.lock。
