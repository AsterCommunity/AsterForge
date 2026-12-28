---
title: "aster_forge_tasks"
---

> API 参考：[docs.rs/aster_forge_tasks](https://docs.rs/aster_forge_tasks)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_tasks` 拥有后台任务队列：任务表（`aster_forge_tasks`、`aster_forge_task_lanes`）、显式的生命周期状态机、唯一的执行器、按 lane 的消费者，以及产品面向的 API。产品只实现任务 kind（`TaskKind`）和它怎么跑（`TaskHandler`），通过 `TaskQueue` 入队、取消、重试、读取和清理；claim、lease、heartbeat、fence、结果写入和重试决策都在 Forge 里（#695）。它也拥有 scheduled task 目录表、runtime worker、step 状态和任务临时目录。

它不拥有产品的业务 payload/output、产品自己的旁表（任务归属、业务锁）、runtime config 或管理端 API。

## 适用场景

- 产品有后台任务：定义 kind（payload、output、steps），实现 handler，挂到 lane 上运行。
- 产品需要按 lane 限制本进程和整个集群的并发，并随配置热更新。
- 产品需要任务结束时原子地改自己的行（`on_finished_in`），或者运行中在自己的事务里确认还持有任务（`TaskContext::fence_in`）。
- 请求路径按需触发后台生成（缩略图、预览），需要“同一目标最多一个活动任务”（`TaskQueue::ensure`）。
- 产品需要持久化的 scheduled task catalog，由数据库行协调“哪个进程跑这一次触发”。
- 产品需要计划任务或入队请求的 dedupe key。

不适合放在这里的内容：

- 某个 task 的业务 payload/output 和业务逻辑。
- 产品旁表（归属、锁）的 SQL：它们在 `enqueue_in` / `on_finished_in` 所在的同一个事务里由产品写。
- 管理端 task API 和任务审计。

## Cargo feature

```toml
[dependencies]
aster_forge_tasks = { git = "https://github.com/AsterCommunity/AsterForge" }
```

可选 feature：

- `openapi`：给 step/status 等类型派生 OpenAPI schema。
- `runtime`：启用 `TaskConsumer`、`BackgroundTasks` 和 periodic task。
- `runtime-component`：启用 `BackgroundTaskComponent`（后台任务组和 `TaskConsumer` 作为一个 runtime component，#604、#607），并自动启用 `runtime`。
- `store`：`aster_forge_scheduled_tasks`、`aster_forge_tasks` 和 `aster_forge_task_lanes` 表（RFC 0001，这个 crate 拥有）：`ScheduledTaskDbStore` 与 `TaskStore`（都是 `ForgeStore`）、`ScheduledTaskStoreError`、`TaskStoreError`、`DOMAIN`，产品面向的任务 API（`TaskQueue`、`TaskHandler`、`TaskContext`、`TaskConsumers` 等，见下文「产品 API」），以及跑在它和 runtime lease 表上的 leased scheduled runtime（`LeasedScheduledRuntimeConfig`），自动启用 `runtime-component` 和 `aster_forge_runtime/store`。只读写表、不跑 migration 的运行时只开这个。
- `migrations`：表的 Forge migration 集合 `migrations()` 和旧表导入 `legacy`（冻结的 `scheduled_tasks` builder 与 `legacy::import(renames)`；产品 `background_tasks` 表的 `legacy::import_tasks`，#695），自动启用 `store`。只开 `store` 时依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`。
- `store` 和 `migrations` 都不选数据库 TLS 后端：产品在 `aster_forge_db` 上选一次。
- `test-support`（隐含 `store`，仅测试用，只在 `[dev-dependencies]` 里开；`database-container-tests` 隐含它）：`ScheduledTaskDbStore::find(&key)` 返回 `ScheduledTaskSnapshot`（`display_name`、`next_run_at`、行上持有的 `claim`（与 claim 返回的 `ScheduledTaskClaim` 相同，续期后 `claim_expires_at` 前移；完成或释放后为 `None`）、`last_claimed_at`、`last_finished_at`），产品测试据此观察运行时是否执行了任务，不必用 SQL 读表；`ScheduledTaskDbStore::record_run(entry, outcome)` 走 store 自己的 ensure、claim、complete 记录一次运行（开始和结束都是 store 的读数，下次一秒后到期），之后 `statuses()` 和 `events()` 读到的和真实运行一样，代替测试里手写的 ensure → claim → complete；任务还没到期或被别人 claim 着时返回 `FencedWrite::Fenced`，什么都不记（#819）；`TaskWakeup::observe()` 返回 `WakeObserver`，产品测试据此断言自己的代码唤醒了消费者；`TaskConsumers::run_due()` 在测试里把到期任务一次跑完并返回逐次的 `DispatchStats`；`testing` 模块导出 `run_task_consumer`、`TaskConsumerReport` 与 `task_token_temp_dir`，`TaskQueue::context_for_test` 给产品测试构造一个 `TaskContext`。`TaskRuntimeStatus::unstarted()`（及 `Default`）在所有构建里可用。它同时启用 `aster_forge_db/test-support`，release profile 构建会被其 build script 拒绝。

## 模块地图

源码按三个领域分组；模块都是私有的，下面的 API 都从 crate 根导出（`aster_forge_tasks::X`）。

持久任务队列（`queue/`，Forge 拥有的任务表，#695）：

- `queue::kind`：`TaskKind`、`TaskKindName`、`TaskLaneName`（编译期校验的 wire 名）。kind 名是用 `.` 连起来的一段或多段（每段小写字母开头，之后是小写字母、数字和 `_`，总长不超过 64 字节）：产品自己的 kind 是一段（`texture_preview_generate`），Forge 领域的 kind 用反向域名（`com.astercosm.forge.auth.account_purge`），不会和产品的撞名；lane 名仍是一段。
- `queue::handle`、`queue::new_task`、`queue::view`：`TaskQueue`、`NewTask<K>`、`TaskView`、`TaskFilter`、`TaskEntry`、`Enqueued`、`CancelOutcome`、`RetryOutcome`（feature `store`）。
- `queue::handler`、`queue::context`：`TaskHandler`、`TaskRun`、`TaskEnd`、`TaskFailure`、`TaskStop`、`TaskContext`、`TaskProgress`（feature `store`）。
- `queue::lane`、`queue::metrics`：`TaskConsumers`、`TaskLaneSettings`、`LaneLimits`、`PollIntervals`、`TaskRunConfig`（feature `store`）；`TaskMetricsRecorder`、`TaskMetric`。
- `queue::lifecycle`：任务生命周期状态机 `TaskState::next`，见下文「Forge 拥有的任务表」。
- `queue::store`：`aster_forge_tasks` / `aster_forge_task_lanes` 表和 `TaskStore`（feature `store`）。
- `queue::consumer`：`TaskConsumer`、`TaskConsumerConfig`、`TaskRuntimeStatus`；runner 本身是 crate 私有的，由 `BackgroundTaskComponent::consumer` 运行（`runtime` feature）。mail outbox 也跑在它上面。
- `queue::dispatch`：runner 的计数 `DispatchStats`、`TaskDispatchOutcome`。
- `queue::ensure`：`TaskStatus`、`EnsuredTask`。
- `queue::lease`：`LeaseTtl`。
- `queue::retry`：`TaskRetryClass` 和默认 retry delay。
- `queue::steps`：task step 状态。

定时运行时任务（`scheduled/`，`aster_forge_scheduled_tasks` 目录表）：

- `scheduled::dedupe`：`scheduled_task_dedupe_key(...)`，返回共享的 `aster_forge_utils::idempotency_key::IdempotencyKey`。
- `scheduled::schedule`：`LeasedScheduledRuntimeConfig`、`ScheduledRuntimeTaskGroup`（feature `store`）。scheduled task 的存储 trait 是 crate 私有的（#640）：唯一的实现是 `ScheduledTaskDbStore`，它的 ensure / claim / renew / release / complete 都是自己的方法。
- `scheduled::key`：`ScheduledTaskKey`、`ScheduledTaskName`。
- `scheduled::store`：见下文「Scheduled task 表」（feature `store`）。

领域的 migration 集合（`migrations`，feature `migrations`）在 crate 根：三个表的冻结 entry 和旧表导入 `legacy`。

进程里跑任务的部分（`runtime/`）：

- `runtime::loops`：`run_periodic_task`、`BackgroundTasks`。需要 `runtime` feature。
- `runtime::component`：`BackgroundTaskComponent`（`runtime-component` feature）。
- `runtime::wakeup`：`TaskWakeup`（`runtime` feature）。
- `runtime::temp`：任务临时目录布局（`temp_root: &Path`）：`task_temp_dir(temp_root, task_id)`（`<temp_root>/tasks/<task_id>`）和
  `cleanup_task_temp_dir_for_task(temp_root, task_id)`（best-effort，不返回错误）。每次尝试的目录
  （`<temp_root>/tasks/<task_id>/<processing_token>`）是 `TaskContext::temp_dir()`，消费者在尝试结束后删除它，任务结束后
  删除整个任务目录。通用的 best-effort 清理（`cleanup_temp_dir`、`cleanup_runtime_temp_root`）直接用 `aster_forge_utils::fs`。

## Forge 拥有的任务表（#695）

队列表从产品搬进 Forge：`aster_forge_tasks`（每个任务一行）和 `aster_forge_task_lanes`（每个 lane 一行，claim 锁它来串行化集群配额），entry 为 `com.astercosm.forge.tasks/m20261211_000001_tasks`、`m20261211_000002_task_lanes`。产品不直接用 `TaskStore`：它通过下文「产品 API」的 `TaskQueue` 和 lane 消费者调用执行器。旧的产品 trait（`ClaimedTaskExecutionStore`、`TaskClaimStore`、`BackgroundTaskSpec` 等）已删除，没有兼容层。

### 生命周期状态机

`TaskState { phase: TaskPhase, token: ProcessingToken, attempts }` 是一个任务被转移读取的全部存储维度；`TaskPhase` 让「只有 `Processing`/`Canceling` 有 lease、只有结束态有完成时间」不可表示为别的组合。唯一的转移函数是纯函数 `TaskState::next(&TaskEvent, now) -> TaskTransition`（`Applied { state, effects }`、`Purged`、`Refused(TaskRefusal)`）。

| Event | From → To | Refused |
| --- | --- | --- |
| `Claim { lease_ttl }` | `Pending`/`Retry` 到期 → `Processing`，token + 1；lease 已结束的 `Processing`/`Canceling` → 同一 phase，token + 1（不计 attempt） | `NotDue`、`Leased`、`Finished`、`TokenExhausted` |
| `Heartbeat` | `Processing` / `Canceling` → 同一 phase，续 lease（没停下的 handler 保住 lease） | `Stale` / `Finished` |
| `Progress` | `Processing` → `Processing`，续 lease | `Canceling` 时 `CancellationRequested`；否则 `Stale` / `Finished` |
| `Succeed` | `Processing` → `Succeeded` | 同 `Heartbeat` |
| `Fail { class, max_attempts, retry_delay }` | `Processing` → `Retry`（`Auto` 且 attempts + 1 < max），否则 `Failed`；attempts + 1 | 同 `Heartbeat` |
| `Release` | `Processing` → `Retry` 立即到期，不计 attempt | 同 `Heartbeat`（release 不会抹掉取消请求） |
| `AcknowledgeCancel` | `Canceling` → `Canceled` | `Processing` 时 `NotRequested`；否则 `Stale` / `Finished` |
| `FinishFailed { max_attempts, retry_delay }` | 结束事务里 `on_finished_in` 出错回滚后：`Processing` → `Retry`，`Canceling` → `Canceling`（延迟后可认领）；attempts + 1；达到预算时由 effects 的 `TaskQuarantine::SetAside` 搁置 | `Stale` / `Finished` |
| `RequestCancel` | `Processing` → `Canceling`；`Pending`/`Retry` → `Canceling`，lease 时间就是请求时间（立刻可认领，由消费者结束） | `AlreadyRequested`、`Finished` |
| `ManualRetry` | `Failed`（`Manual`）→ `Pending`，attempts 归零；因结束失败被搁置的任务（`TaskState::set_aside`）：`Retry` → 立刻到期的 `Retry`，`Canceling` → 立刻可认领的 `Canceling`，attempts 归零，标记清掉 | `NotRetryable`、`NotFailed` |
| `Purge { finished_before }` | 在边界前结束的任务 → 删除 | `Retained` |

不变量（`queue/lifecycle/tests.rs` 对每个 phase × event 以及从排队任务出发深度 8 的每条序列检查）：过期 token 不改任何东西；结束态只接受 `ManualRetry` 和 `Purge`；`Canceling` 只接受确认和 reclaim，取消请求不会丢；lease 时间存在当且仅当 `Processing`/`Canceling`；只有 `Claim` 改 token 且恰好 + 1；attempts 只由 `Fail` 和 `FinishFailed` 增加、只由 `ManualRetry` 归零；只有 `FinishFailed` 会搁置任务，且恰好在 attempts 达到预算那一次；`Retry` 只来自自动类且未用完预算；每个 `outcome: Some(_)` 都落在结束态。

### 执行器与存储

`TaskStore`（feature `store`）用 `TaskStore::connect(&ready, instance)` 从 `ForgeReady` 构造（`instance` 是进程的 `RuntimeId`，claim 写进 `claimed_by` 给运维看）。表的文本列都用 #713 的尺寸档 helper：JSON 列和失败消息是 `ddl::large_text`（MySQL 上 `mediumtext`），名字、状态文本、错误码是 `ddl::short_text`。`MySQL` 上 store 要求 `max_allowed_packet` 至少 16 MiB（一次写入最多带三个 4 MiB 的 JSON 值，服务器默认 64 MiB）。唯一的写入路径是执行器：锁任务行（`one_for_update`）→ 锁后读时钟（D1）→ `next` → 按 id 一条 `UPDATE` 写回（purge 是一条 `DELETE`），不回读（#211）。按 id 施加的变更里没有 `Claim`：只有 lane 的 claim 在 lane 锁和配额之内构造 `Claim`，crate 外也调不到执行器（`TaskStore` 文档里有 `compile_fail` 示例）。

每次转移在同一条语句里写本次运行的列：成功写最终进度、steps、saved state 和结果，并清掉之前尝试留下的 `error_code` / `last_error`；失败写 steps（当前 step 标为失败）、错误码和消息（消息按字节截到 65,535，在字符边界截断），清掉进度文本；release 和确认取消清掉进度文本；所有结束 lease 的转移都清掉 `processing_started_at` 和 `last_heartbeat_at`（`claimed_by` 留给运维）；运维重试从头开始一次运行：`progress_current`、`started_at`、进度文本、结果和错误都清空，kind 有 steps 时写回初始 steps。

claim 先锁 lane 行，锁后读时钟，统计该 lane 各 kind 仍持有有效 lease 的任务作为集群配额占用，再按 `(next_run_at, id)` 的 keyset 分页只读候选的 id（翻页在 SQL 里比较上一行的 key 和 id，不解码任何时间、不绑定 id 列表），逐个 `SKIP LOCKED` 加锁、单独解码这一行，再走 `Claim`（claim 和 purge 共用同一个候选遍历）；整个 claim 事务遇到死锁或序列化失败会重跑。lane 行不存在时 claim 不在自己的事务里插入它（这样每次 claim 的第一条语句都是一次不写任何东西的加锁读，空闲轮询就只有这一条；在 claim 里用 `ensure_locked` 确保 lane 行，每次轮询都会多一条 upsert，它会更新找到的那一行，PostgreSQL 上每次都写一个新的行版本），而是结束事务、用一个独立的短事务确保 lane 行（`ensure_lane`），再重跑 claim；空闲轮询只有一次加锁读，不写任何东西。SQLite 上写事务以 `BEGIN IMMEDIATE` 开始，第一条语句之前就拿到整个数据库的写锁，空闲轮询本会挡住其他连接和进程的写入，所以 lane 的 claim 和取消的 claim 都先在事务外读一次有没有可拿的任务（同样的筛选，排除被隔离的行），没有就直接返回，空闲轮询只有这一次读、不拿写锁（#809）；有才进入加锁的 claim 事务。正确性仍只来自加锁的 claim：读漏的任务等下一次轮询，读到但开事务前已被拿走的任务 claim 不到任何东西。lane 行因此在 SQLite 上只在有任务到期时才由 claim 建立。PostgreSQL 和 MySQL 上 claim 的第一条语句只锁一行，不做这次读。被别的事务持有的行和 lifecycle 拒绝的行跳过且不占名额（每次 claim 或 purge 逐行检查，最多跳过 256 行）。加锁后解码失败的行被**隔离**（quarantine）：在同一事务里只按 id 写它自己的 `quarantined_at` 列（这条 `UPDATE` 不需要别的列能解码），之后 claim 和 purge 的候选都排除它（加锁读时再确认一次标记），所以坏行只花一次加锁和一次写入，不占跳过名额；每次 claim 或 purge 最多隔离 1024 行。对坏行的正确处理只靠隔离，候选查询没有任何"能否解码"的 SQL 条件。解码失败包括：lifecycle 不认识的值（未知 status、attempt 数不在 `0..=i32::MAX`、未知的重试决定、终态行没有 `finished_at`、排队或持有中的行 token 已是 `i64::MAX`、lease 晚于 `updated_at` 加最长 lease），以及驱动读不出来的值（SQLite 上超过 `i32::MAX` 的 int、`'2024-01-01'` 这类时间文本、BLOB 或非 UTF-8 文本、整数列里的 REAL，非严格 `sql_mode` 下写入的 MySQL 零日期，PostgreSQL 的 `infinity` 和超出 chrono 范围的年份），后者由 `aster_forge_db::is_row_decode_failure` 和连接/语句错误区分开。集群配额只统计没被隔离、lease 未过期且不晚于"现在加最长 lease"的任务；lease 更远的行会成为候选、解码失败后被隔离，不会永久占着名额。执行器（`apply`、`apply_in`）和 fence（`fence_in`）遇到这样的行只返回 `CorruptRow`，什么都不写，由下一次遇到它的 claim 或 purge 隔离。规则是：claim 或 purge 遇到一个未标记、解码失败的行就隔离它；标记一直保留到 reconcile 的重查能解码它为止；修好后又坏掉的行会再次被隔离。reconcile（`TaskStore::reconcile`，队列 upkeep 每次运行都执行的一步，#706）对账：先重新解码这个 namespace 最多 256 个被隔离的行（按 id 分批轮转，到末尾回到开头），能解码的清掉标记，运维原地修好的行在下一次 reconcile（被隔离的行多于一批时是之后几次）后就能被 claim，不用重启；再统计这个 namespace 被隔离的行数（`(namespace, quarantined_at)` 索引）。WARN 只有一条路径：claim 或 purge 隔离了行时记一条（带行数），reconcile 的统计只对本进程还没报过的行（例如重启前隔离的）记 WARN，降到 0 时记 INFO，各 namespace 互不影响；重查或统计失败时这次 upkeep 运行以 code `quarantine` 失败。队列 upkeep 不管保留期多长每次都跑 reconcile，修好的行由它放回。已接受的限制：claim 和 purge 都碰不到的坏行（终态但没有 `finished_at`、`next_run_at` 在极远的将来、未知 status）不会被隔离或计数，只在列表里作为 `TaskEntry::Undecodable(id)` 可见。`TaskQueue::ensure` 读到的该 target 最新行、以及 dedupe key 冲突时读到的持有行如果解码失败（驱动读不出或 lifecycle 拒绝），调用返回 `TaskStoreError::CorruptRow` 并点名该行（`column` 说明是哪个 lifecycle 值，驱动读不出为 `None`），**不会**隔离它：ensure 或入队对该 target / key 会一直返回同一个错误，直到运维修复或删掉该行（修好后下一次调用即恢复），其他 target 和 kind 不受影响。`find` 对坏行返回 `CorruptRow`；列表在一个只读快照里读总数和一页，读不出的行在原位置作为 `TaskEntry::Undecodable(id)`，不会整页失败；一页最多 `TASK_LIST_LIMIT_CEILING`（1000）条，这只是防溢出的上限，产品用自己更小的 limit（Drive 的 `task_list_max_limit` 设置，范围 1..=1000；Ygg 的 100）。

产品事务里的 fence（`fence_in`）在锁住的任务行上检查 token、`Processing` 和锁后时钟下 lease 未结束；行锁让其他 claim、结果和取消都等到产品事务结束，所以产品写入只在 worker 仍持有任务时提交。

锁顺序：lane 行先于任务行，任务行先于产品事务里碰的产品行。

`TaskStoreError`：`InvalidEntry { field: TaskField, problem: TaskFieldProblem }`（空的 display name；空或超过 191 字符的 dedupe key / target / subject；payload、输出、saved state 或 steps 超过 4 MiB 时为 `TooLarge`，在任何语句之前拒绝；名字、状态文本、错误码和失败消息经 `aster_forge_utils::text::FreeText` 按列截断、NUL 换成 U+FFFD，不拒绝）、`Clock`、`AfterInsert`（行已写入但打时间戳失败，回滚）、`CorruptRow { id, column }`（`column` 为 `None` 时是驱动读不出的值）、`Database`。

### 旧表导入

`legacy::import_tasks(manager, &LegacyTaskTable { table: "background_tasks", namespace, subject })` 在产品 migration 里调用（排在 Forge migration 之后）：一个事务里 `INSERT ... SELECT` 复制所有不在 Forge 表里的任务，保留 id、token、status、attempts、steps、`runtime_json`（→ `state_json`）、结果和时间；`failed` 行的 `failure_can_retry` 变成 `manual` / `never`；只有 `processing`/`canceling` 保留 lease（没有 lease 的立刻可被 reclaim）；结束态缺完成时间时用 `updated_at`；`target` 留空（升级后第一次 ensure 可能多排一个任务）；`subject` 取 `SubjectColumn` 列表里第一个非 `NULL` 的列加前缀（Drive：`team:` 优先于 `user:`；Ygg：`user:`）。定时任务的运行历史（kind `system_runtime`）不导入。核对插入行数，不符就回滚；`PostgreSQL` 上序列推进到最大 id 之后。旧表保留，由产品自己的 migration 把 `creator_user_id` 等归属列复制进它的侧表、把外键改指 `aster_forge_tasks.id`（`ON DELETE CASCADE`）之后再删。某个旧任务的 id 已被另一个 namespace 的任务占用时，在写入任何东西之前以 `LegacyImportError::Conflicts`（key `id`）拒绝。`PostgreSQL` 的序列只会前进：`GREATEST(最大 id + 1, nextval)`，重跑不会把序列拨回到已经发出去的 id。可重复执行：重跑全部计为 `already_present`，旧表删掉后为 `NoLegacyTable`。

## 产品 API

### kind 和 handler

```rust
struct TexturePreview { state: AppState }

impl TaskKind for TexturePreview {
    const KIND: TaskKindName = TaskKindName::new("texture_preview_generate");
    type Payload = PreviewPayload;
    type Output = PreviewOutput;
}

impl TaskHandler for TexturePreview {
    const LANE: TaskLaneName = FALLBACK;
    const MAX_ATTEMPTS: NonZeroU32 = THREE;
    type Error = AsterError; // From<TaskStop>
    async fn run(&self, task: TaskRun<'_, PreviewPayload>, ctx: &TaskContext) -> Result<PreviewOutput, AsterError> {
        ctx.ensure_active()?;
        generate(&self.state, task.payload()).await
    }
    fn failure(&self, error: &AsterError) -> TaskFailure { /* 重试类别、稳定 code、运维文本 */ }
}
```

`TaskKind` 只描述存储（wire 名、steps、payload、output），入队和解码用它；`TaskHandler` 描述怎么跑：必填 `LANE` 和 `run`，`MAX_ATTEMPTS`（关联常量，默认 1，#830：管理页显示“第 2 次，共 3 次”时按类型读 `K::MAX_ATTEMPTS`，不需要 handler 实例，也不用另存一份）、`failure`（默认 `Manual`、code `failed`）、`on_finished_in`（默认什么都不做）有默认值。handler 是持有产品状态的值。Forge 在 `run` 之前解码 payload（解码失败：永久失败，code `payload`），`Ok` 时写 output，`run` panic 时按 `Manual` 失败（code `panic`）。

**至少执行一次，不是恰好一次**：lease 丢失、结束 hook 失败、结果提交前崩溃都会让同一个任务的 handler 再跑一次。副作用要幂等，或者放进 `on_finished_in` 和结果一起提交。

### 队列句柄

```rust
let tasks = TaskQueue::new(TaskStore::connect(&ready, instance)?, NAMESPACE);
tasks.enqueue_in(txn, NewTask::<ArchiveCompress>::new(name, payload).dedupe(key).subject(s)).await?; // Enqueued::{Created, Deduplicated}
tasks.ensure(NewTask::<TexturePreview>::new(name, payload).target(t)).await?;                        // EnsuredTask
tasks.ensure_in(txn, NewTask::<TexturePreview>::new(name, payload).target(t)).await?;                // 事务内 ensure
tasks.cancel_in(txn, id).await?;   // CancelOutcome::{Requested, AlreadyRequested, Finished, NotFound}
tasks.retry_in(txn, id).await?;    // RetryOutcome::{Requeued, NotFailed, NotRetryable, NotFound}
tasks.find(id).await?;             // Option<TaskView>
tasks.find_in(txn, id).await?;     // 事务内读
tasks.matches_in(txn, &filter, &ids).await?; // bool，事务内存在性
tasks.list(&filter, limit, cursor.as_ref()).await?;     // limit: PageLimit; CursorPage<TaskEntry, IdCursor>
tasks.count(&filter).await?;                            // u64
tasks.purge_finished_before(&filter, finished_before, limit).await?; // 删除数
tasks.wake();
tasks.wakeup();                    // &TaskWakeup，给自定义 TaskConsumer
```

- `*_in` 在产品事务里运行：产品的检查和旁表写入（归属、作用域锁）与任务一起提交或回滚。`ensure_in` 和 `ensure` 做同一个决定（active 保留、failed 报告、其余入队），但不自己开事务也不唤醒，产品提交后调用 `wake()`。`find_in` 和 `matches_in` 在调用方事务里读，`SQLite` 上不会等持有写连接的自己；`matches_in(txn, &filter, ids)` 是一次只取 id 的 `LIMIT 1` 存在性查询（不解码行，所以无法解码的行也算匹配），可选的 id 列表由 Forge 按后端绑定参数上限分块。
- **唤醒**：`enqueue_in`、`retry_in`、`cancel_in` 不知道产品事务何时提交，产品在提交后调用 `tasks.wake()`：提交后直接调，或者在产品自己的 `TransactionEffects` 里 Committed 或 Unknown 时调（多唤醒一次无害）。`ensure` 自己提交、自己唤醒；Forge 自己提交的转移（重新排队、release）按生命周期的 `TaskNotify` 唤醒。`wake()` 只唤醒本进程的消费者，其他实例在下一次轮询时发现任务；漏掉唤醒最多多出空闲轮询间隔（`PollIntervals::idle_max`）的延迟，不影响正确性。
- **列表**：`TaskFilter { kind, statuses, subject }`，`kind` 是 `TaskKindFilter::{Any, Only(TaskKindName), Nothing}`（`Nothing` 的产品未知 kind 在 list/count/matches_in/purge 里都匹配不到任何任务），id 新到旧，`limit` 是 `aster_forge_api::PageLimit`（超过 1000 时截到 1000，页的 `limit` 报的是截过的值），总数和这一页在同一个只读快照里读；解码失败的行在原位置作为 `TaskEntry::Undecodable(id)`，不会被藏起来。`count(&filter)` 是同一个筛选、同一个 namespace 的一条 `COUNT(*)`，给概览页的计数（排队几个、运行几个），不用为了总数读一页（#831）。
- **清理**：`purge_finished_before(&filter, finished_before, limit)` 按调用方给的截止时刻删除结束早于它的任务（严格小于），`filter.statuses` 为空表示全部已结束状态，否则只能含已结束状态，出现未结束状态就返回 `TaskStoreError::NonFinishedPurgeStatus { status }` 且不删任何行；`kind = Nothing` 不删任何行。只删除，给运维的清理用；按保留期定期清理和隔离行的重查由队列 upkeep（`TaskQueue::upkeep`）负责。
- **取消**：只有一条结束路径。排队中的任务也只是写成 cancel-requested（`Canceling`），由每个队列一个的取消消费者认领后，不跑 handler，直接在写 `Canceled` 的事务里跑 `on_finished_in(TaskEnd::Canceled)`；它不占任何 lane 的配额，暂停或占满的 lane 不会让任务一直停在 `Canceling`。运行中的任务在下一次写入或心跳时停下，同样结束。代价：UI 会短暂显示 cancel requested。部署纪律：从所有实例移除某个 kind 的最后一个 handler 之前，先停止向它入队，并把该 kind 所有未结束的任务（`Pending`、`Canceling` 和运行中的）处理完；或者在移除后禁止再对该 kind 的任务发起取消请求。取消消费者只认当前注册表里的 kind，`purge_finished` 也只删终态行，所以没有实例注册该 kind 后，不仅遗留的 `Canceling` 行不会被认领或清理（管理页一直显示取消中），之后从 `Pending` 转为 `Canceling` 的任务也同样无人认领，只能重新注册 handler 或人工修数据库。
- **重新放回**：被搁置的任务（结束失败用完 attempt）由运维的 `retry_in` 放回（`TaskEvent::ManualRetry` 读到 `TaskState::set_aside`：清掉标记，attempts 归零，立刻可认领）；没被搁置的排队或取消中任务的 `retry_in` 什么都不改。
- **视图**：`TaskView` 除 `lifecycle()` 外直接给出 `status()`、`is_terminal()`、`attempt_count()`、`lease_expires_at()`。`find`/`find_in` 遇到无法解码的行返回 `TaskStoreError::CorruptRow`（单个结果没有列表的位置放 `TaskEntry::Undecodable`）。

### 运行中：TaskContext

`ensure_active()`、`stop_requested()`、`sleep_or_stop(d)`、`progress(TaskProgress { current, total, text, steps })`、`save_state(&T)`、`rename(name)`、`fence_in(txn)`、`temp_dir()`、`task_id()`。每次写入都会续 lease，worker 不再持有任务时返回 `TaskStop`：

| `TaskStop` | 含义 | Forge 之后做什么 |
| --- | --- | --- |
| `LeaseLost` | 另一个 worker 可能已经持有任务 | 什么都不写 |
| `RenewalTimedOut` | 心跳没能按时续上 lease | 什么都不写，lease 过期后重新认领 |
| `Unconfirmed` | `fence_in` 遇到数据库错误，无法确认 worker 仍持有任务：产品不得提交被 fence 的事务 | 什么都不写，lease 过期后重新认领 |
| `Shutdown` | 进程关机 | release，不计 attempt |
| `CancellationRequested` | 请求了取消 | 结束为 `Canceled`（含 hook） |
| `InvalidState` | `save_state` 的值序列化失败（或 steps / state 超过任务能存的大小）：产品 bug | 这次尝试失败，code `state`，不管 handler 返回什么 |

写入时数据库的暂时性故障不是 handler 的错误：按心跳失败处理（同一次故障第一次 WARN，之后 DEBUG），handler 继续，由续租期限兜底；所以 `save_state` 在暂时性故障后返回 `Ok` 不代表已经保存。心跳一直续租到 handler 返回，不管它被告知了哪种停止：没停下的 handler 保住自己的 lease，不会有第二个 worker 在旁边跑同一个任务；只有 lease 已经没了（`LeaseLost`、`RenewalTimedOut`、`Unconfirmed`）心跳才提前结束。续租期限 `LeaseTtl::renewal_timeout` = lease 减去心跳间隔（至少 1 秒，下限 1 秒）：除了一秒的 lease 之外都严格小于 lease；一秒 lease（心跳至多半秒）是边界，续租期限等于 lease，worker 放弃与过期同一时刻（计时器延迟还可能更晚），此时由 token fence 拒绝被接管 worker 的所有写入，而不是靠续租期限先放弃。`fence_in(txn)` 在产品事务里锁住任务行并检查 token、`Processing` 和 lease，行锁一直持有到产品事务结束（先锁任务行，再锁产品行）。

### 结束和 on_finished_in

结果（成功、最终失败、取消）和 kind 的 `on_finished_in(txn, &view, TaskEnd)` 在同一个事务里提交。死锁、序列化失败，以及 kind 归为自动重试（`TaskRetryClass::Auto`）的 hook 错误，会在 deadlock 预算内把整个结束事务重跑，不计任何东西。其他 hook 错误（或 hook panic，code `panic`）让整个事务回滚，这次尝试算一次失败（`FinishFailed`）：另开一个事务记录 hook 的错误，按重试退避重新排队（cancel-requested 的任务下次认领时直接再走结束步骤）；attempts 用完时任务被搁置（`quarantined_at`，`quarantined_for = 'finish'`）：认领跳过它、purge 不删它、reconcile 的重查不放回它，列表里照样能看到（`TaskView::quarantined_at()`），在运维用 `retry_in` 放回之前 hook 不再运行。成功后 hook 失败也走同一条路径，handler 会再跑一次。一次结束最多把 hook 跑四次（第一次加 deadlock 预算内的三次重跑），只有提交的那个事务里的写入算数。

### lane 消费者

```rust
let component = tasks
    .consumers(TaskRunConfig { lease_ttl, heartbeat, temp_root, shutdown }, settings) // settings: impl TaskLaneSettings
    .lane(FALLBACK)
    .handler(TexturePreview { state: state.clone() })
    .metrics(Arc::new(TaskQueueMetrics::new(recorder)))  // aster_forge_metrics，feature `tasks`
    .component(BackgroundTaskComponent::new(BACKGROUND_TASKS_COMPONENT))?;
```

每个 lane 一个消费者，外加每个队列一个结束取消的消费者（`task_cancellations`，不占 lane 配额），都跑在 Forge 的 consumer runner 上。`TaskLaneSettings` 一个实现覆盖所有 lane，每次轮询前读取：`limits(lane) -> LaneLimits { local, cluster }`、`poll() -> PollIntervals { interval, idle_max }`；配置热更新在下一次轮询生效（Drive 读它的 runtime config；常量上限的产品写一个返回常量的实现）。`component` 拒绝接线错误，产品应拒绝启动：handler 的 lane 没加（`LaneUndeclared`）、同一个 kind 加了两次（`KindRegisteredTwice`）、lane 上没有 handler（`LaneUnused`）、心跳慢于半个 lease（`HeartbeatTooSlow`）。重试延迟是 `default_task_retry_delay_secs(attempt)`。

`TaskMetricsRecorder` 收到 handler 开始/结束（`aster.task.handler.*`）、每次尝试的结束状态（`aster.task.transitions`、`aster.task.retries`）、接管 lease 已结束的任务（`aster.task.lease.takeovers`）和积压（`aster.task.pending`、`aster.task.pending.oldest_age`，每个轮询间隔最多读一次）。

### 唤醒的实现

`TaskWakeup` 是进程内的合并广播：每个 runner 在启动 claim 前独立订阅，没在等待时也保留未读变化，claim I/O 期间不丢通知，重复通知合并。新订阅不会重放旧通知；runner 每次启动必做 claim。它是进程内优化，不是跨进程消息总线；其他进程的写入仍通过有界轮询发现。

## Runtime worker

`BackgroundTasks` 管理 tokio task handles 和 shutdown token。产品 runtime 层接入用 `run_periodic_task`、
`TaskConsumer`（交给 `BackgroundTaskComponent::consumer`）和 `LeasedScheduledRuntimeConfig`。
它们之下的零件（dispatch 退避、scheduled runner、heartbeat loop、jitter 计算）是 crate 私有的；
`run_dispatch_worker`、`run_leased_background_tasks`、`dispatch_lanes` 和 `boxed_task_future` 已删除，没有产品调用
（API 审计，#604）。产品测试用 `TaskConsumers::run_due()`（`test-support`）把到期任务一次跑完并返回 `DispatchStats`（`claimed` 与各结果计数）；生产的关机不这样排空，
而是由组件的关机阶段停止 claim、等运行中的任务结束并 join。

接入时注意：

- `BACKGROUND_TASKS_COMPONENT` 是稳定组件名，默认 API 可用，方便 database、mail、audit 这类 crate 声明 shutdown 依赖而不启用 runtime worker。
- `BackgroundTasks`、`run_periodic_task` 和 leased scheduled runtime 需要 `runtime` feature；`BackgroundTaskComponent` 需要 `runtime-component` feature。
- 一个组件一个名字：`BackgroundTaskComponent::new(name)`，再链式加 `.spawn(|stop| tasks)`（产品 worker，可多次）、
  `.consumer(consumer, config)`（可多次）和 `.after_service()`。旧的四个
  `background_task_component*` 构造器及其四个类型已删除（#607）。
- 注册到 `AsterRuntime::builder().component(..)` 时 worker 立即启动，停止 token 是 runtime 的 shutdown token；
  `.after_service()` 换成组件自己的 token，到组件关机阶段才取消，给服务停止期间仍要运行的进程维护任务用。
  某个 `.consumer(..)` 的 `TaskConsumerConfig` 被拒绝时，组件注册必需的 startup phase
  `task_consumer_config` 并在启动时失败（运行时不会启动），且该组件的任何 group（包括其他有效的 worker 和
  consumer）都不生成；因此启动在这个 phase 开始前被取消时，不会留下未 join 的 worker 越过依赖组件的关机阶段
  继续运行。
  产品测试可以把同一个组件 `register_bundle` 进一个 `RuntimeComponentRegistry` 来检查组件图，没有服务，
  worker 在关机阶段停止。
- periodic task 的记录逻辑由产品传入 hook。
- panic outcome 由产品决定如何持久化。
- periodic 和 scheduled 的睡眠时长对零间隔钳到 1 秒下限，防止配置事故让 runner 热 spin、scheduled 版打爆数据库；非零的亚秒间隔不干预（快速测试、内存轮询是合法用法）。
- `BackgroundTasks::shutdown` 会 drain 所有 worker 句柄：panic 退出的 worker 逐条记 `aster_forge_logging::error!`（只带 `task_id` 和 `error_kind = "panic"`；payload 可能是产品文本，只在 DEBUG 转义记录）；被 `abort_all` 取消的 worker 不逐条记日志，但 grace 超时时 shutdown 会记录一次组级 `aster_forge_logging::warn!`。

多实例服务的定时任务都走 `LeasedScheduledRuntimeConfig::run`（见下文「Scheduled Task Catalog」）：它获得
runtime lease 后启动注册的 scheduled task，失去 lease、本地 deadline 到达或进程 shutdown 时按统一规则关闭它们。

## Dedupe Key

runtime lease 能让正常情况下只有一个实例运行 scheduler，但 leader 切换、短暂 split-brain、进程重试或重复提交仍然可能让同一个逻辑任务被创建多次。因此 `aster_forge_tasks` 表在每个 namespace 里有唯一的 nullable dedupe key（`NewTask::dedupe`）：同一个 key 已被存储的任务持有时，`enqueue_in` 返回那个任务（`Enqueued::Deduplicated`），什么都不入队；持有的任务在保留期清理（retention）删掉之前一直占着这个 key。

key 是产品的去重范围决定，不是 Forge 从字段推导出来的：同一个 payload 以后可能需要再跑一次，两个 scope 也可能共享 payload，变更周期（如行的 `updated_at`）常常不在 payload 里。产品传完整的逻辑工作标识（例如 scope + 根对象 + 操作 + 变更周期，或强制清理的 impact digest）；普通可重复的用户任务不设 key。key 的类型是 `aster_forge_utils::idempotency_key::IdempotencyKey`（最多 191 字节、不含空格的可打印 ASCII），列用 `aster_forge_db_migration::ddl::binary_key` 按字节比较。

`scheduled_task_dedupe_key(namespace, task_name, scheduled_at)` 只是 Forge 提供的一个约定格式 helper（`schedule:<namespace>:<task_name>:<RFC 3339 秒级时间>`）：产品把某个计划触发点映射成自己额外入队的 Forge 任务、且同一个 firing 最多只能入队一次时，用它作为 `NewTask::dedupe` 的 key。`LeasedScheduledRuntimeConfig` 下注册的 scheduled task 由 Forge 用 `ScheduledTaskDbStore` claim 每个 firing：正常情况下只有一个 owner，最终结果只记一次；但这不是“body 每次 firing 最多执行一次”的保证——续租连续失败两次后租约到期，另一个 runner 可以接管，而原 body 仍在运行，两次执行可能重叠。所以 body 如果会入队工作或有其他会产生重复副作用的操作，必须自己用 `scheduled_task_dedupe_key`（或自行保证幂等）；Forge 不会替 body 自动套用。namespace 是产品的反向域名 `ReverseDns`（和 `ScheduledTaskKey`、`LeasedScheduledRuntimeConfig` 用的同一个），不接受字符串；任务名含空格、控制字符或非 ASCII 时返回 `IdempotencyKeyError::InvalidCharacter`，总长超过 191 字节时返回 `TooLong`。产品从旧 namespace（`aster_drive`）换成反向域名时，key 的格式不变但值变了：横跨升级的同一次触发会得到不同的 key，可能多插入一行，所以要停掉所有实例再升级。

这层和 task processing lease 不冲突：

```text
dedupe key              -> 防重复创建任务（产品选择 key 和去重范围）
processing_token lease  -> 限定当前 owner 可提交的状态；崩溃后仍可能再次执行
runtime lease           -> 防多个实例同时运行调度器/维护循环
scheduled task claim    -> 防多个实例同时运行同一个计划触发点
```

## 幂等入队：TaskQueue::ensure

请求路径触发后台生成（配合 `202 + Retry-After` 端点）时，同一目标会被反复请求。`TaskQueue::ensure(NewTask::<K>::new(..).target(t))` 在一个自己的事务里固化“查这个 kind 和目标的最新任务 → 按状态派发 → 必要时入队”的契约：

| 最新任务 | 结果 | 入队 |
| --- | --- | --- |
| 无、`Succeeded`、`Canceled` | `Enqueued` | 是 |
| `Pending`、`Processing`、`Canceling`、`Retry` | `AlreadyActive` | 否 |
| `Failed` | `PreviouslyFailed` | 否（运维用 `retry_in` 重试） |
| 入队撞上已结束任务持有的 dedupe key | `DedupeKeyHeld` | 否 |

target 是产品对“同一份工作”的身份定义：哪些业务字段参与身份（例如 blob + processor、file + blob + hash + limit signature）、失败的任务是否阻塞下一次请求，都由产品决定；Forge 不从 kind、payload 或 subject 推导它，也不能替产品判断 payload 里哪些字段只是元数据。入队时 `ensure` 自己唤醒消费者。没有 target 的任务返回 `TaskStoreError::InvalidEntry`。两个并发的首次 ensure 可能都入队（可接受的冗余任务）；加 dedupe key 时其中一个是 `AlreadyActive`。

## Scheduled Task Catalog

`LeasedScheduledRuntimeConfig` 里每个 `group.register(ScheduledTask { .. })` 任务由 Forge 的 scheduled runner（crate 私有）执行，是比普通 `run_periodic_task` 更适合多实例服务的周期任务入口。它会：

- runner 启动时通过 `ScheduledTaskDbStore::ensure_scheduled_task` 确保 catalog row 存在（失败则下一 tick 重试），之后不再每个 tick 都确认（#449）。claim 没拿到时再确认一次：row 被删掉的话（`ScheduledTaskEnsured::Added`）会重新插入，并在同一个 tick 里认领。
- 用 `ScheduledTaskDbStore::claim_scheduled_task` 原子 claim 当前 due firing。
- 只有 claim 成功的进程执行任务体。
- 任务体执行期间，runner 按 claim TTL 的三分之一（下限 10ms）周期性调用 `renew_scheduled_task_claim` 延长 claim。每次成功续约把过期时间推到续约当时的读数加 `claim_ttl`，所以正常情况下任务跑多久都不会被接管；但两次连续续约失败后，第三次续约 tick 落在原过期点（`TTL/3`、`2·TTL/3`、`TTL`），或更晚（迟到的 tick 按 `Delay` 行为顺延），此时另一个实例可以认领并让任务体重叠执行，直到旧任务体结束。完成事务的 fence 保证至多一个实例写入结果（旧任务体完成时返回 `Fenced`，什么都不写）。
- 任务体返回 `ScheduledRunOutcome`（`Idle` / `Worked { summary }` / `Degraded { code, text }` / `Failed { code, text }`；`Degraded` 是跑完了但发现系统降级（例如健康检查有组件部分可用），和 `Failed` 一样算一次失败，只是严重程度不同；panic 记为 `Failed { code: "panic", text: "the task panicked" }`，payload 不存），runner 用 `complete_scheduled_task` 把它连同运行时间交给 store：同一个事务里更新任务的运行状态、追加事件、推进 `next_run_at`（store 完成时的读数加上**运行之后读到的** interval）并释放 claim。interval 每次运行读一次，夹在 1 秒到一年之间，runner 睡眠和 completion 用同一个值：零间隔不会让 firing 立刻再被认领，过大的值不会让每次 completion 都溢出。
- 如果进程在执行中崩溃，续约随之停止，其他进程会在 `claim_ttl` 过期后重新 claim——崩溃恢复语义不变。

续约循环的错误语义和后台任务 heartbeat 对齐：

- `FencedWrite::Fenced` 表示 ownership 谓词（task id + owner id + claim 时间戳）不再匹配，即 firing 已被其他 runtime 认领，续约循环停止；任务体不会被中止，`complete_scheduled_task` 的 ownership 检查仍然是最后防线。
- `Err(_)` 视为瞬时存储错误，记录 warn 后下一 tick 重试。
- 续约失败永远不中止任务体——产品任务体跑到一半被强制取消可能比偶发重复执行更危险。

`ScheduledTaskDbStore` 的续约只更新 `claim_expires_at`/`updated_at`，且谓词与 completion 相同：其他 runtime 已认领的 firing（新 owner 或更新的 `last_claimed_at`）无法被续约"复活"。过期但无人争抢的 row 可以被原 owner 续约续上，避免 DB 瞬时故障恢复后 firing 被重复执行。

产品 runtime 侧用 `LeasedScheduledRuntimeConfig::new(...).run(...)`。这个入口同时承接：

- process-level runtime lease；
- 以进程的 runtime id（`aster_forge_utils::id::RuntimeId`，产品在启动时 `RuntimeId::generate()` 生成一次，同一个值也交给 mail outbox）持有 lease 和每个 scheduled task claim；
- scheduled task catalog store 和 claim TTL（默认 2 分钟）。在启动路径上调用 `claim_ttl(Duration)`，只接受 **1 秒至 366 天，含两端**。更短（含零）返回 `TaskCoreError::ScheduledClaimTtlTooShort`，更长（含 `Duration::MAX`）返回 `TaskCoreError::ScheduledClaimTtlTooLong { max_secs: 31_622_400 }`，不截断。上限取最长调度间隔，限制的是崩溃后其他实例等待接管的时间，不是任务体的运行时长。它不是数据库的时间上限：每次 claim / renew 仍按 store 当次读数加上向上取整到微秒的 TTL，超过 `LATEST_STORABLE` 时返回 `ScheduledTaskStoreError::ClaimExpiryOverflow`，不写入；
- 每次运行的结果：任务的运行状态和事件（见下文「运行状态」），产品不再写记录 hook 和 panic 映射；
- 失去 lease、本地 deadline 到达或进程 shutdown 时整组关闭（`RuntimeLeaseConfig::safety_margin(...)` 调整 deadline 余量，默认 TTL 的 1/5）。

`LeasedScheduledRuntimeConfig` 和 group 都没有类型参数。任务体和 interval 是闭包，自己捕获需要的东西（产品的 state，或 Forge 领域自己的 store 和配置 key），所以 Forge 领域可以自己造好一个 `ScheduledTask` 交给产品注册（#706）。namespace 和 runtime lease id 都是 `ReverseDns` 常量，写错在编译期失败：

```rust
const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.yggdrasil");
const BACKGROUND_TASKS_LEASE: ReverseDns =
    ReverseDns::new("com.astercosm.yggdrasil.background-tasks");
const AUDIT_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("audit-cleanup");

let config = aster_forge_tasks::LeasedScheduledRuntimeConfig::new(
    NAMESPACE,
    // The one way to configure the lease (#640): its id, owner, TTL and intervals.
    aster_forge_runtime::RuntimeLeaseConfig::new(BACKGROUND_TASKS_LEASE, instance.clone())
        .ttl(Duration::from_secs(30))
        .renew_interval(Duration::from_secs(10))
        .standby_retry_interval(Duration::from_secs(5)),
    lease_store.clone(),    // RuntimeLeaseDbStore
    schedule_store.clone(), // ScheduledTaskDbStore: its clock dates each run
)
.claim_ttl(Duration::from_secs(120))?;
// The group's runner status, for the product's role health (one per group, made by Forge).
let scheduler_status = config.status();

config
    .run(shutdown_token, move |group| {
        let (interval_state, run_state) = (state.clone(), state.clone());
        group.register(ScheduledTask {
            name: AUDIT_CLEANUP,
            display_name: "Audit cleanup",
            // Read after every run: an operator's change applies from the next firing.
            interval: move || maintenance_interval(&interval_state),
            jitter_cap: Some(Duration::from_secs(30)),
            run: move || run_audit_cleanup(run_state.clone()),
        });
    })
    .await;
```

`register` 用 group 的 namespace 和 `ScheduledTask::name` 组成 `ScheduledTaskKey`。名字是 `ScheduledTaskName`，常量里写错编译不过，所以注册不会失败、没有返回值：服务不可能在缺少某个计划任务的状态下启动。产品自己的任务用一段名字（`audit-cleanup`）；Forge 领域造的任务带自己的反向域名名字（`com.astercosm.forge.audit.upkeep`），和产品的任务不会撞名。

group 在每次获得 lease 时重建，`run` 的闭包每次都重新注册（同一个任务组不要启动两次：`run` 会消耗 config 并等待 supervisor 退出）。取消是协作式的：runner 在 claim 前后检查 lease 的 token；claim 返回时 token 已取消则不启动任务体，并用 `release_scheduled_task_claim` 按 claim 的所有权谓词释放它（保留 `next_run_at`），下一个 leader 立刻可以执行这次 firing，已被他人接管的 claim 不会被清掉。group 不再提供常驻 singleton worker、shutdown token 或 lease fence（没有产品调用点，#695）：普通持久化任务消费者本来就必须独立启动（`BackgroundTaskComponent::consumer`），否则扩副本仍然只有一个进程消费。

scheduled runner 不公开（`run_scheduled_periodic_task`、`ScheduledPeriodicTask`、`run_scheduled_claim_renewal_loop`、`scheduled_claim_renew_interval` 都是 crate 私有的）：产品入口不要手写 owner id、lease supervisor、scheduled task registrar 这类 glue。

### 运行状态（#695）

每个 scheduled task 的 catalog row 带着它当前的运行状态，事件表只记边沿和做了事的运行，不再每次运行写一行历史。状态机是公开的纯函数 `ScheduledRunState::next(&outcome, finished_at) -> ScheduledRunTransition`：

| 状态 | 结果 | 新状态 | 写入的事件 |
| --- | --- | --- | --- |
| Healthy | Idle | Healthy | 无 |
| Healthy | Worked | Healthy，`last_worked_at` = 结束时间 | `worked` |
| Healthy | Failed | Failing { since = 结束时间, 1, Failed } | `failed` |
| Healthy | Degraded | Failing { since = 结束时间, 1, Degraded } | `degraded` |
| Failing { n } | Failed 或 Degraded | Failing { n + 1, 这次的严重程度 } | 无 |
| Failing { n } | Idle | Healthy | `recovered(n)` |
| Failing { n } | Worked | Healthy，`last_worked_at` = 结束时间 | `recovered(n)`，然后 `worked` |

`complete_scheduled_task` 在一个事务里按主键锁住任务行，锁后读钟（D1），在读到的行上检查 claim（owner 和 `last_claimed_at`），通过后应用 `next`、按主键写状态列、追加事件；claim 已经被别人接管（`FencedWrite::Fenced`）就什么都不写：状态、事件和 `next_run_at` 都不动。`last_error_code`、`last_error`、`failing_since`、`failure_severity` 只在 Failing 时有值，恢复时清掉。`ScheduledHealth::Failing { since, consecutive, severity }` 的 `severity`（`ScheduledSeverity::{Degraded, Failed}`）是最后一次运行的严重程度（#817）：读的人按类型区分降级和失败，不再约定错误码字符串；一次失败期间严重程度变了（降级之后失败）只更新状态，不另写事件，事件只记这次失败期的第一次运行。summary 和错误文本按列宽（512 个字符）截断，错误码 64 个字符；runner 从不存错误链或 panic payload。事件插入与状态写入共用完成事务：事件表写入失败会回滚整次完成，状态和 `next_run_at` 都不前进——这是有意的取舍，store 不存在记录了运行但缺事件的状态；claim 过期后任务重跑，事件表故障的表现是任务迟迟不推进，而不是缺事件的运行记录。

产品的维护页面读：

- `ScheduledTaskDbStore::statuses(&namespace) -> Vec<ScheduledTaskStatus>`：每个任务一行，名字、注册时的 display name、`state`（health（失败时带严重程度）和 `last_worked_at`）、`last_run_at`、`last_summary`、失败时的错误码和文本、`next_run_at`。
- `ScheduledTaskDbStore::events(&namespace, limit: PageLimit, cursor) -> CursorPage<ScheduledTaskEvent, IdCursor>`：新的在前，`total` 和页在同一个快照里读，`limit` 超过 1000 时截到 1000。事件的保留期由 tasks 自己的 upkeep（`TaskQueue::upkeep`，见下文「领域 upkeep」）负责。

已知限制（不改代码，记录在此）：

- 事件按 id 翻页。PostgreSQL 上 id 在插入时分配、提交可能乱序，一个先拿到较小 id 却晚提交的事件可能落在已经翻过的页之前，翻页时看不到（下次从头读能看到）。事件是给运维看的历史，不是要逐条消费的队列。
- `statuses()` 列出 catalog 里该 namespace 的所有行，包括产品已经不再注册的任务（行不会自动删除）；产品按自己当前的任务名过滤或展示为已停用。

### 领域 upkeep（#706）

Forge 各领域自带的清理以“每个领域一个 scheduled task”的形式交付，产品像注册自己的任务一样注册它们，不再自己写这些清理（源码 `src/upkeep.rs`，feature `runtime`）：

```rust
// The product declares the keys in its own config groups (its stored key names and defaults).
const UPKEEP_INTERVAL: ConfigKey<UpkeepInterval, Product> = /* define_config_group! */;
const AUDIT_LOG_RETENTION_DAYS: ConfigKey<RetentionDays, Product> = /* ... */;

let upkeep = UpkeepSettings::new(runtime_config.clone(), &UPKEEP_INTERVAL);
config
    .run(shutdown_token, move |group| {
        group.register(task_queue.upkeep(group.events(), &upkeep, &TASK_RETENTION_DAYS));
        group.register(audit_store.upkeep(&upkeep, &AUDIT_LOG_RETENTION_DAYS));
        group.register(outbox_store.upkeep(&upkeep, &MAIL_OUTBOX_RETENTION_DAYS));
        group.register(account_flows.upkeep(&sessions, &upkeep));
        group.register(external_stores.upkeep(&upkeep));
    })
    .await;
```

- **设置是值类型，key 由产品声明**：`UpkeepInterval`（1 分钟到 1 天，秒）和 `RetentionDays`（0 到 36,500 天，0 表示永久保留）。产品在自己的 config group 里声明 key（沿用原来的 key 名和默认值），把 key 交给领域；每次运行都重新读，运维改了值下一次运行就生效。
- **读不出来时不删**：`RetentionDays` 解析时拒绝负数，所以产品的写入校验会拒绝它。表外写进去的负数、文本或越界值读作永久保留，每个失败段只 WARN 一次，读回正常时 INFO 一次；从不退回默认值（默认值可能删掉运维想留的行）。interval 读不出来时用 key 的默认值（interval 不删东西）。interval 是唯一被多个领域共读的 key，它的失败段放在 `UpkeepSettings` 里、所有 clone 共享，坏值全局只 WARN 一次；各领域的保留期 key 只被自己的任务读，本来就是每个 key 一次。
- **一次运行多个步骤**（`UpkeepSteps`，从 `UpkeepSteps::default()` 开始）：每一步都会跑，不管前面的步骤是否失败；有失败时结果是 `Failed`，带第一个失败步骤的 code，文本是 "the {what} step failed: …"；有删除时是 `Worked`，summary 列出每步删了多少；否则是 `Idle`。删除的步骤用 `UpkeepSteps::drain`（#820）：每次调用最多删 10,000 行，每个事务最多 256 行（`aster_forge_db::retention`）；一次调用删了行就接着调，一行都没删才停。删不满 limit 不代表追上了：每个 store 都会跳过被别的事务持有的行（`SKIP LOCKED`，留给之后的运行），选出的那一批开头有被持有的行时，后面还有行这次调用也会删不满，下一次调用接着删（#824 修正了第一版在这里就停的问题）。追上之后，每个步骤每次运行多一次空的选择。一次运行里所有删除步骤共用一个时间预算（60 秒，即最短的 upkeep 间隔），在两次调用之间检查，每个步骤至少调一次，所以一次运行最长是：预算 + 超出预算的那一次调用 + 之后每个步骤各一次调用。预算用完时还没追上的步骤在 summary 里注明，下一次运行接着删。调用失败时，该步骤结束，WARN 带上它之前已删的行数（`deleted`）。运行时被取消（关机、丢失 lease）时，body 在下一个 await 处被丢弃，firing 释放给下一任 leader，已提交的批次保留。
- **各领域**：
  - tasks：`TaskQueue::upkeep(group.events(), &settings, &retention)`，名字 `com.astercosm.forge.tasks.upkeep`。按保留期删已结束的任务（每个事务最多 256 个）和 scheduled task 事件（`aster_forge_scheduled_task_events`，按 `(namespace, finished_at)` 索引，`aster_forge_db::retention::delete_in_batches` 分批删）。事件的 namespace 来自注册它的 leased group（`ScheduledRuntimeTaskGroup::events()` 返回 `ScheduledEvents`，字段 crate 私有），也就是调度器写事件用的 namespace，和 queue 的 namespace 无关；测试可以用 `ScheduledTaskDbStore::events_for(namespace)`（只在 `test-support` 下导出）。每次运行无论保留期都执行 store 的 reconcile（在删除之后）（复查最多 256 个 quarantine 任务，能解码的清掉标记重新可领取，并上报 quarantine 计数；失败时这次运行以 code `quarantine` 失败），保留期有限时才删任务和事件。保留期为永久（设为 0，或存的值读不出来）时，一次运行只有这一个复查查询。保留期清理只删除、不再复查；保留期早到截止时刻落在 Unix epoch 之前时（包括 `Duration::MAX` 这种减法溢出的情况）不发查询，返回 0。任务的临时目录仍由产品清理。
  - audit：`AuditLogStore::upkeep`（feature `tasks`），`com.astercosm.forge.audit.upkeep`。
  - mail：`MailOutboxStore::upkeep`（feature `runtime-component`），`com.astercosm.forge.mail.upkeep`。投递器仍是独立组件（#605）。
  - auth：`AccountFlows::upkeep(&sessions, &settings)`（feature `accounts`），`com.astercosm.forge.auth.upkeep`：结束的 session 和 pending sign-in、过期的验证链接和验证码、重新空闲的发送额度名额、过了窗口仍未激活的注册。最后一步是账号清理的 reconcile：给每个已删除、清理还没做完（没有 `purged_at`）的账号保证一个活的清理任务，每次至多 64 个。`ExternalStores::upkeep(&settings)`（feature `external`），`com.astercosm.forge.auth.external.upkeep`：过期的登录和待关联流程。这些行各自带过期时间，没有保留期设置。
- **清理方法只给测试**：audit、mail 的 `delete_expired` 和验证 token、发送额度的 `delete_expired` 改为各 crate 内部的 trait（`AuditLogRetention`、`MailOutboxRetention`、`ExpiredRows`），只在 `test-support` 下导出，给需要自己传 `limit` 的测试用。产品只注册 upkeep。

### Scheduled task 表

源码：`src/scheduled/store.rs`（feature `store`），migration：`aster_forge_tasks::migrations()`（feature `migrations`，源码 `src/migrations.rs`）

`ScheduledTaskDbStore` 是 scheduled task catalog 的数据库 store，用来协调多实例服务里的固定周期任务。表、crate 私有 entity、store、migration 条目和旧表导入都在这个 crate；它不替产品执行任务，也不替代产品自己的 `background_tasks` 表。

claim 生命周期有四个条件更新，分两类谓词：

- 首次认领 `claim_scheduled_task` 不要求 owner：条件是 task id、`next_run_at <= now`，以及 claim 可用（没有 owner、没有过期时间，或 `claim_expires_at <= now`）。PostgreSQL 和 SQLite 上是一条 `UPDATE ... RETURNING`；MySQL 没有 `RETURNING`，先读一次，到期才更新，并要求读到的 `next_run_at` 未变。
- renew、release、complete 以 task id + owner id + `last_claimed_at` 为 ownership 谓词，只有当前 claim 的持有者能更新。

- `claim_scheduled_task`：原子认领 due firing，fresh claim、未到期或不存在的 row 返回 `None`。
- `renew_scheduled_task_claim`：任务体执行期间延长 `claim_expires_at`，谓词不匹配（firing 已被其他 runtime 认领）返回 `FencedWrite::Fenced`，不更新任何 row。
- `release_scheduled_task_claim`：任务体没启动时释放 claim，保留 `next_run_at`，谓词不匹配返回 `FencedWrite::Fenced`。
- `complete_scheduled_task`：锁行后检查谓词，写运行状态和事件，把 `next_run_at` 推进到 store 的读数加上 completion 的 `interval`，并释放 claim；谓词不匹配返回 `FencedWrite::Fenced`。

这些是 crate 私有的 `ScheduledTaskStore` 协议（只在 `test-support` 下公开给测试），由 leased group 的 runner 调用；产品看到的只有 `LeasedScheduledRuntimeConfig`、`ScheduledTask`、`statuses` 和 `events`。

**时间**（#273）：请求不带时间。ensure、claim、renew、release 每次调用在语句之前读一次 `ForgeReady` 带来的 `Clock`（`now_unlocked(WaitBound::RowLocksOf(..))`：每个写都是一条自动提交语句，之前不持锁，可能等的只有同一行其他单语句写入的行锁，或 completion 的短事务），用它判断是否到期、claim 是否过期，并写 `last_claimed_at`、`claim_expires_at = now + claim_ttl`（TTL 向上取整到微秒，正的 TTL 不会让 claim 在读数当刻就过期）、`updated_at`；新任务以这个读数作为第一次到期时间。读数不可存返回 `ScheduledTaskStoreError::Clock`（什么都没写）；`now + claim_ttl` 超过 `LATEST_STORABLE` 返回 `ClaimExpiryOverflow`。completion 在锁住行之后读一次（`now(&locked)`），由这个读数定时间（#412）：`updated_at` 是读数，`next_run_at` 是读数加上 completion 的 `interval`（同样向上取整到微秒），所以 runner 交给 store 之前花多久都不会让这两个时间滞后；超过 `LATEST_STORABLE` 返回 `NextRunOverflow`；不晚于所认领的到期时间（store 的时钟比给 firing 定时的时钟慢出 interval 以上，或 interval 为零且读数没动）返回 `InvalidEntry { field: NextRunAt, problem: NotAfterScheduledAt }`，两种都什么都不写，claim 留到过期。completion 带两个时间：runner 用 store 自己的 `clock()` 读出的任务体结束时间 `finished_at`（存为 `last_finished_at`，也是状态和事件的时间），和 `started_at` = `finished_at` 减去用 `Instant` 量出的运行时长（一次运行只读一次钟）。结束时间读不出来时不 complete，claim 到期后重跑。

每个任务由 `ScheduledTaskKey { namespace: ReverseDns, name: ScheduledTaskName }` 标识。`ScheduledTaskName` 是一段或用 `.` 连起来的多段反向域名（每段小写字母开头，只含 `[a-z0-9_-]`，不以 `-` 结尾），最长 `SCHEDULED_TASK_NAME_MAX_LEN`（62）字节；两部分都不可能含 `:`，所以持久化的 id `<namespace>:<name>`（`ScheduledTaskKey::id()`）没有歧义：`("a:b", "c")` 和 `("a", "b:c")` 这样会撞在同一行的两个 key 根本构造不出来。长度按列宽定：namespace 最长 128（`REVERSE_DNS_MAX_LEN`）+ 1 + 62 = 191（`SCHEDULED_TASK_ID_MAX_LEN`，id 列宽）。常量 key 写错在编译期失败：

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
  task_name         task name, reverse-DNS segments (62)
  display_name      operator-facing display name
  next_run_at       next due time
  claim_owner_id    current runtime owner
  claim_expires_at  claim takeover deadline
  last_claimed_at
  last_finished_at      when the last run finished
  consecutive_failures  0 while healthy (default 0)
  failing_since         set only while failing
  failure_severity      degraded | failed, set only while failing (16)
  last_error_code       set only while failing (64)
  last_error            set only while failing (512)
  last_worked_at        when a run last did work
  last_summary          what that run did (512)
  created_at
  updated_at

aster_forge_scheduled_task_events
  id           primary key, listing order
  namespace    (128), task_name (62)
  event        worked | degraded | failed | recovered
  started_at, finished_at
  summary      worked
  error_code, error   degraded, failed
  failures     recovered: how many runs failed
  indexes      (namespace, id), (namespace, finished_at)
```

建表和索引由这个 crate 的 migration 集合交付：产品 extend `aster_forge_tasks::migrations()`，条目 `com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks` 建出最终形状和全部索引，`m20261212_000001_scheduled_task_events` 建事件表。之后的列变更只以新的条目交付。采用之前建过旧表 `scheduled_tasks` 的产品：旧 migration 改用 `aster_forge_tasks::legacy` 的冻结 builder，再追加一条产品 migration 调 `aster_forge_tasks::legacy::import(RENAMES).run(manager)`，保留每个任务的 `next_run_at`。旧表里的 namespace（`aster_drive`）不是反向域名，产品用 `NamespaceRename` 给出映射：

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

ensure 语义：先读 row（#449：直接 `INSERT` 已有的 row 必然失败，PostgreSQL 每次都记一条 ERROR）。row 已存在时，display name 变了才更新（计划时间不变），返回 `ScheduledTaskEnsured::Present`。不存在时是一条 `INSERT`，返回 `Added`，之后不再读回 row，所以插入已经提交之后不会再有失败把它报告成错误（#211）。插入失败时（另一个 runtime 抢先插入）再读一次，有 row 就按已存在处理，没有就返回插入的错误。

claim 语义：

- row 不存在：由 runner 先 ensure catalog row。
- `next_run_at` 还没到：不执行。
- row 已到期且没有 fresh claim：当前 runtime 写入 `claim_owner_id` 并执行。
- row 被其他 runtime fresh claim：跳过本轮。
- claim 过期：其他 runtime 可以接管，适合进程崩溃恢复。
- completion 锁住行后要求 claim owner 和 claim timestamp 匹配，然后写运行状态和事件，把 `next_run_at` 推进到 store 的读数加 interval，并清理 claim。

运行历史不再写进任务队列：`aster_forge_scheduled_tasks` 管“谁跑这一次计划触发”和每个任务的运行状态，`aster_forge_scheduled_task_events` 管失败开始、恢复和做了事的运行。队列（`aster_forge_tasks`）只放真正需要异步消费的业务任务。

Drive 那类更复杂的后台生成任务，比如缩略图、预览、离线下载、归档处理，应该继续作为产品业务任务注册到 typed task registry。Forge 承接的是调度、claim、lease、heartbeat、retry、dedupe、step 和 runtime worker，不承接文件/存储/媒体业务语义。

推荐入口形态：

```rust
aster_forge_runtime::AsterRuntime::builder()
    .component(
        aster_forge_tasks::BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT)
            .spawn(move |stop| spawn_runtime_background_tasks(state.clone(), stop)),
    );
