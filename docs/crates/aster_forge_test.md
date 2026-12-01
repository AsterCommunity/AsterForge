# aster_forge_test

`aster_forge_test` 提供 Aster 产品共享的集成测试基础设施：隔离临时目录、文件型 SQLite fixture、以 Docker label 标识并带健康检查的可复用容器、进程独占容器、跨进程数据库资源登记、真实子进程 guard 和异步等待工具。目标是让每个产品的测试套件不必重复实现测试资源命名、生命周期清理、容器复用、状态锁、孤儿资源清理和进程日志收敛。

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

- `containers`：启用 suite 文件锁、数据库资源登记、fixture 状态和等待工具，不依赖 Docker。
- `docker`：在 `containers` 之上启用 Docker 客户端、容器 label 契约和 `TestContainerSuite::remove_containers()`；各服务 feature 自动启用它。
- `process`：启用真实子进程 guard 和 loopback 临时端口分配。
- `redis` / `postgres` / `mysql`：启用对应数据服务的容器 helper，各自隐含 `docker`。
- `smtp`：启用 Mailpit 容器、SMTP endpoint、消息清理和消息计数 API，隐含 `docker`。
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

Docker 自身的状态是唯一事实来源：容器的身份、配置、声明的 host 端口和 owner 都写在 label 里，没有任何登记表或 ownership 状态文件。

所有 label 以 `com.astercosm.forge.container.` 为前缀：

| label | 含义 |
| --- | --- |
| `schema` | label 契约版本（当前 `1`）；label 语义变化时递增 |
| `suite` | `TestContainerSuite` 名称（产品决定） |
| `checkout` | 当前工作目录的 hash，隔离同一机器上的多个 worktree |
| `service` | `redis`、`postgres`、`mysql`、`mailpit` 或 `redis-authenticated` |
| `kind` | `shared`（跨进程复用）或 `dedicated`（单进程独占） |
| `fingerprint` | 镜像、tag、环境变量、启动参数、端口和 `/dev/shm` 的 SHA-256 前缀 |
| `port.<容器端口>` | 创建时固定绑定在 `127.0.0.1` 上的 host 端口 |
| `owner-scope` / `owner-pid` / `owner-nonce` | dedicated 容器的 owner：主机名（Linux 上加 PID 命名空间）、PID 和每进程 nonce |

Docker 连接依次使用 `DOCKER_HOST`、`/var/run/docker.sock`，以及 Docker Desktop 的 `~/.docker/run/docker.sock`。端口只发布在 daemon 所在主机的 `127.0.0.1` 上，所以只支持本地 daemon：`DOCKER_HOST` 必须是 Unix socket、named pipe 或指向 loopback 地址的 TCP，否则直接 panic。

### 共享容器

`RedisTestContainer::start`、`PostgresTestContainer::start`、`MysqlTestContainer::start` 和 `SmtpTestContainer::start` 都执行同一步“确保一个健康容器存在”。该步骤在 suite 的 per-service 文件锁内执行；锁只串行化这个幂等步骤，不保存任何状态，输掉竞争的进程在健康检查后复用赢家创建的容器。

对 `(suite, checkout, service)` 槽位里的每个容器按创建时间从新到旧检查：

1. label 契约版本和配置 fingerprint 与当前一致；
2. 容器处于 running；
3. 每个服务端口都按 `port.<n>` label 发布在 `127.0.0.1`（或 `0.0.0.0`）的同一 host 端口；
4. 服务探针在 20 秒内通过：Redis `PING`，PostgreSQL/MySQL 连接后 `SELECT 1`，Mailpit SMTP 连接加消息 API。

第一个全部通过的容器被复用，槽位里其他容器（停止、端口丢失或错位、配置过期、无响应）全部强制删除，因此每个槽位最多只有一个容器。没有健康容器时创建新容器：名称带随机后缀，避免 Docker 网络残留的同名 endpoint 阻塞重建；host 端口每次重新分配，启动失败（端口被占用、网络冲突）会删除这次尝试并换名字和端口重试三次。新容器在两分钟内仍未通过探针才 panic，panic 信息包含容器日志尾部，失败的新容器在 panic 前删除。

