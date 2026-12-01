# aster_forge_test

`aster_forge_test` 提供 Aster 产品共享的集成测试基础设施：隔离临时目录、文件型 SQLite fixture、可复用 Docker 容器（testcontainers）、跨进程容器状态登记、真实子进程 guard 和异步等待工具。目标是让每个产品的测试套件不必重复实现测试资源命名、生命周期清理、容器复用、状态锁、孤儿资源清理和进程日志收敛。

这是独立发布的测试支持 crate，产品只应将其作为 dev-dependency 使用。所有失败路径直接 panic，因为测试设施出错时测试本来就不该继续。

## 适用场景

- 集成测试需要真实 Redis / PostgreSQL / MySQL / Mailpit，而不是 mock。
- 多次 `cargo test` 之间复用同一个容器，避免每次启动几秒的开销。
- 多个 checkout / worktree 并行跑测试，容器名不能互相打架。
- 测试进程在容器里创建了 per-test 资源（如独立数据库），后续运行需要清理已退出进程留下的孤儿资源。
- E2E 需要启动一个或多个真实服务进程，并在失败时自动附带 stdout/stderr 尾部。
- 测试需要跨平台唯一临时目录，或需要把 SQLite 主文件与 WAL/SHM/journal sidecar 一起清理。

不适合放在这里的内容：

- 产品自己的测试模型、fixture、seed 数据。
- 产品语义的资源命名规范（数据库名、key 前缀仍由产品侧决定）。
- CI 编排逻辑（service container 怎么起是 CI 的事）。

## 临时文件系统 fixture

`temp` 模块默认可用，不需要 Cargo feature：

```rust
use aster_forge_test::temp::{SqliteTestDatabase, TestTempDir};

let directory = TestTempDir::new("config-loader");
let config_path = directory.join("data/config.toml");

let database = SqliteTestDatabase::new("repository-case");
let db = sea_orm::Database::connect(database.url()).await?;
// ... assertions ...
db.close().await?;
```

- `TestTempDir::new(scope)` 在平台临时目录下创建带 PID、进程内计数器和时间戳的隔离目录。
- `TestTempDir::new_in(root, scope)` 用于必须位于项目目录下的测试，例如验证相对配置路径；清理仍由 guard 负责。
- `TestTempDir` 复用 `aster_forge_utils::raii::TempDirGuard`，不重复实现资源回收。
- `SqliteTestDatabase` 把数据库放进独立目录，drop 时主文件、journal、WAL 和 SHM sidecar 会随目录一起清理。
- SQLite URL 使用 percent-encoded `sqlite:` opaque path，Windows drive letter、反斜杠、空格和 URL 保留字符不会改变文件名语义。
- Windows 会锁住仍然打开的 SQLite 文件；测试必须先显式关闭连接池，再让 fixture 离开作用域。

## Cargo feature

无默认 feature。

- `containers`：启用共享容器状态机（fs2 文件锁、PID 登记、租约清理）。
- `process`：启用真实子进程 guard 和 loopback 临时端口分配。
- `redis` / `postgres` / `mysql`：启用对应数据服务的容器 helper，各自隐含 `containers`。
- `smtp`：启用 Mailpit 容器、SMTP endpoint、消息清理和消息计数 API，隐含 `containers`。
- `logs`：启用局部日志捕获，并显式启用所需的 `tracing/std`；独立消费时不依赖其他 crate 的 feature 合并。

```toml
[dev-dependencies]
aster_forge_test = { git = "https://github.com/AsterCommunity/AsterForge", features = ["redis"] }
```

## 最小示例

```rust
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};
use std::sync::OnceLock;

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("myproduct-cache"))
}

#[tokio::test]
async fn works_against_real_redis() {
    let container = RedisTestContainer::start(test_suite()).await;
    let client = redis::Client::open(container.url()).unwrap();
    // ... 用真实连接跑断言
}
```

PostgreSQL 测试应让 Forge 持有隔离库生命周期，产品只运行自己的 migration 和 seed：

```rust
let postgres = PostgresTestContainer::start(test_suite()).await;
let database = postgres.create_database("myproduct_case_123").await;
let connection = database.connect().await;
// ... product migration and assertions
connection.close().await.unwrap();
database.cleanup().await;
```

