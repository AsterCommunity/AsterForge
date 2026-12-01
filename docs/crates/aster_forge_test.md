# aster_forge_test

`aster_forge_test` 提供 Aster 产品共享的集成测试基础设施：隔离临时目录、文件型 SQLite fixture、带健康检查与回收的可复用 Docker 容器、数据库服务器内的资源注册表、真实子进程 guard 和异步等待工具。目标是让每个产品的测试套件不必重复实现测试资源命名、生命周期清理、容器复用、状态锁、孤儿资源清理和进程日志收敛。

这是独立发布的测试支持 crate，产品只应将其作为 dev-dependency 使用。所有失败路径直接 panic，因为测试设施出错时测试本来就不该继续。

## 适用场景

- 集成测试需要真实 Redis / PostgreSQL / MySQL / Mailpit，而不是 mock。
- 多次 `cargo test` 之间复用同一个容器，避免每次启动几秒的开销。
- 多个 checkout / worktree 并行跑测试，容器互不干扰；空闲或过时的容器自动回收。
- 测试进程在容器里创建了 per-test 数据库，已退出进程留下的库需要自动清理。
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

- `containers`：启用容器生命周期的公共部分（suite 身份、fixture 文件锁、等待工具）。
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

PostgreSQL / MySQL 测试让 Forge 持有数据库生命周期，产品只运行自己的 migration、seed 与授权：

```rust
let postgres = PostgresTestContainer::start(test_suite()).await;
let database = postgres.create_database("myproduct_case_123").await;
let connection = database.connect().await;
// ... product migration and assertions
connection.close().await.unwrap();
database.cleanup().await;
```

`create_database_from_template(name, template)`（仅 PostgreSQL）从模板复制；`create_shared_database(name)` 创建归当前 suite、跨进程保留的库，只能由该 suite 通过 `drop_shared_database(name)` 或返回的句柄删除。MySQL 的 `create_database(name)` 返回 `MysqlTestDatabase`，产品自行授予产品账号权限。

跨进程复用 migration 模板时，PostgreSQL 和 MySQL 都提供 `ensure_schema_template(spec, initialize)`：

```rust
use aster_forge_test::fixture::SchemaFixtureSpec;

let template = container.ensure_schema_template(
    SchemaFixtureSpec {
        fixture: "migration-template",
        resource: "myproduct_template",
        fingerprint: env!("ASTER_TEST_SCHEMA_FINGERPRINT"),
        producer_version: env!("CARGO_PKG_VERSION"),
    },
    |db| async move {
        product_migrations(&db).await;
        product_seed(&db).await;
    },
).await;
```

模板归“suite + fixture”所有，在服务器的注册表里有一行。并发调用者等待唯一的构建者；指纹或 producer version 变化时重建；被 Forge 之外删除的模板会重建；改名后，同一 fixture 旧名下的模板被删除；构建 panic 或 future 被取消时，库与注册行一起撤销。回调里创建的连接须在返回前关闭，Forge 关闭传入的 connection。

`fixture::SuiteFixtureLock` / `SuiteFixtureState` 仍提供给产品自己的 fixture 协议（文件锁 + 原子发布的状态文件，按 suite 与 checkout 隔离）。

## 容器复用与生命周期

PostgreSQL、MySQL、Redis 每个 checkout 各一个共享容器，同一 checkout 的所有 suite 共用；Mailpit 因清理和计数作用于整个邮箱，每个 suite 一个。checkout 是工作目录所在的 Cargo workspace 根，同一 clone 的并行 worktree 各自独立；repository 是 git common dir，空闲回收按 repository 覆盖兄弟 worktree。需要第二台独立服务器的测试使用 `PostgresTestContainer::start_dedicated` / `MysqlTestContainer::start_dedicated`；Redis 停启测试使用 `DedicatedRedisTestContainer`（`stop()` / `restart()`，host 端口固定）。独占容器属于返回的句柄，最后一个句柄（包括派生出的数据库句柄）释放时连同匿名 volume 删除。

镜像 tag 固定（`redis:7-alpine`、`postgres:16`、`mysql:8.4`、`axllent/mailpit:v1.21.8`）。容器契约（镜像、端口、环境变量、命令、`/dev/shm`、平台、绑定地址）哈希为 fingerprint，契约变化选中新容器。PostgreSQL 配置 1 GiB `/dev/shm`；MySQL 以启动参数配置 `table_definition_cache` 与 `max_connections`。

### 三份状态，各有一个所有者