- 停止的容器视为损坏并重建，不会被重新 start。**容器数据在健康复用时保留**，测试 key / 数据库名必须带进程唯一前缀（例如 pid + 自增计数）。
- `RedisTestContainer::stop()` / `restart()` 在同一 host 端口上模拟 broker 中断；其他进程在停止期间确保同一 suite 的 Redis 会重建它，所以 outage 测试应使用独立 suite。
- 容器镜像 tag 固定（redis:7-alpine、postgres:16、mysql:8.4、axllent/mailpit:v1.21.8），升级 tag 会改变 fingerprint。
- PostgreSQL helper 为容器配置 1 GiB `/dev/shm`，避免 GitHub-hosted Docker 的 64 MiB 默认值在长时间并行数据库测试中耗尽 dynamic shared memory。
- MySQL helper 以 `--table-definition-cache` 和 `--max-connections` 启动参数配置服务器，避免大型测试二进制并行创建隔离 schema 时耗尽 prepared statement 的自动 reprepare 次数，并覆盖 nextest process-per-test 的连接池；参数在重启后仍然生效，并且属于 fingerprint。
- 复用探针总预算 20 秒：服务短暂过载不会立刻被判定损坏，但持续 20 秒不可用的容器会被替换，正在使用它的其他进程也会失去连接。

### 独占容器

`AuthenticatedRedisTestContainer` 属于创建它的进程，label 记录 owner。`cleanup(self)` 是主路径并报告失败；`Drop` 是兜底：在独立线程和独立 runtime 中删除容器，最多等待 30 秒，失败通过 `tracing` 记录且从不 panic，因此在任意 Tokio runtime flavor 的测试中都能完成。进程崩溃或被杀时，reaper 删除 owner 已不存在的独占容器：owner 必须与当前进程处于同一主机和同一 PID 命名空间，且 PID 不存在，或 PID 等于当前进程但 nonce 不同（PID 复用）。其他主机或命名空间、无法确定自身命名空间、label 无法解析或 schema 不同的 owner 永远不做判断。非 Unix 平台无法证明进程已退出，不回收。

### 回收

- **过期共享容器**：作用范围是同一 suite 的共享容器；仅在确保共享容器（各服务的 `start()`）时触发。回收同一 suite（任意 checkout）中创建超过 24 小时、label 契约版本过期或本服务 fingerprint 过期、且**未在运行**的共享容器。删除不带 force，Docker 拒绝删除运行中的容器，所以另一个 checkout 仍在使用的旧容器不会被抽走；它停止后（例如 Docker 重启）才会被回收。
- **孤儿独占容器**：作用范围是 Docker daemon 上所有 Forge 独占容器（不按 suite 过滤，owner 判断见上文）；在确保共享容器和启动独占容器时触发。`stop()`、`restart()` 和手动清理不会触发任何 reaper。
- `TestContainerSuite::remove_containers().await` 是手动清理工具：强制删除该 suite 在所有 checkout 中的共享容器，返回删除数量。
- 没有 Forge label 的容器永远不会被任何路径删除。旧版本 Forge 通过 testcontainers 创建的 `aster-test-*` 容器没有这些 label，需要手动删除。

### 不变量

1. 共享容器只在三种情况下被删除：持有其槽位文件锁且它未通过健康检查；超过 TTL、配置过期且已停止；手动清理。
2. 独占容器只由其 owner 的 guard 删除，或在 owner 被证明不存在后由 reaper 删除。
3. 没有 Forge label 的容器、其他 suite 的容器从不被触碰。
4. 任何一步崩溃只会留下以上规则会回收的容器：未通过探针的槽位容器、owner 已死的独占容器、过期的已停止容器。

## 状态机与错误边界

`state` 模块在 Unix 的 `std::env::temp_dir()/aster-testcontainers-{euid}-{suite}/` 下维护 per-service 的状态文件，其中 `euid` 为有效用户 ID；非 Unix 平台仍使用 `std::env::temp_dir()/aster-testcontainers-{suite}/`：