需要复用已经完成 migration/seed 的模板库时，模板内容仍由产品负责，Forge 只负责安全建库、登记和清理：

```rust
let database = postgres
    .create_database_from_template("myproduct_case_456", "myproduct_template")
    .await;
```

跨进程复用 migration template 时，PostgreSQL 和 MySQL 都提供
`ensure_schema_template(spec, initialize)`。Forge 持有跨进程锁，比较 container identity、
迁移指纹与 producer version，在五秒总预算内执行连接、查询与关闭探活，清理旧库/中断构建遗留库，再建库并原子
发布 fixture 状态。产品只提供 `SchemaFixtureSpec` 和运行 migration/seed 的回调：

```rust
use aster_forge_test::fixture::SchemaFixtureSpec;

let template = container.ensure_schema_template(
    SchemaFixtureSpec {
        fixture: "migration-template",
        resource: "myproduct_template", // 产品决定资源名；同一 fixture 的调用方须共享此契约
        fingerprint: env!("ASTER_TEST_SCHEMA_FINGERPRINT"),
        producer_version: env!("CARGO_PKG_VERSION"),
    },
    |db| async move {
        product_migrations(&db).await;
        product_seed(&db).await;
    },
).await;
```

回调创建的连接须在返回前关闭；Forge 关闭传入的 connection。PostgreSQL 使用
`create_database_from_template` 创建独立测试库；MySQL 可用返回的模板库加载产品所需的
schema snapshot，账号授权和 seed 选择仍归产品。指纹哈希哪些迁移源由产品的 build.rs
决定；迁移内容变化必须改变 fingerprint，模板生成机制变化必须改变 producer version。

非数据库 fixture 可使用 `fixture::ensure_template_locked`，通过
`TemplateFixtureSpec` / `TemplateFixtureActions` 注入 probe/build/cleanup。文件锁通过 blocking pool 单次非阻塞尝试获取，争用时异步等待重试，避免等待者占满
线程池并阻止持锁构建执行文件操作。状态损坏仍 fail-fast；
构建 panic/取消时不发布状态，下一次调用先清理确定名称的未完成资源。

## 容器复用与隔离

PostgreSQL、MySQL、Redis 在每个 checkout 只有一个共享的可复用容器，suite 名不再决定这些容器，只为进程登记和 per-process 资源划分命名空间。Mailpit 例外：每个 suite 一个共享容器（见下文）。