| 状态 | 位置 | 所有者与写入方式 |
| --- | --- | --- |
| 进程租约 | `{tmp}/aster-testcontainers-{euid}_lifecycle/lease-{token}.lock` | 每个测试进程一个，进程存活期间持有独占文件锁。先以临时名创建并加锁，再 rename 到正式名，因此检查者看不到未加锁的存活租约。 |
| 容器 label 与槽位状态 | Docker label；同目录下 `{slot}.lock` / `{slot}.json` | label 创建时写入、不可变。槽位状态（generation、最后使用时间、使用者租约 token）只在持有 `{slot}.lock` 时读写，原子替换。 |
| 数据库注册表 | 每台数据库服务器内的 `aster_forge_test_registry` 库（MySQL 为 schema）中的 `resources` 表 | Forge 创建的每个库一行：库名（主键）、类型（`process` / `shared` / `template`）、所属 suite、模板的 fixture 与指纹、实例 id、持有者（`<租约>.<操作>`：存活进程的按测试库为 `<租约>.process`，进行中的建库、构建或删除为该操作）、是否已由 Forge 发出 `CREATE`，以及保留时间。 |

**存活判定只有一种：租约。** token 对应的租约文件仍被加锁即存活；文件缺失或可以加锁即已退出（检查者在持锁时删除该文件）。token 是随机值，永不复用，因此 PID 复用既不会让已退出的所有者“复活”，也不会让存活的所有者“死亡”；Windows 上同样适用，不需要进程表。无法完成检查（例如权限错误）时按存活处理。

### 所有权：RAII 负责什么，回收负责什么

- **进行中的建库或模板构建**由 RAII 守卫持有：库交出或模板就绪后解除；panic 或 future 被取消时，`Drop` 删库并删注册行；进程被杀时由回收接管。
- **独占容器**由句柄持有（派生的数据库句柄共享同一个 `Arc`）：最后一个句柄释放时删除容器；所有者进程退出后由回收按 `owner` label 删除。
- **按测试创建的库**归进程所有（注册行的持有者是进程租约）：句柄的 `cleanup()` 是快速路径；句柄 `Drop` 不删库，因为产品常常丢弃句柄、只保留 URL；进程退出后由下一次 `start()` 删除。
- **共享库与模板**归 suite，持久保留，只能显式删除。
- **共享容器**没有单一所有者：每次启动做健康检查与修复，过时或空闲且没有存活使用者时被回收。

`Drop` 是同步的，而 `#[tokio::test]` 结束时运行时随之关闭，派生到其上的任务可能永远不会执行。因此所有 `Drop` 清理都在独立线程与独立的 current-thread 运行时中完成，最多等待 2 分钟，失败只记 `tracing` 警告，绝不 panic。

### 不变量

1. **Forge 只删除自己创建的东西。** 容器按 label（managed、repository、backend、owner-uid、state-dir）限定；数据库只删除注册表里有行、且该行记录 Forge 已发出 `CREATE` 的库（`CREATE` 之前就写入该标记，因为被取消的语句仍可能提交）；只保留了名称的行被清理时只释放名称，不删库。没有注册行却已存在的同名库既不复用也不删除，直接 panic。
2. **共享容器只在没有存活使用者时被删除或重建。** 使用者是槽位状态里租约存活的 token；当前进程拿到健康端点后才登记自己。
3. **数据库名在一台服务器上由注册行独占。** 插入注册行即保留该名称（主键）；同名的第二次创建（任何类型、任何 suite）直接 panic，指明当前所有者。
4. **删除一个库的只有持有其注册行的进程，且先删库后删行。** 持有通过单条语句的条件更新取得：`holder IS NULL`（已就绪的共享库或模板），或 `holder = <已退出的 token>`（接管遗留）；条件同时固定先前读到的实例 id，因此读取之后被删除并以同名重建的库永远不会被误认领。删库失败时认领交还给原持有者，下一位调用者或下一次清理会重试。
5. **只有所属 suite 能按名称删除共享库或模板；按测试创建的库只由其进程的句柄删除。** 句柄记住创建时的实例 id，名称被删除后重建的新库不会被旧句柄误删。
6. **模板在一次调用内要么就绪、要么不存在。** 每次重建都分配新的实例 id；复制模板后若其注册行已变化（期间被重建或替换），丢弃副本重新复制；被已退出进程留成半成品的模板拒绝复制，需先调用 `ensure_schema_template` 重建。同一 fixture 改名时只删除比当前模板更早保留的旧模板，两个版本并发构建不同名称时不会互删，较新的一个保留。 构建期间注册行由构建者持有；构建失败、panic 或 future 被取消时撤销（删库并删行）；进程被杀时由下一次调用或启动清理接管。

### 失败模型