- `ContainerStateLock`：fs2 独占文件锁，保护 read-modify-write 周期。
- `SharedContainerState`：登记存活测试进程 PID 和它们创建的资源名（如 per-test 数据库）。
- `ContainerLease`：Drop 时 prune 已退出进程的条目。测试进程异常退出时，下一次运行的 `start()` 也会 prune，孤儿资源最终会被回收。
- nextest 子进程按 `NEXTEST_RUN_ID` 登记 execution ownership。PostgreSQL 在同一 run 内滚动回收已退出进程的隔离库，保留仍存活进程和 suite-scoped template；MySQL 继续延迟保留同一 run 的资源，避免建 schema 时持续 drop 前序 schema，并在下一次 run 统一回收。
- `SuiteFixtureLock` / `SuiteFixtureState`：用于跨 nextest 进程复用产品拥有的迁移 template 或 schema snapshot。它保存 fixture/backend identity、container identity、migration/schema fingerprint、resource 和 producer version，并以临时文件 + rename 发布完整状态；产品在持锁期间验证或重建 fixture。
- fixture lock/state 文件与容器状态一样包含 checkout instance hash；并行 worktree 不会争抢或覆盖彼此的 template metadata。
- PostgreSQL / MySQL 孤儿库在删除前会转记到当前测试进程；即使回收过程再次中断，下一次运行仍能继续清理。产品完成整批 MySQL 清理后调用 `forget_resources()` 一次性解除登记。
- 共享容器的 `start()` 只在真实服务探针通过后返回（见上文健康检查顺序）；不把镜像日志文案或仅建立 TCP 连接当作 readiness 契约。

边界说明：

- 状态文件损坏或锁失败会直接 panic。这是测试设施，不是生产服务。
- 非 Unix 平台没有 `kill -0`，保守地假设进程存活，即孤儿资源不会被清理（功能正确，只是清理变懒）。
- `PostgresTestContainer::create_database()` / `create_database_from_template()` 返回 `PostgresTestDatabase`，统一负责安全建库、连接重试、孤儿库清理和显式销毁。产品侧只负责数据库名称、模板内容、migration 与 seed 数据。
- `remember_shared_resource()` / `forget_shared_resource()` 用于登记或移除 suite-scoped 的产品 fixture。它们不会随 producer PID 退出而进入 stale cleanup；产品必须以 fingerprint 驱动的协议显式清理 superseded resource。
- MySQL helper 当前只提供 root 连接 URL；涉及产品用户授权时仍由产品测试 harness 负责，避免 Forge 猜测产品账号模型。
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

- crate 自身的单元测试覆盖状态机（注册、prune、锁文件 JSON round-trip、lease 清理）和 `wait_until`。
- 容器测试（`--all-features`，需要 Docker）覆盖健康容器复用；停止、删除、配置 label 错误、端口错位或丢失、服务无响应时的重建；多个进程并发确保后恰好一个容器；独占容器在 drop、显式 cleanup 以及 owner 被杀后的回收；无 label 容器不被触碰；TTL 边界回收。测试使用进程唯一的 suite 名称并在结束时删除自己的容器。
- 消费方 crate 负责自己服务语义的集成测试，参考 `aster_forge_cache/tests/redis_container.rs`。

## 参考项目

- AsterDrive：`tests/common` 是这套机制的原始实现来源。
- AsterYggdrasil：同样形态的共享容器状态机，验证了抽象可以跨产品复用。

## 本地状态与日志测试支持

Unix 容器状态目录包含 effective UID，并验证目录所有者与其他用户写权限。锁文件通过目录句柄相对打开，不跟随符号链接、不截断；状态以唯一 `0600` 临时文件原子替换，读取有 16 MiB 上限。拒绝 unsafe 目录/文件，不自动 chmod、删除或迁移旧状态；旧共享测试容器数据由测试所有者按保留策略处理。

`logs` feature 提供 `logs::CapturedLogs`：`capture` 捕获同步调用，`capture_future` 为异步 future 的每次 poll 安装局部 subscriber，`text` 读取结果，不设置全局 subscriber。用于真实日志的脱敏、控制字符与记录边界回归测试。