- **checkout 与 repository**：checkout 是当前工作目录所属的 Cargo workspace 根：向上最近的声明了 `[workspace]` 的 `Cargo.toml` 所在目录，没有时取最近的 `Cargo.toml` 目录（成员目录里残留的 `Cargo.lock` 不影响判断；不读取 `package.workspace`，通过它指向非祖先目录 workspace 根的成员会得到独立的 checkout 与容器），所以同一 Cargo workspace 的所有 package 共享容器（Cargo 在各自 package 目录运行测试二进制，旧实现因此按 crate 各起一个）。repository 是 git common dir，同一 clone 的所有 worktree 相同；没有 git 时退回 checkout。并行 worktree 仍各自持有独立容器。
- **容器名**：槽位名为 `aster-test-{repository-name}-{checkout 前 12 位}-{backend}[-{partition}]-{fingerprint 前 12 位}-{state-dir 前 8 位}`，其中 `partition` 只有 Mailpit 使用（suite 名前缀加完整名称哈希），`state-dir` 是 lifecycle 状态目录的哈希（临时目录不同的进程使用不同的锁，也就使用不同的容器）；槽位名同时是 `{slot}.lock` / `{slot}.json` 的文件名。容器名是槽位名，generation 大于 0 时追加 `-g{generation}`（见下文）。fingerprint 是镜像、端口、绑定地址、环境变量、命令、shm 大小与 lifecycle 格式版本的稳定哈希（FNV-1a，不依赖 `DefaultHasher`），容器契约变化即选择新容器。
- **数据保留**：容器数据在运行之间保留，测试 key / 数据库名必须带每次运行都不同的前缀：PID 会被复用、计数器每次进程启动都从 0 开始，因此要再加时间戳或随机值（例如 pid + 纳秒时间戳 + 自增计数，与本 crate 测试 helper 的做法一致）。同一 checkout 的不同 suite 共享服务器，物理资源名要在 checkout 内唯一。
- **schema template 按服务器加锁**：`ensure_schema_template()` 的锁与状态按“服务器 + 物理库名”划分（共享容器用稳定的槽位名，独占容器用容器名），不按 suite 划分，所以端口变化不会产生新状态，共享与独占服务器互不失效。状态记录拥有者 `suite/fixture` 与服务器身份（URL 加 Docker 容器 ID，容器被替换后即使端口复用也会变化，旧实例的拥有者记录随之失效）；建库前先在物理锁内发布“构建中”的拥有者记录，构建被取消后原拥有者可以重试，其他 fixture 仍得到冲突；没有本服务器上的所有权记录时，先通过管理连接查询目录（PostgreSQL `pg_database`、MySQL `information_schema.SCHEMATA`）判断该库是否存在：存在则拒绝构建，查询失败或超时也拒绝（绝不当作“不存在”），这两种情况都不会进入 `DROP DATABASE`；只有确认不存在时，后续 cleanup 才会执行 `DROP DATABASE IF EXISTS`（此时没有可删除的库）；另一个 suite 或 fixture 用同一物理库名时直接报冲突（panic），不会先清理再重建而删掉别人的模板。同一 suite/fixture 改用新的物理库名时，先在新名称上确立模板（被其他拥有者拒绝时不动旧模板），新模板建成后先把旧库记为 retired，再把新模板提交为当前模板，最后删除仍有状态且归该拥有者的旧库并清除 retired 记录。任何一步被中断，下一次调用要么看到旧库仍是当前模板（retired 记录作废），要么看到新模板已提交而旧库仍是 retired（随即删除），两个库都不会失去记录。改名目标在构建前记录为 pending；改名被取消时，下一次调用在确认归属后删除这个未完成的目标库。所有权状态文件名由小写库名加完整库名哈希组成，因此大小写不同的库（带引号的标识符区分大小写）在大小写不敏感的文件系统上也不会共用文件。物理库名锁按库名哈希落到每台服务器固定 64 个分片锁文件上（per-test 库每次运行都是新名称，按名称建锁文件会无限增长），锁文件释放后不删除；Forge 从不同时持有两把分片锁，`ensure_schema_template()` 的 schema 回调在其中一把锁内运行，因此不得在同一服务器上创建或删除其他测试库。产品指纹不能等于保留值 `aster-forge-test:building`。公开的 `create_shared_database()` 在同一把锁下先查询目录：库已存在则拒绝创建并保留其所有权记录（中断的 DROP 可能未生效）；确认不存在时，若该名称上有未完成构建的“构建中”记录则拒绝创建（构建者可能尚未建库，必须能重试），否则作废残留的已提交所有权记录（DROP 已提交但记录尚未清除的情况），再创建。共享库句柄的 `cleanup()` 只在删掉自己创建的实例（OID 一致）后清除所有权记录；库已不存在时只清理自己的登记，记录可能已是后继构建的预留，予以保留。公开的 `create_shared_database()` / `drop_shared_database()`（以及共享库句柄的 `cleanup()`）持有同一把“服务器 + 物理库名”锁，与同名模板构建互斥；该名称归本服务器上另一个 suite 的 fixture 所有时，`drop_shared_database()` 直接拒绝（panic），不会删掉对方仍在使用的模板；删除时同时撤销该库名的 fixture 所有权记录，旧记录因此不可能在之后授权删除别人以同名新建的库。`CREATE DATABASE` 因重名失败时会撤销本进程对该名称的登记，避免之后的孤儿清理把它变成对他人库的 DROP。直接使用 `SuiteFixtureLock` 的产品自行保证资源名唯一。
- **Mailpit 按 suite 共享**：`clear_messages()` / `message_count()` 作用于整个邮箱，因此每个 suite 有自己的 Mailpit 容器（槽位名包含 suite 名前缀加完整名称哈希，长度有界；fingerprint 不变，彼此不会被当作过期契约回收）。同一 suite 内的测试仍共享邮箱。
- 容器镜像 tag 固定（redis:7-alpine、postgres:16、mysql:8.4、axllent/mailpit:v1.21.8），升级 tag 是有意识的变更，也会改变 fingerprint。
- PostgreSQL 容器配置 1 GiB `/dev/shm`，避免 GitHub-hosted Docker 的 64 MiB 默认值在长时间并行数据库测试中耗尽 dynamic shared memory。
- MySQL 以 `--table-definition-cache=MYSQL_TEST_TABLE_DEFINITION_CACHE` 和 `--max-connections=MYSQL_TEST_MAX_CONNECTIONS` 启动，覆盖大型测试二进制并行建 schema 与 nextest process-per-test 连接池；两者属于容器契约，变化会产生新容器。

