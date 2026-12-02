---
title: "aster_forge_test"
---

> API 参考：[docs.rs/aster_forge_test](https://docs.rs/aster_forge_test)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_test` 提供 Aster 产品共享的集成测试基础设施：隔离临时目录、文件型 SQLite fixture、机器级共享的后端服务容器（PostgreSQL、MySQL、Redis、Mailpit）、per-test 数据库与 Redis 命名空间、按指纹寻址的不可变 schema 模板、真实子进程 guard 和异步等待工具。

这是独立发布的测试支持 crate，产品只应将其作为 dev-dependency 使用。所有失败路径直接 panic，因为测试设施出错时测试本来就不该继续。

## 适用场景

- 集成测试需要真实 Redis / PostgreSQL / MySQL / Mailpit，而不是 mock。
- nextest 一测一进程：共享的东西（容器、模板）必须跨进程可用，进程内 `OnceCell` 只是缓存。
- 多个 checkout / worktree / 产品同时跑测试，共用一个 Docker daemon（含 OrbStack）。
- 测试崩溃、被 kill 或超时后，留下的数据库和 key 不能无限堆积。
- E2E 需要启动真实服务进程，并在失败时附带 stdout/stderr 尾部。

不适合放在这里的内容：产品的 migration、seed 和测试模型；产品的 key 语义；CI 编排。

## 设计：注册服务，按需取 handle

```rust
// 每个进程第一次调用时 ensure + 健康检查，之后返回缓存的 handle
let pg = aster_forge_test::postgres().await;

// 不可变、按指纹寻址的模板：缺失时在数据库服务器锁下构建一次。
// 指纹 = 产品 migration 的 hash（build.rs）+ 本次构建的 Forge 表（运行时由 Forge 给出）。
let fingerprint = format!(
    "{}-{}",
    env!("ASTER_TEST_SCHEMA_FINGERPRINT"),
    aster_forge_db_migration::forge_schema_fingerprint()
);
let template = pg
    .template(TemplateSpec::new("asterdrive", &fingerprint), |db| async move {
        aster_forge_db_migration::run_product_migrations::<Migrator>(&db, &lock_options)
            .await
            .expect("migrate template");
    })
    .await;

// per-test 数据库：RAII guard，测试结束时 drop
let database = pg.database_from(&template).await;
let connection = database.connect().await;

// Redis：per-test 命名空间隔离 key 和 pub/sub channel
let redis = aster_forge_test::redis().await;
let namespace = redis.namespace(); // 例如 "t_<16 hex>:"
```

MySQL 用同一套 API（`aster_forge_test::mysql()`）；内部模板是 DDL 加数据的回放。模板构建回调应调用 `aster_forge_db_migration::run_product_migrations`，与产品启动走同一条 migration 路径。

### 1. 容器：共享、无主

- **Key** = 服务名 + 配置指纹（镜像与 tag、命令行、环境变量、端口、shm）。容器名 `aster-forge-test-<service>-<fingerprint>` 不含 checkout hash 或测试二进制名，所以一台机器每种配置只有一个 PostgreSQL、MySQL、Redis、Mailpit。指纹用 FNV-1a 计算，跨 Rust 版本和进程稳定。
- **仲裁**靠 Docker 容器名唯一：每个进程都尝试创建同名容器，赢家创建，其余拿到 409 后 inspect 并复用。没有本地锁或状态文件。
- **使用前健康检查**：运行中；带预期的配置 label；发布的端口（按容器 id 查询）；异步后端探针（PostgreSQL / MySQL `SELECT 1`、Redis `PING`、Mailpit SMTP + API），探针失败带原因。
- **只有确定性状态才替换**（按 id 删除并重建）：配置 label 不符；不在运行（exited、dead、正在删除）；创建超过 180 秒宽限仍从未启动（创建者已死）；运行超过宽限却没有发布端口。这些状态等待也不会恢复，删除不会误伤正在用它的进程。
- **运行中但探针失败从不删除**：共享容器随时可能在服务其他进程或产品，探针失败多半是暂时的（连接数打满、崩溃恢复、宿主机过载、容器被 pause）。ensure 等待最多 2 分钟，仍不响应就 panic，消息说明原因、附日志尾部，并提示需要时在测试运行之间 `docker rm -f` 或 `remove_test_containers()`。宽限期内的任何未就绪状态都只等待。
- 删除规则和探针语义属于容器格式版本（`forge-test-container/2`），它是配置指纹的一部分：规则不同的 Forge 版本使用不同容器，不会按彼此的规则判定或删除对方的容器。
- **每进程缓存**：`postgres()` 等入口第一次调用时 ensure（inspect + 探针）并按容器 id 缓存 handle；之后只按名称 inspect，仍是同一个运行中的容器就直接返回，不再探针。容器被其他进程替换或停止时重新 ensure，handle 及其一次性初始化（年龄回收、MySQL 测试用户）针对新容器重建。整个 ensure（含镜像拉取与就绪等待）受同一个 5 分钟期限约束。
- **Docker 客户端**：bollard，先 `negotiate_version()`。只支持本地 daemon（Unix socket、Docker Desktop、OrbStack、Colima、Windows named pipe），端口统一走 `127.0.0.1`。
- **OrbStack**：删除后立即同名重建可能遇到残留的网络 endpoint。启动失败时按 id 删除、退避后重试（有上限），最后给出明确错误（需要重启 Docker daemon）。
- **容器没有所有者，测试从不删除共享容器**。只有两种情况会删：上面的确定性状态，或显式调用 `aster_forge_test::remove_test_containers()`。从不触碰没有 `io.astercommunity.forge-test` label 的容器；同名容器若没有该 label，ensure 直接 panic。
- 旧配置指纹的容器不会被自动删除：不同产品可能锁定不同版本的 Forge，自动清理会让它们互相删除正在使用的容器。数量受"在用的配置种类"限制，需要时用显式清理。
- 服务端配置是指纹的一部分：PostgreSQL 关闭 fsync / synchronous_commit / full_page_writes、关闭并行查询 worker（取代产品侧的 `options=-c max_parallel_workers_per_gather=0`）、`max_connections=500`、1 GiB `/dev/shm`；MySQL `table_definition_cache=32768`（`MYSQL_TEST_TABLE_DEFINITION_CACHE`）、`max_connections=1024`、`skip-log-bin`，并确保 `aster`/`asterpass` 测试用户（`MYSQL_TEST_USER`）拥有全部权限；Redis `maxmemory 256mb` + `allkeys-lru`，不持久化。

### 2. per-test 数据库（PostgreSQL、MySQL）

- **名称**：`forge_t_<unix 秒>_<12 位 hex>`，随机、带创建时间，长度在 PostgreSQL 63 字节 / MySQL 64 字节以内。
- **RAII guard**：guard 在 `CREATE DATABASE` 之前就持有名称，所以建库过程被取消时 drop 仍会清理。显式 `async fn cleanup(self)` 是主路径并报告失败；`Drop` 是兜底：在独立线程和 runtime 上阻塞清理，有超时，失败只通过 tracing 记录，从不 panic。panic 中的测试、被取消的测试、current-thread runtime 都会走到这条路径。
- PostgreSQL URL 使用 `postgres` 用户；MySQL URL 使用 `aster` 测试用户（`root_url()` 仍可用于管理操作）。
- **遗留回收按年龄**：进程第一次 ensure 服务时，删除匹配 Forge 模式且超过 N 小时（默认 6，`ASTER_TEST_RESOURCE_MAX_AGE_HOURS` 可配）的测试库。per-test 库没有存活锁，年龄是保护其他进程正在运行的测试的唯一依据，所以阈值下限为 1 小时（`MIN_MAX_AGE`）：环境变量小于 1 直接 panic，显式 `reclaim_test_databases(max_age)` 传入更小的值也按 1 小时处理。不触碰模式之外的名称（产品旧的 `*_it_*` 库不会被动）。
- **MySQL 删库**：先 `KILL` 仍在使用该库的会话，再以有界的 `lock_wait_timeout` 执行 `DROP DATABASE`。否则测试自己未提交的事务持有的元数据锁会让 guard 的 drop（current-thread runtime 上测试连接无法推进）等到超时并泄漏数据库。PostgreSQL 用 `DROP DATABASE … WITH (FORCE)`。

### 3. 模板（从 AsterDrive 迁入）

- **名称即事实来源**：`<product>_tpl_<fingerprint>_<创建时间 unix 秒>`（PostgreSQL 构建中为 `_tpb_`）。指纹覆盖产品提供的 schema 指纹、后端和 Forge 的模板格式版本。产品指纹应由两部分组成：build.rs 对产品 migration crate（`src` 全部文件和 `Cargo.toml`）的 hash，加上运行时的 `aster_forge_db_migration::forge_schema_fingerprint()`。后者由 `aster_forge_db_migration` 和 `aster_forge_db` 的 build script 对各自源码和已启用 feature 计算，因此 Forge 版本变化、表 feature 变化、path 依赖或 `[patch]` 中未发布的改动都会换模板，不需要解析 `Cargo.lock`。回收只看名称（族与创建时间）和服务器锁，不依赖建库之后才写入的注释或标记，所以任何一步崩溃留下的库都能被判定。
- **在数据库服务器锁下只构建一次**：每个族（产品 + 指纹）一把构建锁（PostgreSQL 独占连接上的 `pg_advisory_lock`，MySQL `GET_LOCK`），构建者死亡时锁随连接释放。等待有上限（10 分钟，PostgreSQL 用 `lock_timeout`），超时 panic 并给出持锁的 backend pid / 连接 id；MySQL `GET_LOCK` 返回 NULL（会话被 kill 等错误）单独报告，不当作超时。持锁者列出该族的库：已发布的直接使用；未发布的属于已死的构建者，直接删除；没有已发布的才构建。发布前确认持锁会话没有被替换，否则拒绝发布。
- **原子发布、不可变**：
  - PostgreSQL 在 `_tpb_` 名下构建，结束后先 `ALLOW_CONNECTIONS false`，再终止构建回调遗留的连接，最后 `ALTER DATABASE … RENAME` 为 `_tpl_` 名（顺序保证中间不会有新连接挡住改名）；per-test 库用 `CREATE DATABASE … TEMPLATE` 克隆，并发克隆互不阻塞。
  - MySQL 直接以 `_tpl_` 名建库，库内就绪标记表（`forge_template`）最后才置 `ready = 1`（只用于判断是否发布，不参与年龄判断）。已发布模板的 DDL（`SHOW CREATE TABLE`）每个进程读一次，按模板名缓存（重建会得到新名称，旧快照不会被误用）。克隆用服务器默认的会话设置回放 DDL（与构建一致，包括 FULLTEXT 的 stopword），关闭外键检查，以显式列清单 `INSERT … SELECT` 复制非空表（生成列由目标表计算，带表达式默认值的普通列和不可见列照常复制，`NO_AUTO_VALUE_ON_ZERO` 保留种子行中的 0）。只回放表：模板里有视图、触发器、存储过程/函数或事件时 `template()` 直接 panic 并列出它们，而不是产出静默缺少这些对象的克隆。
  - 已发布模板从不修改。构建中途被 kill 的进程只会留下未发布的构建库，下一个构建者在锁内删掉重建。
- **使用中的模板**：`template()` 在释放构建锁前为本进程取得该模板的“使用锁”，持有到进程退出（PostgreSQL `pg_advisory_lock_shared`，MySQL 进程唯一的 `GET_LOCK` 名，都在后台线程的专用连接上；进程死亡即释放）。专用连接失效（服务器重启、容器在同一端口被替换）时，下一次取锁会丢弃该连接、重连后重试一次。
- **过期模板**：同一产品其他指纹的模板在**持有其族构建锁**时回收：未发布的（死掉的构建）不论年龄直接删除；已发布的在名称中的创建时间超过 N 小时**且**没有任何存活进程持有其使用锁时删除。
- 取代 AsterDrive 产品侧的模板代码、`SuiteFixtureLock` 文件状态，以及作为产品工具的 `create_shared_database` / `drop_shared_database`；`ensure_schema_template` 被这套 API 取代并删除。

### 4. Redis：按 key 前缀隔离

- **命名空间**：每个测试从 handle 取一个唯一命名空间（`namespace()`），用它派生 cache key（`key()`）、config sync 命名空间/topic 和 event bus channel（`name()` / `channel()`）。pub/sub 在 Redis 各 DB 之间是全局的，所以不用 DB 编号隔离。
- **清理**：guard drop 时 `SCAN MATCH <prefix>*` + `DEL`；`cleanup()` 是显式路径并返回删除数量。
- **遗留**：共享 Redis 以 `maxmemory 256mb` + `allkeys-lru` 运行，遗留 key 会被淘汰，无需追踪。
- **服务端限制**：共享 Redis 默认用户的 ACL 是白名单：只放行 Forge 组件用到的命令类别（`@read`、`@write`、`@keyspace`、`@pubsub`、`@scripting`、`@transaction`、`@connection`），再去掉其中的 `@dangerous` 与 `@admin`（`FLUSHALL`、`FLUSHDB`、`KEYS`、`CONFIG`、`SHUTDOWN`、`SWAPDB`、`CLIENT KILL`、`ACL`、`MONITOR`、`SORT` 等）以及 `SCRIPT FLUSH/KILL`、`FUNCTION`。测试执行这些命令直接得到 `NOPERM`，不论客户端怎么写。完整 ACL 在单元测试里用同一命令行的独占容器逐条验证（包括 `SHUTDOWN`）。
- 需要停止/重启 Redis 的断线测试用 `IsolatedRedisTestContainer`（独占、固定 host 端口、drop 时删除）；需要密码的用 `AuthenticatedRedisTestContainer`。两者都带 Forge label，崩溃遗留可被显式清理删除。

### 5. Mailpit

共享 Mailpit 不能整箱清空或计数。每个测试取一个 `mailbox()`：唯一收件域名（`t<16 hex>.test`），`address(local)` 生成收件人，`message_count()` / `clear()` 只作用于收件地址（To/Cc/Bcc 解析后的地址，不看显示名）属于该域名的邮件，并按消息 ID 删除。Mailpit 以 `--max 0 --max-age 6h` 运行：不按数量淘汰（否则其他测试的流量会挤掉本测试的邮件），按年龄回收。

### 回收协议（版本 1，冻结）

不同 Forge 版本的测试进程会共用同一台数据库服务器，判断“能否删掉别人的模板”只依赖服务器锁，所以锁名推导是版本之间的契约，已冻结并由单元测试钉住具体值：

| 锁 | PostgreSQL | MySQL |
| --- | --- | --- |
| 族构建锁 | `pg_advisory_lock(k("build:" + family))` | `GET_LOCK('ftb_' + h(family))` |
| 模板使用锁 | `pg_advisory_lock_shared(k("use:" + template))` | `GET_LOCK('ftu_' + h(template) + '_' + 进程 12 hex)` |

`h` 为 FNV-1a-64 的 16 位 hex；`k` 为 FNV-1a-64(`forge-test-template-lock`, 名称) 右移一位。模板名和 per-test 库名同样冻结。要改任何一项必须引入新协议版本，并在旧版本 Forge 可能仍在运行期间继续遵守旧锁。

### 不变量

1. Forge 只删除带 Forge label、且处于确定性不可用状态或被显式清理覆盖的容器；运行中的容器从不因探针失败被删。
2. Forge 只删除以下数据库：本进程存活 guard 持有的；匹配 Forge per-test 模式且名称中的创建时间超过年龄阈值的；持有族构建锁时删除的模板——未发布的构建库，或名称超龄且无存活进程使用的已发布模板。
3. 已发布模板从不改变，测试不会观察到未发布的模板。
4. 任何一步崩溃留下的资源都会被规则 1 或 2 回收。

### 取消点

- 容器：创建后、启动前被取消，容器留在 created 状态；宽限内其他进程等待，超出宽限仍未启动则删除重建。
- per-test 数据库：guard 在建库前就存在，取消在任何 await 处都会触发 drop 清理；进程被 kill 时由年龄回收兜底。
- 模板：构建者在发布前任何一点死亡（取消、panic、kill），锁随连接释放，未发布的构建库由下一个构建者在锁内删除。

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

- `containers`：共享服务容器（bollard）与显式清理。
- `redis` / `postgres` / `mysql`：对应服务与 per-test 资源，各自隐含 `containers`，并各自声明自己的 SQLx 驱动（`postgres-core` / `mysql-core`）；`*-native-tls` 为对应的 native-tls 变体。
- `smtp`：Mailpit 服务与 per-test mailbox，隐含 `containers`。
- `process`：真实子进程 guard 和 loopback 临时端口分配。
- `logs`：局部日志捕获，并显式启用所需的 `tracing/std`。

```toml
[dev-dependencies]
aster_forge_test = { version = "=0.1.0-alpha.6", features = ["postgres", "mysql", "redis"] }
```

### 显式清理

```rust
// 删除本机所有 Forge 测试容器（共享服务与崩溃遗留的独占容器）。运行中的测试会失败，只在测试运行之间调用。
aster_forge_test::remove_test_containers().await;
```

旧版本按 checkout hash 命名、没有 Forge label 的容器（`aster-test-<suite>-<hash>-<service>`）不会被它删除，升级后可一次性执行 `docker rm -f $(docker ps -aq --filter name=aster-test-)`。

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

- crate 自身对真实 Docker 测试（Linux CI 上 `cargo test -p aster_forge_test --all-features`，MySQL 只在 CI 跑）：
  - 容器：健康容器被复用；停止、删除、错误配置、端口未发布各自被重建且旧容器消失；运行中但从不应答的旧容器等待后 panic 且仍保留；被 pause 的容器和连接数打满的容器被等待并原样复用；仍在启动的年轻容器被等待；超出宽限、从未启动的容器被替换；无 Forge label 的同名容器从不被触碰；显式清理只删 Forge label 容器；四个进程并发 ensure 同一服务最终只有一个容器；缓存跟随被替换的容器。
  - 数据库：显式 cleanup、drop、panic 中的测试、current-thread runtime 内 drop 都删除数据库；年龄回收只删超龄的 Forge 名称（新的、其他前缀、产品名称都保留），阈值两侧边界由单元测试覆盖。
  - 模板：只构建一次、发布后不可连接且克隆可写互不影响；两个构建者并发时第二个在服务器锁上等待（由 pause point 和 `pg_locks` / `performance_schema.metadata_locks` 确定性观察）再直接使用；构建进程被 SIGKILL（PostgreSQL）或构建 future 被取消后，下一个构建者重建；指纹变化时：超龄且无人使用的旧模板被清理，年轻的和被存活进程持有使用锁的保留，未发布的构建库（无注释/标记）不论年龄被清理；MySQL 克隆保留外键、FULLTEXT 索引和数据行，不复制就绪标记；带视图/触发器/函数的 MySQL 模板被拒绝并列出对象；MySQL guard 在测试自己的事务持有元数据锁时仍能及时删库；使用锁保持线程丢失会话后重连；构建者在被占用的族锁上等待（PostgreSQL）。锁名推导的具体值由单元测试钉住。
  - Redis：命名空间隔离 key 和 pub/sub，cleanup 只删自己的 key（跨多页 SCAN），drop 在 current-thread runtime 内完成；服务端内存策略（读容器命令行，`CONFIG` 对测试不可用）；ACL 白名单放行 Forge 用到的命令、拒绝危险命令；独占容器 stop/restart 后端点不变。
  - Mailpit：mailbox 只计数、只清理自己的邮件。
- 消费方 crate 负责自己服务语义的集成测试，参考 `aster_forge_cache/tests/redis_container.rs`。

## 参考项目

- AsterDrive：`tests/common` 中的模板与 `SuiteFixtureLock` 是模板机制的来源，迁移后由本 crate 提供。
- AsterYggdrasil：进程内模板缓存在 nextest 下失效，迁移后获得跨进程模板。

## 日志测试支持

`logs` feature 提供 `logs::CapturedLogs`：`capture` 捕获同步调用，`capture_future` 为异步 future 的每次 poll 安装局部 subscriber，`text` 读取结果，不设置全局 subscriber。用于真实日志的脱敏、控制字符与记录边界回归测试。