| 情况 | 结果 |
| --- | --- |
| 插入注册行后、写入 `CREATE` 标记前进程被杀 | 行由已退出的持有者持有；下一次 `start()` 接管并只删行，不发出 `DROP`（这期间同名库若存在，一定不是 Forge 建的），名称恢复可用。 |
| 写入 `CREATE` 标记后进程被杀（含建库后、交还句柄前） | 下一次 `start()` 接管、`DROP DATABASE IF EXISTS`、删行。残余窗口：标记写入与 `CREATE` 发出之间若恰有 Forge 之外的进程以同名建库，该库会被当作 Forge 的库删除。 |
| 本进程内的操作被取消（建库、构建、删除、清理） | 注册行的持有者是“租约 + 操作 id”。操作 future 被丢弃时 id 随之失效：在本进程内，即使进程仍存活，该行也算作持有者已退出，本进程的下一次清理或同一句柄的重试会接管它；仍在运行的同进程操作会被识别为忙。其他进程看不到本进程的操作是否结束，只能在本进程租约失效后接管。 |
| 构建模板中途 panic / future 被取消 | 守卫在写入注册行之前就已建立，`Drop` 时只在当前进程仍持有同一实例的行时才动作：已经发布的库不受影响，否则删库删行。守卫自身失败时只记 warn，行由当前进程持有，进程退出后被清理。 |
| 句柄的 `cleanup()` 被取消或失败 | 只在成功后记为完成；并发调用等待同一次清理，之后可以重试。 |
| 构建模板中途进程被杀 | 下一次 `ensure_schema_template` 从已退出的 token 接管并重建；或下一次 `start()` 删除半成品。 |
| 同一模板的并发调用者 | 只有插入或接管成功的那一个构建，其余轮询注册行直到就绪（上限 15 分钟后 panic）。 |
| 从正在构建的模板复制 | 等待构建完成后再复制；模板仍有其他会话（SQLSTATE `55006`）时在 30 秒内重试，不取消进行中的语句。 |
| 两个 suite 使用同一库名 | 后来者 panic；先来者的库不受影响。 |
| 共享容器停止或丢失端口映射 | 没有存活使用者：删除后重建；有使用者：原地 `docker start`（已停止）或 `docker restart`（运行中但无映射，会中断现有连接），端口固定，恢复后复用，否则 panic 并列出使用者。 |
| 共享容器运行但探针不通过 | 没有存活使用者时重建；有则 panic，不在使用者脚下删除。 |
| 容器整个被删除（404） | 按缺失处理并新建，并清空旧实例的使用者登记；已持有旧端点的进程本来就无法再使用它，不应保护新容器。 |
| 创建容器失败（含 Docker 残留的同名孤儿网络 endpoint） | 删除半成品，槽位 generation 加一，以 `{slot}-g{n}` 重试，单次启动最多 3 个名称。 |
| 独占容器的所有者进程退出 | 容器带 `owner` label（所有者租约 token），所有者租约失效后的第一次回收扫描立即删除；句柄正常释放时直接删除，删除失败只记 warn。 |
| Docker 不可用、`DOCKER_HOST` 为空或指向其他主机 | 启动时直接 panic 并说明原因，而不是等到 readiness 超时。 |

### 回收

启动共享容器时持有槽位锁，至多每 60 秒按 label 扫描一次同一 repository、后端、用户、状态目录的容器（不会看到其他仓库或其他用户的容器）：

- 其他共享容器：非阻塞获取其槽位锁（拿不到即另一进程正在使用，跳过）并重新 inspect（名称已被新实例接管则跳过），有存活使用者则保留；否则同一 checkout、同一 partition 的旧 fingerprint 立即删除，其他按最后使用时间（无状态时用创建时间）超过空闲阈值删除。发现使用者已退出时，最后使用时间记为当前时间：连续使用超过阈值的进程退出后，容器不会立即被判为空闲。阈值默认 24 小时，可用 `ASTER_TEST_CONTAINER_IDLE_TTL_SECS`（整数秒）调整。
- 本槽位中 generation 严格小于状态记录值的容器：删除（创建失败且清理失败的遗留）；更新或缺少 generation label 的不走此路径。
- 独占容器：所有者租约失效即删除。
- 同时清除已退出进程的租约文件。

删除连同匿名 volume（`v=true`）；回收失败只记 `tracing` 警告。每次 `PostgresTestContainer::start()` / `MysqlTestContainer::start()` 还会清理该服务器注册表中由已退出进程持有的库。

### 统一 label 与手动清理

label 统一放在 `com.astercosm.forge.test.` 前缀下：

| label | 含义 |
| --- | --- |
| `managed=true` | 由 `aster_forge_test` 管理 |
| `repository` / `repository-name` | git common dir 的稳定哈希 / 目录名 |
| `checkout` / `checkout-path` | checkout 根目录哈希与路径 |
| `backend` | `postgres` / `mysql` / `redis` / `mailpit` |
| `fingerprint` | 容器契约哈希 |
| `lifetime` | `shared` 或 `dedicated` |
| `owner-uid` | 创建者的有效 UID |
| `state-dir` | 协调域哈希：状态目录加 Docker host；不同协调域（例如同一 checkout 通过不同 `DOCKER_HOST` 使用两个 daemon）的进程互不复用、回收或删除对方的容器，也不共享槽位状态 |
| `slot` / `generation` / `partition` | 共享容器的槽位、名称 generation 与分区（Mailpit 为 suite） |
| `owner` | 独占容器所有者的租约 token |