### 独占容器

共享容器绝不能被单个测试停止或替换（只有生命周期管理器能在没有存活或无法确认的登记进程时重建异常容器）。需要独立服务器的测试使用独占容器，它属于返回的 handle，drop 时连同匿名 volume 一起删除；只有确认删除（容器已不存在的 404 也算）后才删除该实例的登记文件，同时删除该服务器在 `aster-test-servers` 目录下的协调文件（库名分片锁、所有权记录与模板 logical/pending/retired 记录，按服务器名前缀匹配，不触及共享服务器的文件）；删除失败、删除线程无法启动或 panic 时保留这些文件并记录 `tracing` warn，容器本身仍凭 label 在 owner PID 退出后被回收。独占容器同样通过 Docker API 创建，端口只绑定 `127.0.0.1` 上的固定端口；`PostgresTestContainer::start_dedicated` 派生出的 `PostgresTestDatabase` 持有该服务器，服务器在所有派生句柄释放前不会被删除，`cleanup()` 因而不可能连到之后复用了同一端口的其他服务器。独占服务器启动时不接手旧独占实例遗留的资源登记（那些服务器已随容器删除）：

- `DedicatedRedisTestContainer::start()`：提供 `stop()` / `restart()`，host 端口在启动时固定，重启后 URL 不变（预留端口在 Docker 绑定前被占用时，删除未启动的容器并以新端口有限重试）。Redis 故障/重连测试必须用它；`RedisTestContainer` 不再提供 `stop()` / `restart()`。
- `PostgresTestContainer::start_dedicated(suite)` / `MysqlTestContainer::start_dedicated(suite)`：用于需要两个不同数据库实例的测试（例如实例身份比较）。普通隔离仍应使用共享服务器上的独立数据库。
- `AuthenticatedRedisTestContainer` 本来就是独占容器。

### 生命周期：健康检查、回收与锁

Docker label 创建后不可修改，所以“最后使用时间”不写在 label 上，而是记录在每个容器槽位的 sidecar 状态里：`std::env::temp_dir()/aster-testcontainers-{euid}_lifecycle/{slot}.lock` 与 `{slot}.json`（非 Unix 为 `aster-testcontainers_lifecycle/`）。状态包含 `last_used_unix_secs`、已登记的测试进程 PID、上次回收扫描时间和名称 generation。`_` 不允许出现在 suite 名中，因此该目录不会与 suite 状态目录冲突。

启动共享容器时，进程异步获取该槽位的独占文件锁（非阻塞尝试 + 等待，不会在 current-thread runtime 上死锁），并在持锁期间：

1. **回收**（同一槽位每 60 秒最多扫描一次）：按 label `managed=true`、`repository`、`backend`、`owner-uid`、`state-dir` 列出容器，只能看到同一 repository、同一后端、同一用户由本机制创建的容器。对每个共享候选容器以**非阻塞**方式获取其槽位锁；拿不到说明另一进程正在启动或检查它，跳过；状态文件损坏的共享候选也跳过。独占容器没有槽位与锁，只按 label、存活的 owner PID 与空闲时间判断。登记的 PID 中只要有存活（或无法确认是否退出）的进程就保留。否则：
   - 同一 checkout、同一 partition、`lifetime=shared` 且 fingerprint 不同：立即删除（契约已被替代）；其他 partition（例如同一 checkout 中另一个 suite 的 Mailpit）只按空闲阈值回收；
   - 最后使用时间（无状态时用容器创建时间）早于空闲阈值：删除。独占容器带 `owner-pid` label，所有者进程存活时同样受保护。阈值默认 24 小时，可用 `ASTER_TEST_CONTAINER_IDLE_TTL_SECS`（整数秒）调整，主要回收已不再运行测试的兄弟 worktree 与泄漏的独占容器。

   删除时连同匿名 volume 一起删除（`v=true`）；回收失败只记 `tracing` 警告，不让触发它的测试失败。
