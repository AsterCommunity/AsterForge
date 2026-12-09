---
title: "aster_forge_test"
---

> API 参考：[docs.rs/aster_forge_test](https://docs.rs/aster_forge_test)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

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
- `redis` / `postgres` / `mysql`：启用对应数据服务的容器 helper，各自隐含 `containers`。`postgres` / `mysql` 只开启 sea-orm 不带 TLS 的 `runtime-tokio`（容器走明文），被测 crate 的数据库 TLS 后端经 `aster_forge_db` 选；原来的 `postgres-native-tls` / `mysql-native-tls` 已删除。
- `smtp`：启用 Mailpit 容器、SMTP endpoint、消息清理和消息计数 API，隐含 `containers`。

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

MySQL 同样由 Forge 持有隔离库生命周期：`MysqlTestContainer::create_database(name)` 返回
`MysqlTestDatabase`（`name`、`url`、`connect`、`cleanup`），建库前先把库名登记到当前进程，
所以测试在 `cleanup` 前中断时，下一次运行的 `start()` 会回收它。

同一个测试要在 SQLite、PostgreSQL、MySQL 上各跑一遍时，用后端无关的
`database::TestDatabase`（启用 `postgres` 和/或 `mysql` feature）。它把文件型 SQLite fixture 和
共享容器上的隔离库收成一个句柄；容器库名为 `<prefix>_<16 位随机十六进制>`，跨测试、进程和运行都不重复：

```rust
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;

let suite = TestContainerSuite::new("myproduct-db");
for database in [
    TestDatabase::sqlite("myproduct-case"),
    TestDatabase::postgres(&suite, "myproduct_case").await,
    TestDatabase::mysql(&suite, "myproduct_case").await,
] {
    let connection = database.connect().await; // SQLite 连接池只有一个连接
    // ... product migration and assertions
    connection.close().await.unwrap();
    database.cleanup().await;
}
```

需要单个后端的专有能力（模板库、suite-scoped fixture、账号授权）时，直接使用对应容器的 API；
需要自定义连接池参数时，用 `url()` 自行建连。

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

- 容器命名：`aster-test-{suite}-{instance}-{service}`。`instance` 是当前 checkout 路径（测试进程的工作目录，即 crate 目录）的 hash，所以同一机器上多个 worktree 各自持有独立容器，互不干扰。
- 容器 label：可复用容器一律经 `TestContainerSuite::reusable_container(image, service)` 创建，它设置容器名、`ReuseDirective::Always`，并写入 `com.astercosm.forge.test.checkout=<checkout 绝对路径>` 和 `com.astercosm.forge.test.suite=<suite>` 两个 label。产品自己的镜像也应走这个方法，而不是手写容器名。
- 一次性容器：测试要改服务器级设置（比如把整个服务器设成只读）时，不能用共享容器，改用 `TestContainerSuite::disposable_container(image, service)`：容器名 `aster-test-<suite>-<instance>-<service>-<进程>-<n>` 每次调用都唯一、不复用，测试放下句柄时 testcontainers 删除它；label 和可复用容器相同，测试崩溃留下的容器随 checkout 一起被 reaper 清掉。
- `ReuseDirective::Always`：同一 checkout 的多次测试运行复用同一容器。**容器数据在运行之间保留**，测试 key / 数据库名必须带进程唯一前缀（例如 pid + 自增计数）。
- 容器镜像 tag 固定（redis:7-alpine、postgres:16、mysql:8.4），升级 tag 是有意识的变更。
- PostgreSQL helper 显式为容器配置 1 GiB `/dev/shm`，避免 GitHub-hosted Docker 的 64 MiB 默认值在长时间并行数据库测试中耗尽 dynamic shared memory。
- MySQL helper 会在每次启动或复用时配置足够大的 `table_definition_cache`，避免大型测试二进制并行创建隔离 schema 时耗尽 prepared statement 的自动 reprepare 次数。
- MySQL helper 同时配置 `max_connections`，覆盖 nextest process-per-test 下每个测试进程的 writer/reader pool；这两个值都属于 endpoint identity，配置契约变化会强制重新探测并更新 reusable container。

## 回收已删除 checkout 的容器

删除 checkout 或 worktree 后，它的容器不会自己消失；积累多了会耗尽 Docker VM 内存，MySQL 被 OOM kill 后各 crate 的容器测试随之随机断连（#288、#298）。因此每个共享容器 helper 的 `start()` 先调用 `reap::reap_orphaned_containers(suite)`：

- 一次 Docker list 调用（按 `aster-test-` 名称过滤，包括已停止的容器）。
- 只删除同时满足以下条件的容器，并带 `-v` 删除其匿名 volume：名称能按其 suite label 解析为 `aster-test-{suite}-{16 位小写 hex}-{service}`；checkout label 是绝对路径；文件系统明确报告该路径不存在。
- 路径存在、无法判断（权限错误、相对路径）、缺少任一 label、名称不匹配的容器一律保留。**没有 checkout label 的容器永远不会被删除。**
- 并发安全：多个 suite 同时回收时，"no such container"（404）和 "removal already in progress"（409）都算已删除；其他删除错误会 panic 并给出 `docker rm -f -v <name>`。
- 回收依赖 checkout 路径与 Docker daemon 在同一台机器上，本 crate 只支持本地 daemon。

### 一次性清理旧容器

升级前由旧版本创建的容器没有 label，回收器不会碰它们，需要手动清理一次。当前 checkout 的旧容器还会和新容器重名：`start()` 发现这种容器时直接 panic，并列出要删除的容器名。停止所有正在运行的容器测试后，执行一次：

```bash
docker ps -a --filter name=aster-test- \
  --format '{{.Names}} {{.Label "com.astercosm.forge.test.checkout"}}' \
  | awk 'NF == 1 { print $1 }' | xargs -r docker rm -f -v
```

它只删除名称含 `aster-test-` 且没有 checkout label 的容器；下次测试运行会按新格式重建（首次启动 MySQL/PostgreSQL 需要初始化时间）。

## 状态机与错误边界

`state` 模块在 Unix 的 `std::env::temp_dir()/aster-testcontainers-{euid}-{suite}/` 下维护 per-service 的状态文件，其中 `euid` 为有效用户 ID；非 Unix 平台仍使用 `std::env::temp_dir()/aster-testcontainers-{suite}/`：

- `ContainerStateLock`：fs2 独占文件锁，保护 read-modify-write 周期。
- `SharedContainerState`：登记存活测试进程 PID 和它们创建的资源（`TestResource::Database` / `TestResource::User`，即 per-test 数据库与登录用户）。状态文件里数据库仍以裸名称写在 `resources_by_pid`，用户写在新字段 `users_by_pid`：旧格式文件按数据库读取；同一 suite 的其他 checkout 若还在用旧版 `aster_forge_test`，它照常读取数据库并忽略用户字段（它重写文件时会丢掉用户登记，该用户留在容器里，与之前的行为相同）。
- `SharedContainerEndpoint`：保存 reusable container 最近一次通过探针的 image/container identity 与 host port；新测试进程先直接探测该 endpoint，失效时才重新走 Docker attach/start。
- `ContainerLease`：Drop 时 prune 已退出进程的条目。测试进程异常退出时，下一次运行的 `start()` 也会 prune，孤儿资源最终会被回收。
- nextest 子进程按 `NEXTEST_RUN_ID` 登记 execution ownership。PostgreSQL 和 MySQL 都在同一 run 内滚动回收已退出进程的隔离库和用户，保留仍存活进程和 suite-scoped template（#484）。
- MySQL 的回收不在测试路径上：`start()` 用一条查询读出这些资源里还有哪些存在，已不存在的直接解除登记；其余仍登记在当前进程名下，交给服务器的一次性 event（`aster_forge_test_reclaim` schema 里，每个 event 最多 256 条 `DROP DATABASE/USER IF EXISTS`，某条失败也继续）在后台删除，`start()` 不等它们。当前进程退出后，下一次 `start()` 发现它们已经不在就解除登记，还在的再交给新的 event。服务器不接 event 时退回到在 `start()` 里逐条删除并在 stderr 报告。实测（200 个各 20 张表的库）：逐条同步删除要 31.7 s；改成 event 后，同时并发新建 200 个同样的库耗时 26.7 s，不慢于没有删除时的 32.1 s，event 在 44.5 s 内删完。
- run 结束时没有 hook：nextest 不提供，所以最后退出的那些进程留下的库由下一次 run 的第一个 `start()` 交给服务器回收，同样不挡测试；彻底由每个测试自己删除库属于 #118。
- `SuiteFixtureLock` / `SuiteFixtureState`：用于跨 nextest 进程复用产品拥有的迁移 template 或 schema snapshot。它保存 fixture/backend identity、container identity、migration/schema fingerprint、resource 和 producer version，并以临时文件 + rename 发布完整状态；产品在持锁期间验证或重建 fixture。
- fixture lock/state 文件与容器状态一样包含 checkout instance hash；并行 worktree 不会争抢或覆盖彼此的 template metadata。
- PostgreSQL / MySQL 孤儿库和孤儿用户在删除前会转记到当前测试进程（MySQL 直到确认已被删除才解除登记）；即使回收过程再次中断，下一次运行仍能继续清理。用户用 `DROP USER IF EXISTS`（MySQL，连带撤销授权）或 `DROP ROLE IF EXISTS`（PostgreSQL，先删库再删角色）回收。产品完成整批 MySQL 清理后调用 `forget_resources()` 一次性解除登记。
- 共享容器的 `start()` 只在真实服务探针通过后返回：PostgreSQL/MySQL 使用数据库连接，Redis 在复用已停止容器时有界等待 Docker 发布 host port，随后完成认证并执行 `PING`，Mailpit 同时检查 SMTP 与 HTTP API；不把镜像日志文案或仅建立 TCP 连接当作 readiness 契约。

边界说明：

- 状态文件损坏或锁失败会直接 panic。这是测试设施，不是生产服务。
- 非 Unix 平台没有 `kill -0`，保守地假设进程存活，即孤儿资源不会被清理（功能正确，只是清理变懒）。
- `PostgresTestContainer::create_database()` / `create_database_from_template()` 返回 `PostgresTestDatabase`，统一负责安全建库、连接重试、孤儿库清理和显式销毁。产品侧只负责数据库名称、模板内容、migration 与 seed 数据。
- `remember_shared_resource()` / `forget_shared_resource()` 用于登记或移除 suite-scoped 的产品 fixture。它们不会随 producer PID 退出而进入 stale cleanup；产品必须以 fingerprint 驱动的协议显式清理 superseded resource。
- `MysqlTestContainer::create_database()` 返回 `MysqlTestDatabase`，与 PostgreSQL 一样负责安全建库、登记、孤儿库清理和显式销毁；连接 URL 使用 root 账号。
- `MysqlTestContainer::create_user(name, password)` 返回 `MysqlTestUser`（`'name'@'%'`，无权限；`grant_all_on(&database)` 授予一个测试库全部权限，`cleanup()` 连同授权删除）；`PostgresTestContainer::create_user(name, password)` 返回 `PostgresTestUser`（LOGIN 角色，`cleanup()` 删除）。名称在建用户前登记到当前进程，测试 panic 时由下一次 `start()` 回收；不要按前缀批量删除用户，那会删掉同一容器上其他进程正在使用的用户。产品自己的账号模型（固定产品用户与授权）仍由产品测试 harness 负责，可用 `remember_resource(&TestResource::User(..))` 登记。
- `SmtpTestContainer` 封装 Mailpit 的 SMTP/API 端口和消息 API。`start()` 会同时等待 SMTP 和 HTTP API ready，返回后可以直接调用 `clear_messages()` / `message_count()`；产品测试只负责邮件业务配置与投递断言，不重复拼 Mailpit URL、启动重试或解析其 JSON。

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

- crate 自身的单元测试覆盖状态机（注册、prune、锁文件 JSON round-trip、lease 清理）、`wait_until`，以及回收器的判定、label 和容器名解析。
- `tests/reap.rs` 在真实 Docker 上验证：checkout 已删除的容器连同匿名 volume 被回收，存活 checkout、当前 checkout 和无 label 的容器保留，两个 suite 并发回收都成功。容器测试由 `containers` 测试集（`services = ["postgres", "mysql", "redis"]`）在 Linux CI 上运行。
- 消费方 crate 负责自己服务语义的集成测试，参考 `aster_forge_cache/tests/redis_container.rs`。

## 参考项目

- AsterDrive：`tests/common` 是这套机制的原始实现来源。
- AsterYggdrasil：同样形态的共享容器状态机，验证了抽象可以跨产品复用。

## 本地状态与日志测试支持

Unix 容器状态目录包含 effective UID，并验证目录所有者与其他用户写权限。锁文件通过目录句柄相对打开，不跟随符号链接、不截断；状态以唯一 `0600` 临时文件原子替换，读取有 16 MiB 上限。拒绝 unsafe 目录/文件，不自动 chmod、删除或迁移旧状态；旧共享测试容器数据由测试所有者按保留策略处理。

日志捕获不在这里：`aster_forge_logging` 的 `test-support` feature 提供 `test_support::CapturedLogs`（结构化的 `events()` 和逐行的 `text()`），原来的 `logs` feature 和 `logs::CapturedLogs` 已删除（#295），见 [aster_forge_logging](/crates/aster_forge_logging/#测试)。
