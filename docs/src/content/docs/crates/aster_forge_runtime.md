---
title: "aster_forge_runtime"
---

> API 参考：[docs.rs/aster_forge_runtime](https://docs.rs/aster_forge_runtime)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_runtime` 提供 Aster 服务共用的运行时基础能力。它不是业务框架，也不替产品接管 `AppState`、启动模式、审计事件、后台任务顺序、数据库句柄或具体健康探针。这个 crate 只负责可复用的运行时机械层。

## 适用场景

- 统一组件健康报告模型。
- 用注册表并发执行健康检查，并处理 scope、超时和框架级失败。
- 用 Actix 风格的轻量 registry 注册健康检查。
- 在需要组件目录、依赖关系或 shutdown phase 时，用 component registry 描述运行时子系统。
- 记录 startup phase 的执行结果、耗时和失败策略。
- 创建短命 runtime 临时目录。
- 收集 shutdown phase 的执行顺序、耗时和错误。
- 等待 `SIGINT` / `SIGTERM` / `Ctrl+C`。
- 为产品入口提供 signal-to-cancel 和 shutdown report logging 这类小型 lifecycle helper。
- 为 runtime 副作用队列提供通用的内存缓冲、批量 flush、延迟 flush 和溢出直写机制。
- 用 runtime lease supervisor 管理多实例 singleton worker group。

不适合放在这里的内容：

- 产品 runtime state。
- 产品配置 key。
- 审计动作和审计实体。
- 产品资源初始化顺序。
- 具体数据库、缓存、邮件或存储的业务检查。
- 产品 shutdown 顺序里的业务副作用。
- 产品审计、邮件、任务等具体实体和 repository 写入语义。

## Runtime Lease

源码：`src/lease/supervisor.rs`（模块私有，条目从 crate 根导出）

Runtime lease 解决的是“多个服务实例里，哪个实例可以启动某一组 singleton 后台循环”。它不是任务 processing lease，也不是任务去重键：

```text
aster_forge_runtime_leases -> 哪个进程拥有某个 runtime worker group
background_tasks      -> 具体有哪些任务和任务执行结果
task processing lease -> 哪个 worker 正在执行某一条任务
task dedupe key       -> 同一个计划触发点只能创建一条任务
```

典型 singleton group 包括 background task dispatcher、mail outbox dispatch、system health refresh，以及 session、token、audit、task artifact cleanup 等周期维护任务。每个实例都可以启动 supervisor，但只有拿到 lease 的实例会启动 worker group；其他实例 standby 并按间隔重试。TTL 过大导致过期时间超出 `DateTime` 可表示范围时饱和到 `DateTime::<Utc>::MAX_UTC`（等价于永不过期），不会因 chrono 加法溢出 panic。

```rust
// 进程启动时生成一次的 runtime id，同一个值也交给 mail outbox 等记录实例的 store。
let instance = aster_forge_utils::id::RuntimeId::generate();
// lease id 是产品命名空间下的反向域名 `ReverseDns`（写错在编译期失败）。
const BACKGROUND_TASKS_LEASE: ReverseDns =
    ReverseDns::new("com.astercosm.yggdrasil.background-tasks");
let lease_config = aster_forge_runtime::RuntimeLeaseConfig::new(
    BACKGROUND_TASKS_LEASE,
    instance.clone(),
)
.ttl(std::time::Duration::from_secs(30))
.renew_interval(std::time::Duration::from_secs(10))
.standby_retry_interval(std::time::Duration::from_secs(5))
// 本地 deadline 的安全余量；不设时取 TTL 的 1/5。
.safety_margin(std::time::Duration::from_secs(6));
// 角色健康检查读它：store 是否还在应答（备用实例也算健康）。
let lease_health = aster_forge_runtime::RuntimeLeaseHealth::default();

aster_forge_runtime::run_runtime_lease_supervisor(
    lease_store, // RuntimeLeaseDbStore
    lease_config,
    &lease_health,
    shutdown_token,
    |leased_shutdown, fence| spawn_singleton_background_tasks(leased_shutdown, fence),
    |tasks| async move {
        tasks.shutdown().await;
    },
)
.await;
```

`RuntimeLeaseConfig` 的字段是私有的，只能用 `new(lease_id, owner_id)` 加链式 setter 配置（#640）；`safety_margin` 不设时取 TTL 的 1/5，不再用零值表示默认。`run_runtime_lease_supervisor` 只接受 `RuntimeLeaseDbStore`（feature `store`，见下文“Runtime lease 表”），它从启动时校验过的 `ForgeReady` 构造，缺表缺列在启动时失败，不会降级运行。存储 trait 是 crate 私有的（只给本 crate 测试替身用）：没有产品实现它，需要别的协调后端时再加。`RuntimeLeaseHealth` 是监督者更新、调用方只读的句柄：一次到达 store 的获取（拿到或备用）和保住租约的续约是 available；获取失败、续约失败或丢失、在本地 deadline 被放弃的续约是 unavailable，直到下一次到达 store 的获取或成功续约（续约失败后在 deadline 前重试成功会重新置为 available）。`RuntimeLeaseDbStore` 的获取、续约、释放是它自己的方法（产品自己持有租约时直接调用，比如远程隧道的 owner），语义：

- `try_acquire` 每次成功都持久化严格递增的 `generation` 并返回本次获得的 `RuntimeLeaseOwner`（`RuntimeLeaseAcquire::Acquired { owner }`：lease id、owner id、generation、存储的 expiry；#988），包括同一 owner 重新获得；`owner.fence()` 给出本次获得的 `RuntimeLeaseFence`。generation 在 release 后保留，不能因删除 row 归零。
- `renew(&fence, now, expires_at)` 按 lease id + owner id + generation 匹配，永不改变 generation；返回 `FencedWrite::Applied`（仍持有）或 `FencedWrite::Fenced`（已失去，#687）。
- `release(&fence, now)` 同样按 fence 匹配，让 lease 不依赖获取方时钟立即可被获取，但保留 generation。对同一 fence 的 release 成功之后，任何 `renew`（包括释放前已发出、释放后才到达 store 的）都返回 `Ok(FencedWrite::Fenced)`。
- 直连 store 时 TTL 由调用方负责：`try_acquire` 和 `renew` 收到零 TTL 会把 `expires_at` 存成 store 读到的 `now`（`runtime_lease_expires_at(now, 0) == now`），租约立刻可被其他 owner 在同一读数上接管；`renew` 当时仍返回 `FencedWrite::Applied`。supervisor 把配置里的零 TTL 归一为 `DEFAULT_RUNTIME_LEASE_TTL`（30 秒），直连调用要传正的 TTL。
- acquire 在 deadline 之后才返回时，supervisor 用本次 fence 做有界的尽力 release，再按 standby 间隔退避，不会让一个持续偏慢的实例一直占着 lease。

### 保证与边界

lease 本身只是建议性的：续约卡住（数据库慢或被锁、进程暂停、主机间时钟偏差）超过 TTL 时，另一个实例可以接管，而旧 leader 仍在运行已开始的工作。Forge 用两层机制处理这个窗口：

1. **本地 deadline（默认安全网）**。每次 acquire / renew 成功后，supervisor 在单调时钟上设置 deadline = 请求发出时刻 + TTL − safety margin（以发出时刻而不是返回时刻计算，因为数据库里的 `expires_at` 也是按发出前的时间写入）。deadline 同时与等待和续约调用本身竞争：deadline 到达而续约尚未成功时，supervisor 不等续约返回，立即取消 workload token、停止 workload 并回到 acquire 循环；之后即使同一 owner 重新获得 lease，也是一次新的获得（新的 generation、新的 workload）。
   - 续约按上一次**发出**时间加 renew interval 调度，慢但成功的续约不会把下一次续约推向 deadline。acquire 本身在 deadline 之后才返回时不启动 workload；shutdown 期间返回的 acquire 直接释放。
   - **续约错误在本地 deadline 前有界重试（#899）**：`store.renew()` 返回的所有 `Err`（包括时钟读数错误和数据库错误）都重试，不按是否瞬时故障筛选。每次出错后等 renew interval 的一半，最长等 1 秒；期间 workload 继续运行，旧 deadline 不顺延。只有在旧 deadline 之前收到 `Ok(FencedWrite::Applied)` 才重置 deadline、恢复正常续约间隔。`Ok(FencedWrite::Fenced)` 表示已失去所有权，立即停止 workload，不重试。等待和续约调用都可被 shutdown 或 deadline 打断。每轮失败首次 WARN、重复 DEBUG、恢复成功时 INFO。
   - safety margin 应覆盖主机间时钟偏差和 workload 停止开始新工作所需时间。零值取 TTL 的 1/5；margin 上限为 `(TTL − effective renew interval) / 2`（例如 TTL 30 秒、续约 10 秒时，配置 15 秒或 19.9 秒都取 10 秒），保证**按计划发出**的续约从发出到它要赶上的 deadline 之间至少有这段时间完成；上一次续约迟到导致这一次晚发时，只剩到旧 deadline 为止的实际时间。显式 renew interval 超过 TTL 的 3/4 时按 TTL 的一半处理，给 margin、续约往返和定时器精度留出空间。续约请求和调度仍必须在 deadline 之前完成，否则 workload 会被停止并重新获取。renew interval 推导值的 1 秒下限不会超过 TTL 的一半，所以短 TTL 也会在 deadline 前续约；TTL 仍应明显大于 1 毫秒的定时器精度。
   - deadline 取消 token 并停止 workload，但只有**在开始每项新工作前检查 token** 的 workload 才会因此不再开始新工作；不检查 token 的通用 workload 在 `stop_workload` 返回前仍可能开始下一项操作（`BackgroundTasks` 在 shutdown grace 后 abort）。Forge 的 scheduled runner 在 claim 前后都检查 token。已经发出的写入无法被 deadline 撤回，由下面的 fence 独立保护。
   - tokio 定时器精度为 1 毫秒。
2. **fencing token（关闭受保护写入的窗口）**。workload 收到本次获得的 `RuntimeLeaseFence { lease_id, owner_id, generation }`。有破坏性副作用的写入在同一事务里调用 `lease_store.check_fence_in(txn, &fence)`（`RuntimeLeaseDbStore` 的方法），并在写入之前检查、用 `.await?`（或等效方式）传播错误让事务回滚：只要另一次获得已经发生，检查就返回 `Superseded`。方法本身不回滚事务，忽略这个错误继续写入就失去保护。只有经过 fence 检查的写入受保护；没有检查的写入、事务外的副作用（对象存储删除、发邮件、外部 HTTP 调用）不受保护。

产品传给 `run_runtime_lease_supervisor` 的 `start_workload` 与 `stop_workload` 闭包在 panic 隔离下运行：闭包 panic 不再从 supervisor 向外传播，记一条固定文案的 ERROR（不记 panic payload），panic 后不信任闭包内部状态。start 闭包 panic 时没有返回的 workload 可交给 `stop_workload`，但闭包可能在 panic 前已派生持有 token 克隆的工作：supervisor 会取消本次 workload token（部分启动的工作必须观察该 token，或在受保护的写前检查 fence），再用 renew interval 作上限尽力释放刚获得的 lease，并按 standby 间隔退避重试，直到 shutdown。stop 闭包 panic 时仍按上面的规则执行释放（shutdown 或已请求 shutdown 时释放，Lost 与本地 deadline 过后不释放）。正常路径、Lost/DeadlinePassed 与续约重试语义不变（#506）。`catch_unwind` 不抑制进程级 panic hook：Forge 自己的日志只记固定文案，但 stderr 上的 panic 报告仍由产品安装的 `aster_forge_panic` hook 决定。

lease **不**保证：任意时刻至多一个进程在执行代码；未经 fence 检查的写入只发生一次；滚动升级期间与旧版本实例之间的 fencing（旧版本不递增 generation，release 时还会删除 row 让 generation 归零，见下文“Runtime lease 表”的启用条件）。

### Runtime lease 表

模块：`aster_forge_runtime::store`（feature `store`），migration：`aster_forge_runtime::migrations()`（feature `migrations`）

`RuntimeLeaseDbStore` 是 runtime lease 的数据库 store，用来协调多实例服务里的 process-level singleton worker group。表、crate 私有 entity、store（包括 fence 检查 `check_fence_in` 和 `current_holder`）、migration 条目和旧表导入都在这个 crate；它只管理 `aster_forge_runtime_leases` 表，不管理产品任务表。两个 feature 都不选数据库 TLS 后端；只开 `store` 时依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`。

产品测试用 feature `test-support`（隐含 `store`，仅测试用，只在 `[dev-dependencies]` 里开；`database-container-tests` 隐含它）：`RuntimeLeaseDbStore::find(lease_id)` 返回 `RuntimeLeaseSnapshot`——按存储原样的 `owner`（`RuntimeLeaseOwner`：租约 id、typed owner id、generation、到期时间）、`last_renewed_at`、`created_at`、`updated_at`。它不读时钟，过期或已释放（到期时间为 Unix epoch，`is_released()` 读的就是这个标记）的租约照样返回，这一点和只给出未过期持有者的 `current_holder` 不同；过期接管原地更新这一行，`created_at` 不变，测试据此确认接管。它同时启用 `aster_forge_db/test-support`，release profile 构建会被拒绝。

表结构：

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

建表由这个 crate 的 migration 集合交付：产品 extend `aster_forge_runtime::migrations()`，条目 `com.astercosm.forge.runtime/m20261204_000001_runtime_leases` 建出最终形状，启动时经 `run_product_migrations` 先于产品自己的 migration 运行。产品 migration 不复制列定义，也不调用建表 builder。

- 采用之前用自己的 migration 建过旧表 `runtime_leases` 的产品：旧 migration 改用 `aster_forge_runtime::legacy` 的冻结 builder，追加一条导入 migration；租约是短期状态，推荐 `aster_forge_runtime::legacy::import().discard(manager)`。
- 采用 `aster_forge_runtime_leases` 的版本要硬切换：旧实例使用旧表 `runtime_leases`，新实例迁移前必须全部停止，否则两边会各自选出 leader。

启动接入：

```rust
let ready = run_product_migrations::<Migrator>(
    &db,
    ForgeMigrations::new().extend(aster_forge_runtime::migrations()),
    &options,
    clock.clone(),
)
.await?;
let lease_store = aster_forge_runtime::RuntimeLeaseDbStore::connect(&ready, ())?;
```

不跑 migration 的运行时用 `SchemaPreflight::new(&db, clock.clone()).require::<RuntimeLeaseDbStore>().run().await?`。缺表或缺列在这里失败，错误按名称指出缺失的表或列，并提示先跑 Forge migrations；store 方法里不再有 schema 检查，也没有 `new`、`db()`、`verify_schema()`。store 在启动时建一次，clone 后复用（clone 共享连接池）。

acquire 先用一条普通 `SELECT` 读 row（#449），备节点每次重试只有这一条语句：不加锁、不写入，也不等 leader 的受保护事务持有的行锁。然后：

- 没有 row：一条 `INSERT` 获得 lease，`generation = 1`。插入之后不再读回 row，所以插入已经提交之后不会再有失败把它变成错误或跳过 generation（#211）；只有主键冲突（另一个实例在读和插入之间抢先插入）才再读一次、走下面的接管路径，其他插入错误原样返回（响应丢失时结果未知，同一 owner 下一次尝试会以更大的 generation 拿回自己的 row）。
- row 已过期，或 row 属于同 owner：按读到的 generation 做 compare-and-set，更新 owner/expiry，`generation + 1`，并获得 lease。读取到同一 generation 的并发获得只有一个胜出；同一 owner 的请求若读取到更新后的 generation，仍可以再次获得（得到下一个 generation），不会有两个获得拿到同一 generation。
- row 属于其他未过期 owner：返回 standby owner（`RuntimeLeaseOwner`：lease id、owner id、它的 generation、expiry）；`owner` 仅在这行的 `owner_id` 不是 runtime id 时为 `None`，即只有 `legacy::import().run()` 从旧表复制来的文本 owner 行

lease id 是 `aster_forge_utils::reverse_dns::ReverseDns`：`RuntimeLeaseConfig::new` 只收它，`RuntimeLeaseClaim.lease_id`、`RuntimeLeaseFence.lease_id` 和 `current_holder(&lease_id)` 都是这个类型，取产品命名空间下的名字（`com.astercosm.drive.background-tasks`）。改名会让新旧版本的实例争用不同的行，各自都可能成为 leader，所以所有实例必须跑同一个版本（包括产品运行时拼出来的 lease，例如 AsterDrive 每个 follower 的 remote-tunnel owner lease）；lease 行很短命，旧名字的行不需要迁移。owner id 是 `aster_forge_utils::id::RuntimeId`（`RuntimeLeaseConfig`、`RuntimeLeaseClaim`、`RuntimeLeaseFence` 和 `RuntimeLeaseOwner::owner_id` 都是它），由进程启动时 `RuntimeId::generate()` 生成一次。表里存的 `owner_id` 仍是文本列，读回时按 `RuntimeId` 解析：不是 runtime id 的 owner 只可能来自 `legacy::import().run()` 复制的旧表行，这时 acquire 仍视该行为持有并返回 `Standby { owner: None }`，`current_holder`/`find` 返回 `RuntimeLeaseStoreError::StoredOwnerNotRuntimeId`，下一次接管写入 typed owner（#988）。`lease_id` 和 `owner_id` 都按字节比较（MySQL 上是 `utf8mb4_0900_bin`），只差大小写的两个 owner id 是两个 owner。

**时间**（#273）：调用方不传时间。`RuntimeLeaseClaim { lease_id, owner_id, ttl }`、`renew(&fence, ttl)`、`release(&fence)`；store 在每次调用的那条写语句之前读一次自己的时钟（`ForgeReady` 带来的 `Clock`，`now_unlocked(WaitBound::RowLocksOf(..))`：写入是一条自动提交语句，之前不持锁，可能等的只有 `check_fence_in` 的受保护事务持有的行锁），用这个 `now` 判断接管（`expires_at <= now`），并写 `last_renewed_at`/`updated_at` 与 `expires_at = runtime_lease_expires_at(now, ttl)`（`now + ttl`，TTL 向上取整到微秒，正的 TTL 不会在读数当刻就过期；零 TTL 存下读数本身、立刻过期，直连调用应传正的 TTL；超过 `LATEST_STORABLE` 时停在它上面，荒谬的 TTL 不会 panic，也不会写出存不下的时间）。读数被等待拖旧只会偏保守：接管把持有者的 lease 看得更久，获得和续约存下的 expiry 更早；读数仍在请求发出之后，所以不会早于 supervisor 按单调时钟算的本地 deadline 所假设的时间。读数不可存（早于 Unix epoch、超出可存范围）时任何方法都返回 `RuntimeLeaseStoreError::Clock`，什么都没写。supervisor 本身不读墙钟。

store 写入和比较的所有时间都是微秒精度（时钟读数本身就是微秒，`runtime_lease_expires_at` 把 TTL 向上取整到微秒），这是三种数据库都能存的最细精度，所以三种后端存下、比较和读回的值相同（`SQLite` 原本会保留纳秒）。

renew 和 release 都要求 `lease_id + owner_id + generation` 匹配，renew 永不改变 generation。release 不删除 row，而是把 `expires_at` 设为 Unix epoch 作为“已释放”标记：任何获取方无论本地时钟如何都视其为已过期、立即可获取；释放之后才到达数据库的续约会被拒绝，不能让 lease 复活；自然过期但尚未被接管的 lease 仍可由原 owner 续约。generation 保留，下一次获得仍然拿到更大的值。不要手动删除 `aster_forge_runtime_leases` 的 row，删除会让 generation 从 1 重新开始，过期 fence 可能再次匹配。

#### 用 fence 保护破坏性任务

lease 的完整保证见上文“保证与边界”。破坏性的 leased 任务（例如 blob 清理）应把副作用的提交放进一个先检查 fence 的事务：

```rust
use aster_forge_runtime::RuntimeLeaseFenceError;

with_transaction(&writer_db, async |txn| {
    let fenced = lease_store.check_fence_in(txn, &fence).await?;
    // 写入的时间在等到 lease row 之后读（D1）：fence 的见证就是这把锁的证明。
    let now = clock.now(&fenced)?;
    // 在同一事务里删除/标记 blob row，提交后再做幂等的物理清理。
    delete_orphan_blob_rows(txn, batch, now).await?;
    Ok::<_, ProductError>(())
})
.await?;
```

- 检查通过时返回 fence 的锁见证 `aster_forge_db::lock::Locked<'t, RuntimeLeaseFence>`（#441）：借用这个事务，解引用就是检查过的 fence，也是证明 fence 成立的唯一方式。受保护写入用它读时钟（`clock.now(&fenced)`），读数在等待 lease row 之后；PostgreSQL/MySQL 上它代表这次检查拿到的行锁，SQLite 上代表事务从 BEGIN 起持有的写锁。只做检查、不读时间的写入也要绑定它（`let _fenced = ..`），`Locked` 是 `#[must_use]`。

- PostgreSQL/MySQL 上，检查用 `SELECT ... FOR UPDATE` 锁住 lease row：接管时更新同一行的 `UPDATE` 会等待这个事务结束，所以受保护的写入要么在接管前提交，要么在接管后被拒绝。SQLite 上 Forge 的写事务从 BEGIN 起持有数据库写锁（`BEGIN IMMEDIATE`，见 `aster_forge_db` 文档「事务」），来自本进程或其他进程的接管同样等待这个事务结束。
- `txn` 是任何 `aster_forge_db::transaction::InTransaction`（事务本身，或 `AuthConnection` 的事务里 `let txn = auth.transaction();` 之后的 `&txn`），传连接池编译不过：在池上 `FOR UPDATE` 什么也锁不住。
- 检查失败返回 `RuntimeLeaseFenceError::Superseded { held, current }`（`is_superseded()`），读不到 lease row 时 `current` 为 `None`；数据库错误为 `RuntimeLeaseFenceError::Database`。产品把它映射到自己的错误并让事务回滚，不要按消息字符串分类。
- 只检查 generation 和 owner，不检查 `expires_at`：已过期但还没有人接管的 lease 仍然可以安全写入，也不依赖主机时钟。
- 行锁也会阻塞本 leader 自己的续约，受保护事务要短；长时间批处理应分成多个小事务，每个事务各自检查 fence。
- fence 只保护事务内的数据库写入。事务外的副作用（对象存储删除、外部调用）应由已提交的数据库状态驱动并保持幂等，例如先在受保护事务里删除 blob row，再删除物理对象。

`check_fence_in` 接收产品的事务（`InTransaction` 属于 `aster_forge_db`），只在这个事务上执行，不用 store 自己的连接池；事务所在的数据库必须是 store 校验过的那个（#280）。

#### 查询当前持有者

`lease_store.current_holder(lease_id)` 按 store 的时钟（构造时从 `ForgeReady` 得到的 `Clock`，#286；不加锁读，`WaitBound::NoLock`，读数不可存时返回 `RuntimeLeaseStoreError::Clock`）返回 `Option<RuntimeLeaseOwner>`，`RuntimeLeaseOwner { lease_id, owner_id, generation, expires_at }` 与 acquire 返回的是同一个类型：

| 存储状态 | 返回 |
| --- | --- |
| 没有 row（从未获得过） | `None` |
| `expires_at > now`，存的 owner 是 runtime id | `Some`：持有者、它这次获得的 generation、存储的 expiry |
| `expires_at > now`，存的 owner 不是 runtime id（旧表导入的文本 owner） | `Err(RuntimeLeaseStoreError::StoredOwnerNotRuntimeId)`，不把仍被持有的 lease 报成 `None` |
| `expires_at <= now`（自然过期但尚未被接管，或已释放） | `None` |

- 过期边界与 acquire 的接管边界相同：`expires_at == now` 已经没有持有者，另一个 owner 在同一个 `now` 可以接管。对存的 owner 是 runtime id 的行，`current_holder` 返回 `Some` 当且仅当另一个 owner 在 `now` 的 acquire 会 standby；未过期而存的 owner 不是 runtime id 的行返回 `StoredOwnerNotRuntimeId`，同一 `now` 的 acquire 仍会 standby（`owner: None`），不会把仍被持有的行当成空闲。`now` 先截断到微秒再比较，与 store 的其他时间一致。
- 自然过期但尚未被接管的 lease 返回 `None`，尽管原 owner 的 fence 在接管之前仍能通过 `check_fence_in`：前者回答“现在谁持有”，后者回答“这次写入是否仍然安全”。
- 已释放的 lease（`expires_at` 为 Unix epoch）对 epoch 之后的任何 `now` 都返回 `None`，调用方时钟落后也一样。
- 这是 store 连接池上的普通读，不加锁、不等待持有 lease row 的受保护事务，也不是 fence：结果返回时可能已经过时（接管或释放随时可能发生）。它用于发现（例如把请求路由到持有者所在的实例），不用来保护写入；写入用自己的 fence 调 `check_fence_in`。`now` 来自 store 的时钟（生成 `ForgeReady` 时传入的那个，测试传 `ManualClock`），与 acquire、renew、release 读的是同一个。

## 数据库组件

feature：`db`

```toml
aster_forge_runtime = { git = "https://github.com/AsterCommunity/AsterForge", features = ["db"] }
```

`aster_forge_db` 句柄的生命周期适配器：`DatabaseRuntimeComponent`、`DatabaseHealthComponent`、`check_database_component(...)`、`database_health_options()` 以及组件、shutdown phase 和健康检查的名字（`DATABASE_COMPONENT` = `database`、`DATABASE_CONNECTIONS_SHUTDOWN_PHASE` = `database_connections`、`DATABASE_HEALTH_CHECK` = `database`、`DATABASE_HEALTH_CHECK_TIMEOUT`）。它们以前在 `aster_forge_db` 的 `runtime-component` feature 下；搬到这里让 L0 的 db 不依赖 runtime（RFC 0001，#180）。名字的字符串值没变，产品的 shutdown 顺序不受影响。ping 直接用 sea-orm 的 `DatabaseConnection::ping`（#611 删掉了 `aster_forge_db::ping_database`）。这个 feature 不选数据库 TLS 后端。

使用 `AsterRuntime` component 模式的产品把数据库句柄注册成 runtime component：

```rust
aster_forge_runtime::AsterRuntime::builder()
    .component(aster_forge_runtime::DatabaseRuntimeComponent::new(
        db_handles,
        &[
            aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
            aster_forge_mail::MAIL_OUTBOX_COMPONENT,
            aster_forge_audit::AUDIT_COMPONENT,
        ],
    ));
```

依赖列表是构造参数，总是显式写出（没有依赖写 `&[]`）：数据库关闭前必须停下的组件正是这个组件要说清的事，所以不提供省略它的构造器（#608；`database_component`、`database_component_after` 和 `database_health_component` 已删除）。`DatabaseRuntimeComponent` 直接实现 `AsterRuntimeComponent` 和 `RuntimeComponentBundle`，既能交给 `.component(..)` 也能 `register_bundle`。

`DatabaseRuntimeComponent` 负责通用生命周期：注册 `database` 组件、注册标准 database ping health check、保存产品声明的 shutdown 依赖、在依赖组件关闭后消费 `DbHandles` 并调用 `close()`。产品仍然负责连接配置、migration、repository、额外业务健康检查和错误映射。

只需要标准数据库 ping 检查时：

```rust
registry.register_bundle(aster_forge_runtime::DatabaseHealthComponent::new(
    db_handles.reader().clone(),
));
```

这个检查注册在 `database` component 下，覆盖 readiness 和 diagnostics scope，默认 timeout 为 `DATABASE_HEALTH_CHECK_TIMEOUT`。它只做 `DatabaseConnection::ping()`，返回标准的 `HealthComponentReport`：

- 成功：`database ping succeeded`
- 失败：`database ping failed: ...`

产品仍然负责决定使用 reader 还是 writer 连接、是否还需要 migration 状态、replica lag、follower readiness 等更高层诊断。不要在产品侧重复写普通 ping health，除非确实有额外业务语义。

新产品接入时用 `DatabaseRuntimeComponent` 或 `DatabaseHealthComponent`。

## Runtime Component Registry

源码：`src/component.rs`（模块私有，条目从 crate 根导出）

主要类型：

- `RuntimeComponentRegistry`
- `RuntimeComponentBuilder`
- `RuntimeComponentBundle`
- `RuntimeComponentDescriptor`
- `RuntimeComponentGraphError`
- `RuntimeComponentKind`
- `RuntimeShutdownDescriptor`

`RuntimeComponentRegistry` 是组件元数据和 lifecycle hook 的组合注册表。它的目标不是接管产品 `AppState`，也不是替产品创建数据库、缓存、存储或邮件资源。它只让子系统用统一方式声明：

- 组件名称和类型。
- 组件依赖。
- 组件拥有的 health checks。
- 组件拥有的 shutdown phase。

它是产品 runtime 的统一组件目录，健康检查也只通过它注册：`registry.component(name).kind(..).health(check_name, options, check)`，这样 health、shutdown 和组件 descriptor 绑在一起，同一组组件不会在多处重复注册。

加组件只有一条路（#608、API 审计 #6）：`AsterRuntime::builder().component(x)`，`x` 是任何 `RuntimeComponentBundle`——Forge 的组件类型（`DatabaseRuntimeComponent`、`ShutdownResourceComponent`、`DatabaseHealthComponent`、`aster_forge_cache::CacheHealthComponent`、`aster_forge_tasks::BackgroundTaskComponent`、`aster_forge_audit::AuditComponent`）和闭包 `|registry: &mut RuntimeComponentRegistry| { .. }` 一样直接传入。`runtime_component(..)` 和 `RuntimeComponentBundleRegistration` 已删除：它们包一层之后，需要 runtime shutdown token 的组件（后台任务组）会悄悄拿到一个永不取消的 token。现在需要 token 的组件在注册时从 `registry.shutdown_token()` 取（在 runtime 里就是 runtime 的 token）。

`RuntimeComponentBundle::register` 带一个只有本 crate 能构造的 `Registration` 参数：产品可以实现这个 trait，但不能自己调用它；注册进 registry 只有 `register_bundle(x)` 一条路。一个 bundle 可以把收到的 `Registration` 转给内层 bundle，但只能在一次注册之内。裸 `RuntimeComponentRegistry::new()` 的 token 永不取消，只用于组件图和健康检查测试：在裸 registry 上注册后台任务组会启动停不下来的 worker。registry 的 `startup()` / `shutdown()` 是 crate 私有的：执行 phase 只有 `AsterRuntime` 这一条路。产品的组件图测试只检查 descriptor 和 `validate()`；要验证关机顺序，用一个立即返回的服务跑 `AsterRuntime::builder()..run()`，在 phase 里记录事件。`run_health(scope)` 仍然公开，它是生产的健康检查路径。

在 registry 上注册的写法：`registry.component(name)` 返回 `RuntimeComponentBuilder`，链式 `.kind(..)`、`.depends_on(..)` / `.depends_on_all(..)`、`.startup(..)`、`.health(..)`、`.shutdown(..)`、`.shutdown_once(..)`；一组注册用 `register_bundle(bundle)`（闭包 `|registry: &mut RuntimeComponentRegistry| { .. }` 也是 bundle）。`component_startup`、`component_health_with_options`、`component_task`、`component_shutdown`、`component_shutdown_once` 这些转发和 `configured`、`configure`、`health_registry`、`health_registry_mut` 已删除。子系统暴露一个组件类型或工厂，调用方只负责把它交给 `.component(...)` 或 `register_bundle(...)`。

```rust
use aster_forge_runtime::{RuntimeComponentBundle, RuntimeComponentRegistry};

pub fn core_health_component(state: &AppState) -> impl RuntimeComponentBundle + Send + 'static {
    let database = aster_forge_runtime::DatabaseHealthComponent::new(state.reader_db().clone());
    let cache = aster_forge_cache::CacheHealthComponent::new(state.cache().clone());

    move |registry: &mut RuntimeComponentRegistry| {
        registry.register_bundle(database).register_bundle(cache);
    }
}
```

产品入口统一组合这些子系统：

```rust
let mut registry = RuntimeComponentRegistry::new();
registry
    .register_bundle(health_service::core_health_component(state))
    .register_bundle(storage_runtime::storage_health_component(state));

let diagnostics = registry
    .run_health(aster_forge_runtime::HealthCheckScope::Diagnostics)
    .await;
```

如果子系统拥有 shutdown-only 资源（产品自定义的 manager 等），用 `ShutdownResourceComponent::new(..)`。依赖列表同样是构造参数（没有依赖写 `&[]`）；`shutdown_resource_component` 和 `_after` 已删除。产品提供资源和 shutdown closure，Forge 负责组件 boilerplate、依赖声明和 once-only 资源消费：

```rust
let product_manager = aster_forge_runtime::ShutdownResourceComponent::new(
    "product_manager",
    RuntimeComponentKind::Product,
    "product_manager_flush",
    &[aster_forge_tasks::BACKGROUND_TASKS_COMPONENT],
    resources,
    |resources| async move {
        drain_mail_outbox(resources).await?;
        Ok(())
    },
);
```

### Phase 错误

每个 startup / shutdown phase 都返回 `Result<(), PhaseError>`，`PhaseError` 是
`Box<dyn std::error::Error + Send + Sync + 'static>`。任何满足
`Error + Send + Sync + 'static` 的错误都能在 phase 里直接用 `?` 返回，不需要
`.map_err(|error| error.to_string())`，错误的原始类型和 `source()` 链保持不变。

runtime 负责补上 phase 名称：报告里 `StartupPhaseStatus::Failed` / `SkippedAfterFailure`
和 `ShutdownPhaseStatus::Failed` 以 `Arc<dyn Error + Send + Sync>` 保存原始错误（报告因此仍然
`Clone`），`status.error()` 返回它，调用方用 `downcast_ref` 取回具体类型。phase panic 记为
`PhasePanicked`，不复制 panic payload。

`AsterRuntimeError` 的 `Display` 是固定文本，只带 phase 名称这类代码选定的标识符，phase 自己的
错误文本留在 `source()` 里：

| 变体 | 类型化字段 | `source()` |
| --- | --- | --- |
| `Startup` | `phase`（失败的 required startup phase）、`source`、`report`、`shutdown_report` | 该 phase 的错误或 `PhasePanicked` |
| `Shutdown` | `phase`（第一个失败或超时的 shutdown phase）、`source`、`report` | 该 phase 的错误；超时时为 `None` |
| `ComponentGraph` | `source` | `RuntimeComponentGraphError` |

`AsterRuntimeError` 和各报告类型不再实现 `PartialEq` / `Eq`：测试按变体匹配，再检查
`source()` 或 `status.error()`。记录错误时用 `error = &error as &dyn std::error::Error`，
日志才会带上 source 链。

更专门的公共 crate 可以在此基础上继续提供领域组件，例如：

- `aster_forge_tasks::BackgroundTaskComponent`
- `aster_forge_runtime::DatabaseRuntimeComponent`
- `aster_forge_audit::AuditComponent`

entrypoint 里可以直接注册这些 component：

```rust
AsterRuntime::builder()
    .component(http_component)
    .component(
        aster_forge_tasks::BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT)
            .spawn(|shutdown_token| spawn_runtime_background_tasks(state.clone(), shutdown_token)),
    )
    .component(mail_outbox)
    .component(aster_forge_runtime::DatabaseRuntimeComponent::new(db_handles, &[..]));
```

shutdown 也走同一个注册模型。普通产品代码使用领域 crate 暴露的组件；如果 phase 需要消费数据库句柄、后台任务集合这类只能关闭一次的资源，由领域组件内部使用 builder 的 `.shutdown_once(..)` 处理 `Option<T>::take()` 这类机械层。

`AsterRuntime` 的关机会按 component dependency graph 执行 shutdown phase，而不是按注册顺序执行。依赖组件会先于依赖它的组件执行；没有 shutdown phase 的依赖只作为 descriptor metadata，不会阻塞低层 registry shutdown。`AsterRuntime::builder().build()` 会先调用 `RuntimeComponentRegistry::validate()`，因此产品入口里的缺失依赖和依赖环会作为 `AsterRuntimeError::ComponentGraph` 失败，而不是带着错误图进入生产。

一个组件可以注册多个 shutdown phase（例如"停止接收 → flush 缓冲 → 关闭写入器"）：组件之间的执行顺序由依赖图决定，同一组件的多个 phase 按注册顺序执行，每个 phase 都有独立的状态和耗时报告。同一组件重复注册同名 phase 几乎一定是 bundle 被注册两次之类的事故，registry 拒绝第二次注册：`validate()`（因此 `AsterRuntime::builder().build()`）返回 `RuntimeComponentGraphError::DuplicateShutdownPhase`，进程不会启动（fail fast，#294）。

每个 startup phase 在 INFO 级 `startup_phase` span（`phase`、`policy`）里执行，每个 shutdown phase（含 registry 的组件 phase）在 INFO 级 `shutdown_phase` span（`phase`、有超时时的 `timeout_ms`）里执行；phase 自己的日志和 Forge 的“starting phase”（DEBUG）、“phase completed”（INFO，`elapsed_ms`）都由这个 span 承载，事件本身不重复 `phase` 字段。

```text
background_tasks
mail_outbox    -> depends_on background_tasks
audit          -> depends_on mail_outbox        (shutdown record, then writer drain)
database       -> depends_on background_tasks, mail_outbox, audit
```

上面的图假设产品把 `MAIL_OUTBOX_COMPONENT` 写进了 `AuditComponent::new` 的 `after`。即使按 `database, audit, mail_outbox, background_tasks` 的顺序注册，shutdown 仍会按 `background_tasks -> mail_outbox -> audit -> database` 执行。产品侧不应该再把注册顺序当成 shutdown 正确性的来源。

产品侧使用 `aster_forge_runtime::DatabaseRuntimeComponent`、`aster_forge_tasks::BackgroundTaskComponent`、`aster_forge_audit::AuditComponent` 这类领域组件，不要在入口里重复写 shutdown 注册逻辑，也不要为了拿 runtime shutdown token 自己实现一层 `AsterRuntimeComponent`。

边界约定：

- Forge 负责 registry、descriptor、health/shutdown 机械层。
- 产品侧负责资源创建、`AppState` 组合、业务 startup 顺序、审计和 API 响应格式。
- 子系统不要自己创建根 registry；只暴露组件类型或工厂。
- 产品入口尽量只声明 `.component(...)` 列表，不直接操作根 registry。
- 如果健康检查已经是产品 runtime component 的一部分，优先走 `RuntimeComponentRegistry`，这样 admin 组件目录、readiness、diagnostics 和 shutdown descriptor 使用同一份注册来源。
- `RuntimeComponentRegistry::validate()` 适合在产品自己的启动测试里单独调用；真实 `AsterRuntime` build 会自动校验。

## Cargo

```toml
[dependencies]
aster_forge_runtime = { git = "https://github.com/AsterCommunity/AsterForge" }
```

## AsterRuntime

源码：`src/lifecycle.rs`（模块私有，条目从 crate 根导出）

主要类型：

- `AsterRuntime`
- `AsterRuntimeBuilder`
- `RuntimeServiceComponent`
- `runtime_component`

`AsterRuntime` 是产品 entrypoint 使用的组合入口。它不创建 HTTP server、不拥有 `AppState`、不决定业务资源怎么初始化；它只把这些产品已经创建好的东西按统一 lifecycle 串起来：

- service component；
- termination signal 后的 service stop hook；
- runtime component registration；
- component graph validation；
- dependency-aware component shutdown；
- shutdown report logging。

`run()` 在 startup 之前先安装 termination signal listener（Unix）。平台拒绝安装（例如 seccomp
挡掉 signalfd）时，`run()` 直接返回 `AsterRuntimeError::SignalInstall { source }`，不再
折算成"收到信号后优雅退出、退出码 0"：编排层能从返回值看出启动失败。安装成功后 listener
交给后台任务等待信号。这条保证只覆盖 Unix：Windows 没有同步安装点，`SignalInstall` 的
安装函数在 Windows 上直接成功，真正的注册发生在后台等待任务里，注册失败只记录错误并
触发停止流程，不能当作完整的启动检查。

required startup phase 失败导致 startup abort 时，`run()` 不会直接返回：它会先
best-effort 执行一遍 `RuntimeComponentRegistry::shutdown()`（并记录 shutdown report），
让已经开始的组件（连接池、已 spawn 的 worker、缓冲写入器）走完自己的 shutdown phase，
然后才返回 `AsterRuntimeError::Startup`。shutdown 只运行已开始组件的 phase：

- 没有注册 startup phase 的组件（资源在注册/构造时就存在）永远视为已开始，照常 shutdown；
- 注册了 startup phase 的组件，任意一个 startup phase 开始执行（构造器被调用，包括失败
  或被取消中断的 phase）即视为已开始；若一个都没开始（startup 在它之前被取消，或更早的
  required phase 已 abort），它的 shutdown phase 被跳过，不出现在 `shutdown_report` 中。

因此已开始组件的 shutdown phase 仍需容忍自身后续 startup phase 未执行（例如只跑完第一个
startup phase 就被取消）；从未开始过的组件不会被调用 shutdown。

`AsterRuntime::run()` 在执行完全部 cleanup 后，如果任何 shutdown phase 失败或超时，
返回 `AsterRuntimeError::Shutdown { phase, source, report }`：`phase` 是第一个失败或超时的
phase，`source` 是它的错误，报告保留全部失败和后续数据库关闭顺序。
component shutdown hook 的构造或轮询 panic 也会转成 failed phase，后续 writer drain
和数据库关闭仍执行；报告不复制可能含产品数据的 panic payload。
best-effort hook 应在产品边界处理错误并显式返回成功；mandatory audit drain 失败会到达
调用方，不能仅记录日志后当作 runtime 成功。startup 中断时，`Startup` 错误带上失败的
`phase` 和它的 `source`，同时保留 `report` 和 `shutdown_report`，避免丢失清理阶段的次级失败。
startup phase 的构造/轮询 panic 遵循 required/optional 策略：required 中断后续 startup
并执行 shutdown，optional 记录失败后继续。`before_shutdown` hook panic 也不会跳过
component cleanup，最终返回 `AsterRuntimeError::BeforeShutdown { shutdown_report }`，
同时保留后续 drain/close 的失败。panic payload 不复制到这些公共报告。

service future panic 同样先执行产品 hook 和全部 component cleanup，再返回
`AsterRuntimeError::Service { shutdown_report, before_shutdown_panicked }`。
即使 service、hook、drain 同时失败，调用方仍能取得主失败及次级清理状态。
service 正常返回的值（包括产品自己的 `Result::Err`）在 cleanup 成功时保持原样。
service future 完成后的析构同样在隔离范围内，析构 panic 也不会跳过上述清理。
component shutdown 的 timeout 包含在 panic 隔离范围内：超时取消 pending future 时，
如果其析构 panic，该 phase 记为 `Failed(PhasePanicked)`，后续 drain/close
仍执行；普通超时仍记为 `TimedOut`。

`AsterRuntime` 显式持有 signal listener：service 结束后、cleanup
之前取消并 join listener，释放其 callback 持有的资源。取消 run future 时也会 abort
listener。signal callback 只负责停止 service，service 结束后可能被取消；其余收尾工作
应放入 component shutdown。
service 自行结束、panic 或 required startup abort 时，runtime 在清理前取消共享 root
token 及 service 显式传入的 token；后者与 root 不同时也不能替换组件收到的 root。
取消已经开始轮询的 run future 会同步取消这些 token（包括 startup 期间），但无法
异步执行 drain/join；需要等待 `run` 完整结束才能保证清理完成。

推荐的产品入口形态：

```rust
AsterRuntime::builder()
    .component(http_component(http_config, state.clone()))?
    .component(background_tasks_component(state.clone()))
    .component(mail_runtime_component(state.get_ref()))
    .component(audit_runtime_component(state.get_ref()))
    .component(aster_forge_runtime::DatabaseRuntimeComponent::new(
        state.get_ref().db_handles.clone(),
        &[BACKGROUND_TASKS_COMPONENT, MAIL_OUTBOX_COMPONENT, AUDIT_COMPONENT],
    ))
    .run()
    .await?;
```

`AsterRuntimeBuilder` 持有一个共享 shutdown token。组件拿它只有一条路：注册时调用 `registry.shutdown_token()`（后台任务组、config reload subscription 都这样拿）。`runtime_component_with_shutdown` 已删除（#608 review）；`try_runtime_component_with_shutdown(...)` 只用于构造可能失败的服务组件（绑定 HTTP 监听），类型上只接受 `RuntimeServiceComponent`。不需要失败路径的服务直接 `RuntimeServiceComponent::new(.., CancellationToken::new(), ..)`：服务停止时 runtime 会同时取消它的 token 和共享 token。产品入口只写普通 `.component(...)`。产品入口不要再手工创建和传递 root `CancellationToken`。

HTTP 组件通常是很薄的产品函数：产品负责创建 Actix `Server`，Forge 只接收 service future、共享 shutdown token 和 stop hook。

```rust
fn http_component(
    config: HttpRuntimeConfig,
    state: actix_web::web::Data<AppState>,
) -> TryRuntimeComponentWithShutdown<
    RuntimeServiceComponent<actix_web::dev::Server>,
    impl FnOnce(tokio_util::sync::CancellationToken) -> std::io::Result<RuntimeServiceComponent<actix_web::dev::Server>>,
    std::io::Error,
> {
    try_runtime_component_with_shutdown(move |shutdown_token| {
        build_http_component(config, state, shutdown_token)
    })
}

fn build_http_component(
    config: HttpRuntimeConfig,
    state: actix_web::web::Data<AppState>,
    shutdown_token: tokio_util::sync::CancellationToken,
) -> std::io::Result<RuntimeServiceComponent<actix_web::dev::Server>> {
    let shutdown_data = actix_web::web::Data::new(shutdown_token.clone());
    let server = build_actix_server(config, state, shutdown_data)?;
    let handle = server.handle();
    Ok(RuntimeServiceComponent::new(
        "http",
        RuntimeComponentKind::Core,
        server,
        shutdown_token,
        move || async move {
            handle.stop(true).await;
        },
    ))
}
```

普通组件由子系统暴露成一个类型，只实现 `RuntimeComponentBundle`；`AsterRuntimeBuilder::component` 对所有 bundle 有一个统一实现，调用方只看到 `.component(...)`，测试里同一个值也能 `register_bundle`。不要再为组件类型手写 `AsterRuntimeComponent`（与统一实现冲突，编译不过）；它只留给服务组件和 `runtime_component_with_shutdown` 这类工厂。

```rust
impl RuntimeComponentBundle for DatabaseRuntimeComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry, _: Registration) {
        // registry.component(DATABASE_COMPONENT).kind(..).depends_on_all(..).health(..).shutdown_once(..)
    }
}
```

如果产品有多个带资源的子系统，建议让各自业务模块暴露 domain component factory。入口可以按领域列出组件，但不要在入口里手工注册 shutdown phase 或直接操作 root registry：

```rust
pub fn mail_runtime_component(
    state: &AppState,
) -> aster_forge_mail::MailOutboxComponent<ProductMail> {
    state.mail_outbox.component(
        aster_forge_tasks::TaskConsumerConfig::default(),
        &[aster_forge_tasks::BACKGROUND_TASKS_COMPONENT],
    )
}

pub fn audit_runtime_component(state: &AppState) -> aster_forge_audit::AuditComponent<AppState> {
    aster_forge_audit::AuditComponent::new(
        state.audit_writer.clone(),
        &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
        state.clone(),
        audit::lifecycle_entry, // fn(&AppState, ServerLifecycle) -> Option<AuditLogCreate>
    )
}
```

这样入口只表达“HTTP + tasks + mail + audit + database”，资源拆解留在各自业务模块里。`audit -> mail_outbox` 这类依赖由产品在 `AuditComponent::new` 里显式传入（`after`）。需要持有整个 Actix state 的组件可以 clone `web::Data<AppState>`；只需要 database/runtime config/sender 的组件应该从 `&AppState` 抽最小资源，避免为方便而多包一层 `Arc` 或 clone 整个 state。

这就是 Forge runtime 的目标形态：产品入口只声明“有哪些组件”，组件自己把 health、startup、task、shutdown 和 descriptor 注册进 Forge registry。记录 server shutdown audit、drain mail outbox、drain audit writer、close database 这类生命周期动作应该属于各自 component，不应该散落在入口的裸 `before_shutdown` hook 里。Forge 不替产品创建资源，也不把业务 shutdown 动作藏在框架默认值里。

## 健康检查

源码：`src/health.rs`（`health/report.rs`、`health/registry.rs`）（模块私有，条目从 crate 根导出）

主要类型：

- `HealthStatus`
- `HealthComponentReport`
- `HealthComponentDetail`
- `SystemHealthReport`
- `HealthCheckDescriptor`
- `HealthCheckOptions`
- `HealthCheckRequirement`
- `HealthCheckScope`
- `HealthCheckScopes`
- `HealthMetricsRecorder`

### 报告模型

Forge 只提供健康报告模型和聚合规则：

- `Healthy`、`Degraded`、`Unhealthy` 三种状态。
- 通过 `HealthStatus::as_str()` 提供稳定的 wire value。
- `HealthComponentReport::healthy()` / `degraded()` / `unhealthy()` 构造单个组件报告。
- `HealthComponentReport::with_duration()` 可以附加产品侧已经测得的耗时；如果未设置，registry 会填入实际执行耗时。
- `HealthComponentReport::with_detail()` 可以附加 typed 结构化诊断信息，例如 cache backend、storage driver、queue depth、latency。
- `HealthComponentReport::detail()` 可以按 key 读取 typed 诊断值。
- `HealthComponentReport::duration_seconds()` 把组件耗时转成 metrics 友好的秒数。
- `SystemHealthReport::status()` 返回最差状态。
- `SystemHealthReport::has_issues()` 判断是否有问题。
- `SystemHealthReport::duration_seconds()` 把整体耗时转成 metrics 友好的秒数。
- `SystemHealthReport::summary()` 生成简洁的运维摘要。
- `SystemHealthReport::details()` 生成所有组件的诊断明细。
- `SystemHealthReport::issue_summary()` 只汇总 degraded/unhealthy 组件。
- `SystemHealthReport::issue_details()` 只输出 degraded/unhealthy 组件明细。
- `SystemHealthReport::record_metrics()` 通过产品提供的 `HealthMetricsRecorder` 桥接 metrics backend。

### 注册式运行器

健康检查只通过组件注册（`registry.component(name).health(check_name, options, check)`），由 `RuntimeComponentRegistry::run_health(scope)` 运行；内部的检查表是 crate 私有的（`HealthCheckRegistry`、`HealthCheckRegistryBuilder`、`register_required` / `register_optional` / `register_with_options` 已从公开 API 删除，#608、API 审计 #8）。运行时负责：

- 并发执行健康检查。
- 按注册顺序返回组件报告。
- 按 `HealthCheckScope` 选择 liveness、readiness 或 diagnostics 检查。
- 对每个检查应用独立超时。
- 将超时和 panic 映射成组件报告。
- 聚合成 `SystemHealthReport`。
- 通过组件 descriptor 的 `health_checks` 暴露注册信息，方便 admin UI、诊断 API 或 metrics catalog 展示。

推荐接入方式同样是 component 风格：共享子系统提供健康组件（`DatabaseHealthComponent`、`CacheHealthComponent`），产品侧把它们注册到 `RuntimeComponentRegistry`。

```rust
let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
registry
    .register_bundle(aster_forge_runtime::DatabaseHealthComponent::new(reader_db.clone()))
    .register_bundle(aster_forge_cache::CacheHealthComponent::new(cache.clone()));

let report = registry.run_health(HealthCheckScope::Diagnostics).await;
```

产品侧也可以继续定义自己的聚合 component，例如 `core_health_component(state)`，在内部组合数据库、缓存和产品特有检查。这样入口代码看到的是稳定 component，而不是分散的手写注册函数。

`HealthCheckRequirement` 用来区分框架级失败语义：

- `Required`：超时或 panic 视为 `Unhealthy`。
- `Optional`：超时或 panic 视为 `Degraded`。

`HealthCheckOptions` 是 `.health(..)` 的选项，一个检查是否必需、超时和 scope 都在这里：

- `HealthCheckOptions::required(timeout)`：关键组件，失败影响 readiness 或整体健康。
- `HealthCheckOptions::optional(timeout)`：可选组件，失败通常表示降级。
- `.with_scopes(HealthCheckScopes::readiness_and_diagnostics())`：声明检查在哪些视图里执行。

常见 scope 约定：

- `Liveness`：只判断进程是否活着，通常不做数据库、缓存、外部服务探测。
- `Readiness`：判断实例能否接收流量，例如 database ping。
- `Diagnostics`：完整运维诊断，例如 database、cache、storage、mail、tasks。

产品 crate 仍然自己决定要检查哪些组件。比如服务在产品侧注册 database 和 cache 探针，`/readyz` 执行 `Readiness` scope，runtime health task 执行 `Diagnostics` scope，然后把返回值交给 Forge 的报告模型。

示例：

```rust
use std::time::Duration;

use aster_forge_runtime::{
    HealthCheckOptions, HealthCheckScope, HealthCheckScopes, HealthComponentReport,
    RuntimeComponentRegistry,
};

let mut registry = RuntimeComponentRegistry::new();
registry.component("database").health(
    "database",
    HealthCheckOptions::required(Some(Duration::from_secs(5)))
        .with_scopes(HealthCheckScopes::readiness_and_diagnostics()),
    || async { HealthComponentReport::healthy("database", "database ping succeeded") },
);

let report = registry.run_health(HealthCheckScope::Diagnostics).await;
assert_eq!(report.summary(), "database healthy");
```

产品侧把 health report 映射到 task outcome、HTTP response 或 admin DTO 时，优先使用这些投影 helper。Drive 和 Yggdrasil 的 runtime health task 都直接使用 `issue_summary()` / `issue_details()` 把异常组件写进失败记录，同时保留产品自己的 task result 类型。结构化 component details 应该继续透传到产品 task/admin DTO，避免 cache backend、storage driver、queue depth 这类诊断值只停留在日志里。

AsterDrive 的完整 diagnostics component 由产品 health service 组装，而不是在 runtime task 或 `main.rs` 里逐个调用检查：

```rust
pub fn primary_health_component<S>(state: S) -> impl RuntimeComponentBundle + Send + 'static
where
    S: RemoteProtocolRuntimeState + Clone + Send + Sync + 'static,
{
    let database = aster_forge_runtime::DatabaseHealthComponent::new(state.writer_db().clone());
    let cache = aster_forge_cache::CacheHealthComponent::new(state.cache().clone());

    move |registry: &mut RuntimeComponentRegistry| {
        registry.register_bundle(database).register_bundle(cache);
        registry
            .component("remote_nodes")
            .kind(RuntimeComponentKind::Product)
            .health(
                "remote_nodes",
                HealthCheckOptions::required(None).with_scopes(HealthCheckScopes::diagnostics()),
                move || {
                    let state = state.clone();
                    async move { check_remote_nodes_component(&state).await }
                },
            );
    }
}
```

这里 database/cache 机械层直接来自 Forge，remote node probe 和其统计语义仍由 Drive 拥有。Drive 已删除本地 `HealthStatus`、`HealthComponentReport`、`SystemHealthReport` 复制实现；产品侧只保留稳定的任务持久化/API DTO，并在边界把 Forge report 投影进去。不要为了保留旧模块路径再导出 Forge health 类型，也不要写同签名转发 helper。

### Typed Detail Schema

`HealthComponentDetail` 是 Forge 提供的公共 schema，产品侧不要再复制一套 detail value 类型。推荐做法是产品 DTO 直接使用 `Vec<aster_forge_runtime::HealthComponentDetail>`，只在产品侧保留自己的 component/status 外壳。

当前支持的 `HealthComponentDetailValue`：

- `Text(String)`：backend、driver、region、mode 等文本值。
- `Integer(i64)`：允许负数的计数或偏移。
- `Unsigned(u64)`：queue depth、pending count、retry count 等非负数。
- `Boolean(bool)`：开关、fallback active 等布尔状态。
- `DurationMillis(u64)`：latency、lag、age、timeout 等耗时，单位固定为毫秒。

序列化后的 JSON 形状稳定，方便 admin UI 按类型展示：

```json
[
  { "key": "backend", "value": { "type": "text", "value": "redis" } },
  { "key": "queue_depth", "value": { "type": "unsigned", "value": 12 } },
  { "key": "latency", "value": { "type": "duration_millis", "value": 42 } }
]
```

产品侧如果需要展示文本，可以用 `HealthComponentDetailValue::display_value()`。如果需要按类型渲染，应直接 match `HealthComponentDetailValue`，不要解析字符串。

### Metrics Bridge

Forge 不直接依赖具体 metrics backend。产品侧可以给自己的 recorder 或 adapter 实现 `HealthMetricsRecorder`：

```rust
use aster_forge_runtime::{
    HealthComponentReport, HealthMetricsRecorder, HealthStatus, SystemHealthReport,
};

struct ProductHealthMetrics<'a>(&'a ProductMetrics);

impl HealthMetricsRecorder for ProductHealthMetrics<'_> {
    fn record_health_report(
        &self,
        scope: &'static str,
        status: HealthStatus,
        duration_seconds: f64,
    ) {
        self.0.record_health_report(scope, status.as_str(), duration_seconds);
    }

    fn record_health_component(
        &self,
        scope: &'static str,
        component: &HealthComponentReport,
        duration_seconds: f64,
    ) {
        self.0.record_health_component(
            scope,
            component.name,
            component.status.as_str(),
            duration_seconds,
        );
    }
}

let report = SystemHealthReport::new(Vec::new());
report.record_metrics("diagnostics", &ProductHealthMetrics(metrics));
```

这样 Forge 定义稳定的 health report/metrics 语义，并通过 `aster_forge_metrics` 提供可选 backend。产品仓库只负责在入口选择 metrics feature、挂载观测 endpoint，并保持业务 label 低基数。

新实例接口通过 `aster_forge_metrics/runtime-health` 让 `InfrastructureMetricsRecorder` 实现 `aster_forge_runtime::HealthMetricsRecorder`，并在 health service 完成 `Readiness` 或 `Diagnostics` scope 后调用 `SystemHealthReport::record_metrics()`。Prometheus 指标保持低基数：

- `health_report_status{scope}`：aggregate status，`healthy=0`、`degraded=1`、`unhealthy=2`。
- `health_report_duration_seconds{scope,status}`：aggregate health run duration。
- `health_component_status{scope,component}`：component status，`healthy=0`、`degraded=1`、`unhealthy=2`。
- `health_component_duration_seconds{scope,component,status}`：component check duration。

## Buffered Batch Writer

源码：`src/buffered.rs`（模块私有，条目从 crate 根导出）。主入口为调用方持有的
`ManagedBatchWriter<T, E>`，`T: Clone` 用于在持久化期间保留原始记录。

```rust
use std::time::Duration;
use aster_forge_runtime::{BufferedBatchConfig, ManagedBatchWriter, OverflowPolicy, SinkReplay};
use tokio::time::Instant;

let writer = ManagedBatchWriter::new(
    BufferedBatchConfig::new(4096, 100, Duration::from_secs(1)),
    OverflowPolicy::Reject,
    SinkReplay::Idempotent, // 同一条记录写两次等于写一次；做不到就用 NotIdempotent
    None, // 可选：调用方创建的有界 mpsc 事件通道
    |records: Vec<String>| async move {
        // 调用持久化 adapter；失败返回 WriteFailure<E> 并保留原始 E。
        persist(records).await
    },
);
writer.start().await?;
let admission = writer.record("record".to_owned()).await?;
writer.flush(Instant::now() + Duration::from_secs(5)).await?;
let report = writer.stop(Instant::now() + Duration::from_secs(5)).await;
```

生命周期：`Created → Running → Draining → Stopped`。构造函数不创建 task、timer，
也不调用 sink；`start()` 仅允许一次。`begin_drain()` 关闭 admission；`flush(deadline)`
等待确认但不关闭 admission；`stop(deadline)` 关闭 admission、限时 drain，然后取消并
join 唯一 worker。重复或并发 stop 共用同一 task handle，worker 结束后才允许关闭依赖。
每次 flush 在 future 首次 poll 时固定已接受范围，分别检查 batch 和 direct 的确认进度；
后续入队或直写不会延长本次等待，后续范围的失败也不会污染已确认的结果。
强制部分批次按已请求的 watermark 截断，单次 flush 不会把后续记录带入同一事务。
多个 flush 可以同时等待各自范围，且正常 threshold/timer 写入仍可独立进行。
过期 deadline 不会发起新的强制写入；已确认或空范围可以立即成功。
取消 flush、stop 或 direct-write 等待方不会丢弃已接受记录；后续 stop 仍可 join worker。
丢弃 owner 会取消并 abort worker，正常 shutdown 应显式 stop 以等待其清理完成。
Sink future 必须协作式执行，不能在 poll 中执行不返回的阻塞代码。

容量包含正在写入且尚未确认的批次；零 capacity / batch size 归一为一。
达到阈值立即 flush，部分批次从首条记录入队开始计时。每次 sink 调用最多 batch size
条，成功 chunk 移出队列，失败 chunk 和后续记录继续保留。ready batch 和 direct lane
轮换执行，避免连续 overflow 饿死队列。worker 每批消耗 Tokio cooperative budget，
即使 sink 连续立即返回，也会周期性让出执行器，让 owner deadline 和取消任务获得调度。

溢出策略由调用方选择：

- `OverflowPolicy::Reject`：返回 `RecordError::Full(record)`，记录未被接受。
- `OverflowPolicy::DirectWrite`：使用额外一个有界 overflow slot，由同一 worker 执行
  单条写入；slot 已占用时仍返回 Full，不创建额外 task 或无限等待队列。调用方最多等 5 s
  （`DIRECT_WAIT`），之后返回 `RecordError::DirectPending`，记录仍由 worker 写完。
- `RecordAdmission::Queued` 仅确认内存接收；`DirectPersisted` 仅确认这一条 overflow
  记录，不能据此认为 queued batch 已持久化。取消 direct 等待方不会取消已接受的记录。

`WriteFailure<E>` 保留具体错误、sink 给的静态 `reason`、存储的原生错误码和分类（#457）：

| 分类 | `SinkReplay::Idempotent` | `SinkReplay::NotIdempotent` |
| --- | --- | --- |
| `NotCommitted`：什么都没提交 | 保留，一直重写到成功 | 同左 |
| `UnknownCommit`：可能已提交（应答丢失、sink panic、单次写入超时） | 保留，一直重写到成功 | 不重写，lane 阻塞到 `stop`，必须先核对 |

- **保留（hold）**：记录留在 lane 队首，250 ms 后重写，间隔翻倍，最长 5 s，带抖动，没有次数上限；原因消除后自动恢复，不需要重启。
- **不隔离单条记录**：批量写入失败时存储说不出是哪条记录的问题，猜错就会在故障时把正常记录移走。所以某条记录的内容一直被存储拒绝时，batch lane 会一直停在它前面；记录要在 admission 之前校验。queue 满后，`OverflowPolicy::DirectWrite` 且 slot 空闲时，后面的记录仍能逐条走 overflow slot；否则返回 `Full`。
- **批次大小**：每失败一次，下一次的条数减半，直到一条，用来排除批次大小这个原因；连续成功 8 批后翻倍，直到配置值。
- **单次写入时限**：幂等 sink 的一次写入超过 60 s 就丢弃并重写，被丢弃的那次之后仍可能提交。慢存储靠减半脱困；只写一条记录也总要 60 s 以上的存储永远写不成功。非幂等 sink 没有时限。
- **drain**：立即结束退避；之后的失败每 250 ms 重写一次（批次照常减半），直到写完或到 `stop` 的 deadline，所以存储故障期间 `stop` 会用满 deadline。结束时仍未写入的 lane 各记一条 WARN。
- **sink 以外的 panic**（例如记录的 `Clone`）：两条 lane 按 `UnknownCommit` 处理，worker 以同样的退避继续运行。

重试期间 admission 仍按容量和 overflow 策略执行；direct 写入第一次失败（5 s 内）就返回给调用方，记录占住唯一的
overflow slot，在后台重试。`flush(deadline)` 在 deadline 内等待重试，超时返回 `Deadline`，原始失败在快照里。

**告警**：主信号是 `snapshot().oldest_pending_age`，最老的未确认记录等了多久；不管卡在哪里它都会增长。快照还有
queued、`retries`、`refused`（按 `full` / `not_running` 计数）、`batch_held_for` / `direct_held_for`、下次尝试时间，
以及某次尝试可能已提交的条数（`batch_may_have_committed` 条数 / `direct_commit: CommitRisk::{Clear, MayHaveCommitted}`，后来的失败不会清掉它）。
有 failure 而没有 retry 表示 lane 已阻塞。日志：一次 hold 的第一次失败 WARN，重试 DEBUG；持续一分钟且单条写入也失败后
ERROR，之后每五分钟一次；sink panic 和阻塞的 lane 立即 ERROR；恢复 INFO。批次条数还没恢复到配置值时的新失败只记 DEBUG。
direct 的第一次失败返回给调用方。日志只有分类、错误码、条数和时长，没有错误文本和记录内容。

一个 lane 失败时，flush 仍会尝试 drain 另一个正常 lane。`unconfirmed()` 返回原始未确认记录，
应在 stop 后读取稳定恢复快照。队列是内存机制，Queued 不提供进程崩溃后的持久化保证。

Observer 只接收调用方创建的有界 `mpsc::Sender<BufferedWriterEvent>`，内部使用
`try_send`，不执行用户 callback。慢消费、consumer panic 或通道关闭只增加
`observer_events_dropped`，不会阻塞持久化。

旧的隐式 `BufferedBatchWriter<T>` 已删除。迁移时显式持有 owner、调用 start/stop，
让 sink 返回分类错误，并处理 admission、flush 和 drain 结果。该模块不定义产品记录、
产品错误映射或 mandatory/best-effort 策略。

测试覆盖无 runtime 构造、显式 startup、阈值和延迟、容量与 overflow、失败保留和安全
重试、未知提交、panic、取消、并发 producer/stop、observer 隔离和依赖关闭顺序。
flush 边界还覆盖独立确认进度、多个等待范围、后续 admission/failure、部分批次边界、
空范围和已过期 deadline；生命周期覆盖正常/产品错误退出、service/hook 双重 panic、
独立 token、startup/run 取消及数据库关闭顺序。
对抗测试还覆盖两条 lane 同时失败时两种分类的全部组合（非幂等 sink 的 UnknownCommit 从不重放）、减半和恢复、慢 sink、
单次写入时限的两侧、panic 后的退避和告警升级。

## Startup

源码：`src/startup.rs`（模块私有，条目从 crate 根导出）

启动阶段只通过组件注册：`registry.component(name).startup(phase, policy, ..)`，由 `AsterRuntime` 按注册顺序执行（依赖只决定关机顺序：一个组件的启动阶段要用到另一个组件时，先注册被用的那个，例如先注册 `AuditComponent`，再注册会记审计的组件）。`StartupCoordinator` 是 crate 私有的；`run_required_startup_phase`、`run_optional_startup_phase` 和 `StartupPhaseOutcome` 已删除，Forge 和产品都没有调用方（#608、API 审计 #8）。产出资源的初始化（数据库句柄、`AppState`）留在产品入口里，在建 runtime 之前完成。

公开的类型：

- `StartupReport`、`StartupPhaseReport`、`StartupPhaseStatus`
- `StartupPhaseFailurePolicy`：`Required` 失败时停止后续 phase，runtime 不启动；`Optional` 失败记进报告（`SkippedAfterFailure`，WARN），继续启动
- `PhaseError`、`PhasePanicked`（`src/phase.rs`，startup 和 shutdown 共用）
- `RuntimeTempDirError`（`InvalidScope { problem: RuntimeTempScopeProblem }`、`Io`）
- `ensure_runtime_temp_dir()`
- `create_runtime_temp_dir_guard()`

每个 phase 在 `startup_phase` span 里执行：开始（DEBUG）、完成耗时（INFO `elapsed_ms`）；required phase 的失败在折叠进报告时记一次 ERROR。

### Runtime 临时目录

`ensure_runtime_temp_dir()` 用 Forge 的 `_runtime` 临时目录布局创建启动时需要的短命运行时目录：

```rust
let runtime_dir = aster_forge_runtime::ensure_runtime_temp_dir(&config.server.temp_dir)
    .await
    .map_err(|error| {
        AsterError::config_error(format!("failed to create runtime temp dir: {error}"))
    })?;
```

Forge 只负责目录布局和 IO 操作。清理时机、错误映射、是否在启动前或 shutdown 后清理，仍由产品侧决定。

如果是单次操作需要临时目录，可以用 `create_runtime_temp_dir_guard()` 创建 scope-local 目录：

```rust
let temp_dir = aster_forge_runtime::create_runtime_temp_dir_guard(
    &config.server.temp_dir,
    "thumbnail",
    "thumbnail render temp dir",
)
.await
.map_err(|error| AsterError::config_error(error.to_string()))?;

let work_dir = temp_dir.path();
```

这个 helper 创建的是 `temp_root/_runtime/<scope>/<random-token>`，并返回
`aster_forge_utils::raii::TempDirGuard`。guard drop 时只清理这一层操作目录，不会删除共享的
`_runtime` 根目录。`scope` 只允许非空 ASCII 字母、数字、`-` 和 `_`，避免公共 API 被路径片段穿透。

## Shutdown

源码：`src/shutdown.rs`（模块私有，条目从 crate 根导出）

关闭阶段同样只通过组件注册（`.shutdown(..)`、`.shutdown_once(..)`），由 `AsterRuntime` 按组件依赖图执行。终止信号的等待和处理（`wait_for_termination_signal`、`spawn_termination_signal_handler`、`TerminationSignal`、`RuntimeSignalError`）和 `log_shutdown_report` 是 crate 私有的，`AsterRuntime` 自己安装 signal handler；`ShutdownCoordinator` 和 `ServiceLifecycle` 已删除，没有调用方（#608、API 审计 #8）。

公开的类型：

- `ShutdownReport`（`has_failures()`）
- `ShutdownPhaseReport`
- `ShutdownPhaseStatus`：`Succeeded`、`Failed(Arc<dyn Error + Send + Sync>)`（phase 返回的原始错误，或 panic 时的 `PhasePanicked`）、`TimedOut`

终止信号：Unix `SIGINT`、`SIGTERM`，非 Unix 平台上的 `Ctrl+C`。收到信号后 runtime 取消共享 token 并执行服务组件的 stop 回调（例如 `server.handle().stop(true)`）。

phase 构造、轮询、完成后的析构、超时取消时的析构 panic 均生成 failed phase，后续阶段继续执行；报告记录 `PhasePanicked`，不复制 panic payload。

产品 crate 仍然自己决定实际 shutdown 动作（停止后台任务、flush、关闭外部连接），作为组件的 shutdown phase 注册。

## 错误边界

phase 错误按上文“Phase 错误”保留原始类型：`ShutdownPhaseStatus::Failed` 和
`StartupPhaseStatus::Failed` 保存 phase 返回的错误，`AsterRuntimeError` 的 `Display` 只说明哪个
phase 失败，原因在 `source()` 里。
产品 crate 应该在边界上把它们映射成自己的错误类型或日志格式。

## 测试

共享测试覆盖：

- 健康状态 wire value。
- 健康报告聚合。
- 健康注册表的顺序执行和超时映射。
- startup phase 的 required/optional 失败策略和有返回值 phase。
- component graph 的缺失依赖、依赖环、dependency-aware shutdown 顺序。
- shutdown coordinator 的顺序执行、超时和一次性句柄消费。
- 终止信号标签。
- runtime lease 竞态（#240）：不靠并发 spawn 碰调度。`tests/runtime_lease_table/interleavings.rs`
  在三种后端上用 pause point（`runtime_lease_acquire.after_insert`、`runtime_lease_acquire.after_read`）
  停住 claimant，按脚本顺序执行另一方，每种顺序单独断言：多个接管者读到同一 generation 后按不同顺序放行、
  同一 owner 的重获读到同一 generation 与下一 generation、接管对续约和对释放的各个先后、接管读与写之间的
  受保护写入。两个 compare-and-set 排在同一行锁后、由数据库决定先后的情形在 `races.rs`（PostgreSQL、
  MySQL）里用 `aster_forge_db::testing::lock_wait` 确认两个 session 都在等锁后再放行持锁事务。

产品测试仍然应该覆盖自己的 startup 资源初始化、health probe 和 component graph。产品入口如果使用 `AsterRuntime`，建议至少有一个测试覆盖注册出的 component 名称和关键依赖。

## 参考项目

- AsterYggdrasil：使用 Forge 的 health registry、startup phase helper、`AsterRuntime` 和 dependency-aware component shutdown。数据库连接、cache health、mail outbox drain、audit manager flush、background task shutdown 的资源创建和业务语义仍留在产品代码里，但入口只注册 component。