2. **登记**：清理已退出的 PID。当前进程只在拿到健康端点后才登记并把 `last_used` 设为当前时间：启动中的进程由锁保护，持有端点的进程由 PID 记录保护。进程退出后 PID 在下一次读取时被惰性清理；仍存活的进程（包括长时间运行的 `cargo test`）一直保护该容器。状态文件无法解析时直接 panic 并给出路径，不用空状态覆盖它，以免丢失正在使用者的登记。
3. **复用前健康检查**：按名称 inspect 当前 generation 的容器。同名容器若不带匹配的 `managed`、`repository`、`backend`、`owner-uid` label，则既不复用也不删除，直接报告冲突。
   - 不存在：创建。
   - 未运行或缺少任一端口映射（例如 issue 中的 `PortNotExposed`）：没有存活（或无法确认）的登记进程时，按已核验的容器 ID 强制删除后重建，不再 panic；有登记进程时绝不删除：已停止的容器原地 `docker start`，仍在运行但缺少端口映射的容器原地 `docker restart`（会中断现有连接），然后等待端口与探针，恢复则复用，否则 panic 并列出这些 PID。
   - 运行中且端口齐全：在 20 秒窗口内重复执行服务探针（PostgreSQL/MySQL 建连 + `SELECT 1`，Redis `PING`，Mailpit 完成 SMTP `220` 问候与 `QUIT`/`221` 交互并检查 HTTP API）。所有等待都受绝对截止时间约束：只在截止前发起检查，截止时仍未返回的探针会被取消；截止时或之后才观察到的成功不算数（`timeout_at` 会先轮询内部 future，所以由时钟判定）。线程在截止前一刻被抢占时，一次检查仍可能在截止后被轮询一次，其结果按上述规则丢弃；探针因此不应依赖“截止后绝不轮询”。通过则复用；不通过且没有其他存活进程登记时删除重建；有存活进程登记时（包括当前进程：它的较早句柄可能仍持有端点）panic 并列出这些 PID，绝不在正在使用者脚下删除容器。
4. **创建**：直接通过 Docker API 以统一 label 和槽位名创建（镜像缺失时经 testcontainers 拉取），每个端口显式绑定到 `127.0.0.1` 上预留的固定 host 端口：testcontainers 会在所有网卡上发布端口，而这些容器（部分无认证）在测试退出后仍然存在。固定端口也让原地重启后端口不变。随后等待 Docker 发布端口，再在 3 分钟窗口内等待探针通过。创建与就绪都在锁内完成，所以其他进程只会看到已就绪的容器，旧实现中的“名称冲突重试”不再需要。

`DOCKER_DEFAULT_PLATFORM`（按 testcontainers 规则读取，空白值视为未设置）同时用于本地镜像检查、拉取与创建，并计入 fingerprint：已缓存的其他架构镜像会被重新拉取，不同平台使用不同容器。生命周期使用的 Docker 客户端与 testcontainers 0.28 的连接规则一致：`DOCKER_HOST`，否则标准与 rootless Unix socket（`DOCKER_HOST` 设为空值时直接 panic：testcontainers 拉取镜像时会保留空值而失败，不能只在一端当作未设置）；`https` 使用 TLS，`tcp`/`http` 仅在 `DOCKER_TLS_VERIFY=1` 时使用 TLS（其他值为明文），证书来自 `DOCKER_CERT_PATH`。只支持与测试进程共享 loopback 的 daemon（Unix socket、named pipe，或 `localhost`/回环地址上的 `tcp`/`http`/`https`）：端口只发布在 daemon 的 `127.0.0.1`，探针连接测试进程的 `127.0.0.1`；`DOCKER_HOST` 指向其他主机时启动直接 panic 并说明原因，而不是等到 readiness 超时。支持的最低 Docker Engine 版本为 28.0.0：更早的版本不会阻止同一二层网络中的其他主机访问发布在 `127.0.0.1` 上的端口，而 Redis 与 Mailpit 测试容器不设认证，在旧版本上只应在可信网络中运行。`PostgresTestContainer::create_database_from_template()` 克隆时若模板仍有其他会话（例如并发的 fixture 探测），在 30 秒内重试（不取消进行中的语句），不嵌套持有两把库名锁。