```

这让 Forge 持有通用生命周期：组件名、shutdown phase、取消 token、等待 worker 退出、超时 abort 和 shutdown report。产品只保留调度策略和具体 worker body。不要为了拿 runtime shutdown token 自己实现 `AsterRuntimeComponent`。

任务目录不再有第二处声明（#695）：`runtime_task_registry!`、`RuntimeTaskDefinition`、`RegisteredRuntimeTaskKind`、`RuntimeTaskName` 和 `BackgroundTaskComponent::definitions` 都已删除。scheduled task 的名字和 display name 写在 `ScheduledTask` 里，存进 catalog；管理页面的 i18n code 是产品语义，产品对 `ScheduledTaskStatus::name` 自己 `match` 映射。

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

- `TaskStoreError`：store 的错误（拒绝的输入 `InvalidEntry`、非终态清理 `NonFinishedPurgeStatus`、时钟、`CorruptRow`、JSON、数据库）。产品只在调用 `TaskQueue` 的地方处理它；handler 不处理存储错误。
- `TaskStop`：handler 必须停下的原因，转换进 handler 的 `Error`（`From<TaskStop>`）；`as_str()` 给出稳定小写名（`lease_lost`、`renewal_timed_out`、`unconfirmed`、`shutdown`、`cancellation_requested`、`invalid_state`）。
- `TaskFailure`：handler 的错误如何记录和重试（`failure`）。
- `TaskCoreError`：接线和配置错误（`HeartbeatTooSlow`、`LaneUndeclared`、`KindRegisteredTwice`、`LaneUnused`、`ShutdownBudgetTooLong`、`UnknownStep`），启动时拒绝。

## 测试要求

Forge 覆盖状态机、执行器、claim、fence、结束 hook 和消费者。产品接入时至少覆盖：

- 每个 kind 的 `run` 和 `failure` 分类。
- `on_finished_in` 写的产品行和结果一起提交；hook 出错时回滚。
- 取消路径上产品的清理（只在 `on_finished_in` 里）。
- 用 `TaskConsumers::run_due()` 跑到期任务、用 `WakeObserver` 断言提交后调用了 `wake()`。

## 参考项目

- AsterYggdrasil、AsterDrive：接入 #695 的产品 API（`TaskKind` / `TaskHandler` / `TaskQueue` / lane 消费者），产品侧只保留业务 kind、payload/output、旁表和展示。

## 本地验证与下游迁移

公共任务 API 变更应同时验证消费者。Forge 提供从当前 workspace manifest 生成 patch 的脚本：

```bash
uv run --project ../AsterForge ../AsterForge/scripts/local-consumer-patch.py > /tmp/forge-local.toml
cargo test --config /tmp/forge-local.toml --lib
```

命令在下游仓库执行。遇到共享 sccache 服务导致本地 target 权限错误时，可临时加
`--config 'build.rustc-wrapper=""'`。本地 patch 只验证当前源码，不能作为已发布 Git revision 的证据；
发布后统一更新下游 revision，并在去掉 patch 后重新生成/验证 Cargo.lock。