手动删除本机所有由本 crate 创建的测试容器及其匿名 volume（会打断正在运行的测试）：

```bash
docker rm -fv $(docker ps -aq --filter label=com.astercosm.forge.test.managed=true)
```

只清理某个仓库（含其全部 worktree）时追加 `--filter label=com.astercosm.forge.test.repository=<hash>`，哈希可用 `docker ps -a --filter label=com.astercosm.forge.test.managed=true --format '{{.Names}} {{.Label "com.astercosm.forge.test.repository"}} {{.Label "com.astercosm.forge.test.checkout-path"}}'` 查出。`0.1.0-alpha.6` 之前创建的 `aster-test-*` 容器没有这些 label，自动回收不会触碰它们；名称前缀不能证明归属，因此只列出候选，逐个核实（镜像、创建时间、端口）后按 ID 删除：

```bash
docker ps -a --filter name=^aster-test- --format '{{.ID}} {{.Names}} {{.Image}} {{.CreatedAt}} {{.Label "com.astercosm.forge.test.managed"}}' | awk '$NF != "true"'
docker rm -fv <已确认的容器 ID>
```

### Docker 要求

只支持与测试进程共享 loopback 的 daemon（Unix socket、named pipe，或 `localhost` / 回环地址上的 `tcp`/`http`/`https`）：端口只发布在 daemon 的 `127.0.0.1`，探针连接测试进程的 `127.0.0.1`。连接规则与 testcontainers 0.28 一致（`DOCKER_HOST`，否则标准与 rootless socket；`https` 或 `DOCKER_TLS_VERIFY=1` 时用 `DOCKER_CERT_PATH` 的证书）。`DOCKER_DEFAULT_PLATFORM` 同时用于镜像检查、拉取与创建，并计入 fingerprint。支持的最低 Docker Engine 版本为 28.0.0：更早的版本不会阻止同一二层网络中的其他主机访问发布在 `127.0.0.1` 上的端口，而 Redis 与 Mailpit 测试容器不设认证。

容器就绪探针、端口发布等待与 `wait::wait_until` 受绝对截止时间约束（数据库句柄的 `connect()` 是简单的连接重试，不在此列）：只在截止前发起检查，截止时仍未返回的检查被取消，截止时或之后观察到的成功不算数；线程在截止前一刻被抢占时可能多轮询一次，其结果同样丢弃。

### 有界性

- 租约文件：每个存活进程一个，已退出进程的在下一次回收扫描时删除。
- 槽位锁与状态：每个曾使用过的槽位一对；回收时保留 generation，避免重新撞上孤儿 endpoint 的旧名称。
- 注册表：每个现存的 Forge 数据库一行，随库删除；整张表随容器一起被替换。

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

- crate 自身的单元测试覆盖租约（存活、释放、进程退出、临时文件清扫、发布中途被清扫）、回收决策（使用者、独占容器所有者、fingerprint 替代、空闲阈值、generation）、注册表语句与 `wait_until`（含截止时取消，使用暂停的时钟）。
- 回收与健康检查的 Docker 测试只使用随机 repository/checkout id，label 范围的扫描与清理只能看到测试自己创建的容器；普通集成测试使用 `TestContainerSuite::new` 与真实 checkout。
- PostgreSQL 集成测试覆盖注册表的每个不变量与失败模型条目；MySQL 的同一组场景在 CI 中运行。
- 消费方 crate 负责自己服务语义的集成测试，参考 `aster_forge_cache/tests/redis_container.rs`。

## 参考项目

- AsterDrive：`tests/common` 是这套机制的原始实现来源。
- AsterYggdrasil：同样形态的共享容器状态机，验证了抽象可以跨产品复用。

## 本地状态与日志测试支持

Unix 容器状态目录包含 effective UID，并验证目录所有者与其他用户写权限。锁文件通过目录句柄相对打开，不跟随符号链接、不截断；状态以唯一 `0600` 临时文件原子替换，读取有 16 MiB 上限。拒绝 unsafe 目录/文件，不自动 chmod、删除或迁移旧状态；旧共享测试容器数据由测试所有者按保留策略处理。

`logs` feature 提供 `logs::CapturedLogs`：`capture` 捕获同步调用，`capture_future` 为异步 future 的每次 poll 安装局部 subscriber，`text` 读取结果，不设置全局 subscriber。用于真实日志的脱敏、控制字符与记录边界回归测试。