**名称 generation**：创建失败可能留下一个 `Created` 状态的半成品容器；Docker 还可能残留同名的孤儿网络 endpoint（`endpoint with name … already exists in network bridge`），只有重启 daemon 才能清除，于是同名重建永远失败。因此创建失败时会删除半成品容器，把槽位状态中的 generation 加一并在持锁状态下保存，然后以 `{slot}-g{generation}` 重新创建，单次启动最多尝试 3 个名称。generation 记录在共享状态中，所有并发进程看到同一个当前名称；回收时也保留 generation，避免重新撞上旧名称。回收扫描遇到本槽位中 generation **严格小于**状态所记录 generation 的容器（创建失败且清理也失败的遗留）时，在持有本槽位锁的情况下直接删除，不改动当前 generation 的登记；更新的 generation 或缺少 generation label 的容器不走这条删除路径（状态可能已过期），交给常规检查。创建失败后的清理只按容器 ID 删除，并先核对 managed/仓库/后端/UID 与 `slot`（独占容器为 `owner-pid`）label，名称冲突的外来容器不受影响。

### 统一 label 与手动清理

label 统一放在 `com.astercosm.forge.test.` 前缀下：按 Docker 的反向域名约定由设置者所在组件（Forge 的测试基础设施）拥有。其中 `managed` 等 label 用作清理与回收的选择器，组件级前缀保证其他产品或工具自己的 `com.astercosm.*` label 不会被误匹配。

所有由本 crate 创建的容器（共享与独占）都带有以下 label：

| label | 含义 |
| --- | --- |
| `com.astercosm.forge.test.managed=true` | 由 `aster_forge_test` 管理 |
| `com.astercosm.forge.test.repository` | git common dir 的稳定哈希 |
| `com.astercosm.forge.test.repository-name` | 仓库目录名（容器名前缀） |
| `com.astercosm.forge.test.checkout` / `checkout-path` | checkout 根目录哈希与路径 |
| `com.astercosm.forge.test.backend` | `postgres` / `mysql` / `redis` / `mailpit` |
| `com.astercosm.forge.test.fingerprint` | 容器契约哈希 |
| `com.astercosm.forge.test.lifetime` | `shared` 或 `dedicated` |
| `com.astercosm.forge.test.owner-uid` | 创建者的有效 UID |
| `com.astercosm.forge.test.slot` | 共享容器的槽位（锁与状态文件名，不含 generation） |
| `com.astercosm.forge.test.owner-pid` | 独占容器的所有者进程；存活时保护该容器不被回收 |
| `com.astercosm.forge.test.generation` | 共享容器在槽位内的名称 generation（Docker 的 `name` 过滤是子串匹配，`{slot}` 会匹配 `{slot}-g1`，按 label 区分代际） |
| `com.astercosm.forge.test.partition` | 共享容器的分区（Mailpit 为 suite 名前缀加哈希；其他后端为空），fingerprint 替代只在同一分区内判断 |
| `com.astercosm.forge.test.state-dir` | 协调该容器的 lifecycle 状态目录哈希；临时目录不同的进程看不到彼此的锁与登记，因此不会复用、回收或删除对方的容器 |

手动删除本机所有由本 crate 创建的测试容器及其匿名 volume（会打断正在运行的测试）：

```bash
docker rm -fv $(docker ps -aq --filter label=com.astercosm.forge.test.managed=true)
```

只清理某个仓库（含其全部 worktree）时追加 `--filter label=com.astercosm.forge.test.repository=<hash>`；先用 `docker ps -a --filter label=com.astercosm.forge.test.managed=true --format '{{.Names}} {{.Label "com.astercosm.forge.test.repository"}} {{.Label "com.astercosm.forge.test.checkout-path"}}'` 查出哈希。不要按 `repository-name` 过滤：同名目录的两个独立 clone 会被一起删除。`0.1.0-alpha.6` 之前版本创建的 `aster-test-*` 容器没有这些 label，自动回收不会触碰它们。名称前缀不能证明归属：新版本容器也以 `aster-test-` 开头，本机其他工具也可能使用这个前缀。因此只列出候选，确认没有旧版本测试在运行、并逐个核实归属（镜像、创建时间、端口）后，再按确认过的 ID 删除：

```bash
docker ps -a --filter name=^aster-test- --format '{{.ID}} {{.Names}} {{.Image}} {{.CreatedAt}} {{.Label "com.astercosm.forge.test.managed"}}' | awk '$NF != "true"'
docker rm -fv <已确认的容器 ID>
```

## 状态机与错误边界

`state` 模块在 Unix 的 `std::env::temp_dir()/aster-testcontainers-{euid}-{suite}/` 下维护 per-service 的状态文件，其中 `euid` 为有效用户 ID；非 Unix 平台仍使用 `std::env::temp_dir()/aster-testcontainers-{suite}/`：

- `ContainerStateLock`：fs2 独占文件锁，保护 read-modify-write 周期。
- `SharedContainerState`：登记存活测试进程 PID 和它们创建的资源名（如 per-test 数据库）。
- `ContainerLease`：Drop 时 prune 已退出进程的条目。测试进程异常退出时，下一次运行的 `start()` 也会 prune，孤儿资源最终会被回收。
- nextest 子进程按 `NEXTEST_RUN_ID` 登记 execution ownership。PostgreSQL 在同一 run 内滚动回收已退出进程的隔离库，保留仍存活进程和 suite-scoped template；MySQL 继续延迟保留同一 run 的资源，避免建 schema 时持续 drop 前序 schema，并在下一次 run 统一回收。
- `SuiteFixtureLock` / `SuiteFixtureState`：用于跨 nextest 进程复用产品拥有的迁移 template 或 schema snapshot。它保存 fixture/backend identity、container identity、migration/schema fingerprint、resource 和 producer version，并以临时文件 + rename 发布完整状态；产品在持锁期间验证或重建 fixture。
- fixture lock/state 文件与容器状态一样包含 checkout 哈希；同一 workspace 的不同 package 共享服务器，但只有使用同一 suite 名（因而同一状态目录）时才共享 `SuiteFixtureLock` 的 fixture 状态；并行 worktree 不会争抢或覆盖彼此的 template metadata。
- 独占服务器的登记也按实例划分（`postgres-dedicated-{容器 ID 前 12 位}`），两台独占服务器上的同名库互不注销。
- 共享 PostgreSQL / MySQL 的进程登记按容器实例划分（服务键为 `postgres-{容器 ID 前 12 位}` / `mysql-{…}`）：容器被替换后，旧实例上登记的库随旧容器一起消失，绝不会在新实例上被当作孤儿删除。
- PostgreSQL per-test 库建成后按创建进程在登记中记下其 OID；建库后无法读取 OID 时，在仍持有该库名锁的情况下立即删除该库并撤销登记再 panic（删除失败则保留登记并记录 warn），不会留下没有 OID、永远无人清理的库。孤儿清理在同一把登记锁内连同库名取走已退出进程记录的 OID（之后不再按库名重读，同一 suite 的存活进程以同名新建并登记也不会改变它），再在该库名的物理锁内核对当前 OID：只有仍是已退出进程创建的那个实例才 `DROP`；名称已被其他 suite 删除重建（OID 不同）或没有记录 OID（建库后、记录前崩溃）时只解除旧登记，宁可遗留也不删别人的库。
- PostgreSQL 孤儿库（连同记录的 OID）在清理完成前保存在独立的待清理列表中，不占用任何存活进程的登记；MySQL 孤儿库在删除前转记到当前测试进程。即使回收过程再次中断，下一次运行仍能继续清理。产品完成整批 MySQL 清理后调用 `forget_resources()` 一次性解除登记。
- 共享容器的 `start()` 只在真实服务探针通过后返回：PostgreSQL/MySQL 使用数据库连接与 `SELECT 1`，Redis 执行 `PING`，Mailpit 同时检查 SMTP 与 HTTP API；不把镜像日志文案或仅建立 TCP 连接当作 readiness 契约。
- 独占 PostgreSQL / MySQL 容器使用独立的 `postgres-dedicated` / `mysql-dedicated` 资源登记，不会把独占服务器上的库混入共享服务器的孤儿清理。

边界说明：

- 状态文件损坏或锁失败会直接 panic。这是测试设施，不是生产服务。
- 进程存活判断有三种结果：已退出、运行中、无法确认。Unix 用 `kill(pid, 0)`（`EPERM` 视为运行中），Windows 用 `tasklist`（按 CSV 中是否有该 PID 的行判断，不依赖会被本地化的提示文本；命令失败或 5 秒超时视为无法确认）。只有确认已退出的登记才会被清理；无法确认时保留登记，也不允许在其脚下重建容器。
- `PostgresTestContainer::create_database()` / `create_database_from_template()` 返回 `PostgresTestDatabase`，统一负责安全建库、连接重试、孤儿库清理和显式销毁。产品侧只负责数据库名称、模板内容、migration 与 seed 数据。
- `remember_shared_resource()` / `forget_shared_resource()` 用于登记或移除 suite-scoped 的产品 fixture。它们不会随 producer PID 退出而进入 stale cleanup；产品必须以 fingerprint 驱动的协议显式清理 superseded resource。
- MySQL helper 当前只提供 root 连接 URL；涉及产品用户授权时仍由产品测试 harness 负责，避免 Forge 猜测产品账号模型。
- `SmtpTestContainer` 封装 suite 专属 Mailpit 的 SMTP/API 端口和消息 API。`start()` 会同时等待 SMTP 协议交互和 HTTP API ready，返回后可以直接调用 `clear_messages()` / `message_count()`；产品测试只负责邮件业务配置与投递断言，不重复拼 Mailpit URL、启动重试或解析其 JSON。

## 真实子进程

`process::TestProcess` 为每个服务进程创建独立临时工作目录，将 stdout/stderr 写入日志文件，并在进程异常退出时把日志尾部放进 panic。`Drop` 会终止仍在运行的子进程并删除临时目录。产品侧仍负责命令参数、环境变量、HTTP readiness 和业务断言。

Unix 平台可使用 `terminate_gracefully(timeout)` 发送 `SIGTERM` 并等待进程退出，用于验证真实 shutdown drain 和 lease release；超时后由调用方决定如何报告，再由 `Drop` 兜底终止进程。

```rust
use aster_forge_test::process::{TestProcess, available_loopback_port};
use std::process::Command;

let port = available_loopback_port();
let mut command = Command::new(env!("CARGO_BIN_EXE_my_service"));
command.env("APP_PORT", port.to_string());
let mut process = TestProcess::spawn("primary-a", &mut command);
process.assert_running();
```

## 测试要求

- crate 自身的单元测试覆盖状态机（注册、prune、锁文件 JSON round-trip、lease 清理）、进程存活三态、`wait_until`（含截止时取消）和生命周期决策（fingerprint 替代、空闲阈值、存活进程与独占容器所有者保护、TTL 解析、partition 槽位）。
- 回收与健康检查专项 Docker 测试只使用随机 repository/checkout id，label 范围的扫描和清理只能看到测试自己创建的容器（PostgreSQL、Redis、SMTP 公开 API 的普通集成测试使用 `TestContainerSuite::new` 与真实 checkout，会复用该 checkout 的共享容器）：覆盖已停止容器重建、无端口映射容器重建、创建失败后切换 generation 并清理半成品容器、回收被替代/空闲容器同时保留被存活进程或锁保护的容器、跨仓库不回收。
- 消费方 crate 负责自己服务语义的集成测试，参考 `aster_forge_cache/tests/redis_container.rs`。

## 参考项目

- AsterDrive：`tests/common` 是这套机制的原始实现来源。
- AsterYggdrasil：同样形态的共享容器状态机，验证了抽象可以跨产品复用。

## 本地状态与日志测试支持

Unix 容器状态目录包含 effective UID，并验证目录所有者与其他用户写权限。锁文件通过目录句柄相对打开，不跟随符号链接、不截断；状态以唯一 `0600` 临时文件原子替换，读取有 16 MiB 上限。拒绝 unsafe 目录/文件，不自动 chmod、删除或迁移旧状态；旧共享测试容器数据由测试所有者按保留策略处理。

`logs` feature 提供 `logs::CapturedLogs`：`capture` 捕获同步调用，`capture_future` 为异步 future 的每次 poll 安装局部 subscriber，`text` 读取结果，不设置全局 subscriber。用于真实日志的脱敏、控制字符与记录边界回归测试。
