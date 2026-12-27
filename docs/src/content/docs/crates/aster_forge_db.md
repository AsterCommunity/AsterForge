---
title: "aster_forge_db"
---

> API 参考：[docs.rs/aster_forge_db](https://docs.rs/aster_forge_db)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_db` 提供 SeaORM 相关的共享基础设施：数据库连接、连接关闭、查询重试、搜索 query 处理、排序 helper、事务封装，以及 Forge 自有表共用的 `ForgeStore` / `ForgeReady` 机制。这个 crate 不拥有任何表（RFC 0001）：每张 Forge 自有表连同它的 entity、store、迁移条目和旧表导入都在拥有它的领域 crate 里，见下文[Store 的构造](#store-的构造forgeready-与-forgestore)末尾的列表。Migration 执行协调和 migration-only schema helper 由 `aster_forge_db_migration` 提供。

只用表功能的程序依赖 `aster_forge_db` 和领域 crate 的 `store` feature：两者都不会把 `aster_forge_db_migration` 或 `sea-orm-migration` 拉进依赖树（CI 用 `scripts/ci/check-db-runtime-isolation.py` 检查）。建表由拥有 schema 的组件运行 `aster_forge_db_migration::run_product_migrations` 完成，可以是另一个二进制或迁移 CLI。这个 crate 不含 DDL，也不知道 migration 条目名。

## 适用场景

原生池观测使用 `DbHandles::record_pool_metrics("main")`，报给打开句柄时传入的 recorder；没有 recorder 时什么也不做。调用方提供应用内唯一、静态、低基数的池身份，组合 writer/reader 角色形成 `main.writer` / `main.reader`，多个 DbHandles 必须使用不同身份（如 main/audit），不能从 URL、凭据或用户输入生成。只读 SQLx idle/used/真实 max，不执行 SQL/Ping。独立 SQLite reader 单独采样，复用 writer 不伪造 reader。mock/disconnected 无原生统计，省略。SQLx 未公开累计等待和获取阶段超时，当前不伪造这些指标。

- 多数据库 URL 连接和连接池配置。
- `DbHandles` 管理读写连接并在 shutdown 时关闭。
- transient 数据库错误重试。
- SeaORM 查询排序、全文搜索条件复用。
- 事务 helper：提交副作用（`with_transaction_effects`）、读快照（`with_read_snapshot`）、与后端无关的加锁读取（`lock::LockingSelect`）。
- Forge 自有表的 store 构造机制（`ForgeStore`、`ForgeReady`、`SchemaPreflight`）。

不适合放在这里的内容：

- 产品业务实体和产品专属 migration。
- repository 业务查询。
- 权限过滤。
- 数据库配置来源和加密存储。

## Cargo 接入

```toml
[dependencies]
aster_forge_db = { git = "https://github.com/AsterCommunity/AsterForge" }
```

默认 feature 提供连接、retry、search、sort、transaction 和 `ForgeStore` 机制这类基础数据库工具，外加三种数据库后端 `sqlite`、`postgres`、`mysql`（见下文[数据库后端](#数据库后端)）和默认的 `rustls-aws-lc-rs` 数据库 TLS 后端（见下文[数据库 TLS 后端](#数据库-tls-后端)）；两者都由产品选一次。Forge 自有表都在它们的领域 crate 里，由那些 crate 的 `store` / `migrations` feature 提供。原来的 `all`、`runtime-component`、`runtime-lease`、`scheduled-task`、`mail-outbox*`、`system-config` feature 已删除。

SQLite 在所有构建里都走 sea-orm 的 `RETURNING` 路径（#293）：`sqlite` feature 同时开启 sea-orm 的 `sqlite-use-returning-for-3_35`，`Insert::exec` 是一条 `INSERT … RETURNING`，`ActiveModel::update` 是一条 `UPDATE … RETURNING`，连接时拒绝低于 3.35 的 SQLite（内置的 libsqlite3 更新）。带 `aster_forge_db_migration` 的构建原本就经 sea-orm-migration 打开了它，现在不带 migration 的构建（这个 crate 自己的测试、只用领域 `store` 的程序）也走同一条路径。结果不变：冲突的插入仍是 `RecordNotInserted`，更新不存在的行照旧失败；更新返回的是这条语句写入的行，不含 `AFTER UPDATE` 触发器随后做的修改。

### 数据库后端

**后端规则（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)「数据库后端」一节，#293）：每种后端一个 feature，可以任意组合，默认三种全开；产品只选一次。**

| Feature | 含义 |
| --- | --- |
| `sqlite` | SQLite 驱动（sea-orm 的 `sqlx-sqlite`，含内置的 libsqlite3），并开启 `sqlite-use-returning-for-3_35` |
| `postgres` | PostgreSQL 驱动（sea-orm 的 `sqlx-postgres`） |
| `mysql` | MySQL 驱动（sea-orm 的 `sqlx-mysql`）。只表示 MySQL：MariaDB 不受支持（#174），`mariadb://` 仍是不支持的 scheme。最低 MySQL 8.0.19：`CHECK` 约束 8.0.16 起才执行（更早的版本解析后忽略），`aster_forge_db_migration` 的 name-key 回填用到 8.0.19 的派生表行构造。`DatabaseOpen::open` 连上后读一次 `VERSION()`，低于 8.0.19、MariaDB、TiDB 或读不出版本都拒绝启动（#536、#863） |
| 都不开 | 能编译。所有数据库 URL 都在 `DatabaseConfig::validate()`（配置加载时）和 `DatabaseOpen::open` 里、连接之前被拒绝，返回 `DbConfigProblem::BackendNotCompiled { backend, feature }`（`open` 里是 `DbOpenError::Config(..)`），写明要开启的 feature |

- **在哪里选**：产品依赖 `aster_forge_db_migration` 时在它上面选（它把同名 feature 转发给这个 crate），否则在这里选。反过来只在这里开了某个后端、`aster_forge_db_migration` 却没开，构建会失败：这个 crate 声明 `links = "aster_forge_db"`，build script 把编进的后端写进 Cargo 的 `links` 元数据，`aster_forge_db_migration` 的 build script 读到自己缺的后端就报 `cargo::error`，写明要在它上面开哪个 feature。
- 其他 Forge crate 一律 `default-features = false`、不开后端 feature，也不开 sea-orm / sea-orm-migration 的 `sqlx-*` 或 sqlx 的数据库 feature；workspace 里的 `sea-orm`、`sea-orm-migration`、`sqlx` 不带驱动 feature。`scripts/ci/check-db-tls-selection.py` 和 `scripts/ci/check-db-runtime-isolation.py` 检查这一点。测试在 dev-dependencies 里像产品一样选后端。
- 产品自己也不要再开 sea-orm 的 `sqlx-*`：错误分类和连接代码按 Forge 的 feature 编译，产品绕过 Forge 打开一个 Forge 没编进的后端的连接时，这个后端的锁超时和死锁分类就不存在。
- 只用 SQLite 的程序：`aster_forge_db = { default-features = false, features = ["sqlite"] }`（依赖迁移 crate 时写在 `aster_forge_db_migration` 上）。这样既不编 PostgreSQL / MySQL 驱动，也不编数据库 TLS：TLS feature 只经网络后端作用到 sqlx（见下一节）。实测一个只跑一条查询的程序从三种后端的 7.36 MB 降到 3.16 MB。

### 数据库 TLS 后端

**TLS 规则（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)，#166）：编译期最多选一个，默认 `rustls-aws-lc-rs`；运行时不做任何选择。**

| Feature | 含义 |
| --- | --- |
| `rustls-aws-lc-rs`（默认，推荐） | sqlx 的 rustls，provider 是 aws-lc-rs（`sqlx/tls-rustls-aws-lc-rs`，同时开启 `aster_forge_tls/aws-lc-rs`） |
| `native-tls` | 平台 native TLS（sqlx 的 `tls-native-tls`，与 sea-orm 的 `runtime-tokio-native-tls` 相同） |
| 两个同时开 | 编译错误：sqlx 无法按连接选择后端，两者都编译时会静默优先 native-tls。错误信息说明要关闭默认 features，并给出用 `cargo tree -e features -i aster_forge_db` 找到另一条依赖边的方法 |
| 都不开 | 允许（RFC 0001 OQ1）：只能明文连接（MySQL 8 默认的 `caching_sha2_password` 在明文连接上还需要 sqlx 的 `mysql-rsa`，由产品自己开启）。URL 要求 TLS（PostgreSQL 的 `sslmode=require`、`verify-ca`、`verify-full`；MySQL 的 `ssl-mode=REQUIRED`、`VERIFY_CA`、`VERIFY_IDENTITY`）时，`DatabaseOpen::open` 在连接前返回 `DbOpenError::Config(DbConfigProblem::TlsNotCompiled(..))`，source 是共享的 `aster_forge_tls::TlsNotCompiled`，写明要开启的 feature；不重试 |

- TLS feature 只在开了网络后端（`postgres` 或 `mysql`）时才作用到 sqlx（`sqlx?/…`）：只开 `sqlite` 的构建不编数据库 TLS。`rustls-aws-lc-rs` 仍然会开启 `aster_forge_tls` 的加密实现。
- `rustls-aws-lc-rs` 不经过 sea-orm 的 `runtime-tokio-rustls`：sea-orm 2.0.4 没有 aws-lc-rs 的 runtime feature，`runtime-tokio-rustls` 固定映射到 sqlx 的 ring。所以这个 crate 在所有构建里都开启 sea-orm 不带 TLS 的 `runtime-tokio`（没有 TLS 后端时照样能明文连接），`rustls-aws-lc-rs` 再直接在 sqlx 上选 TLS（`Cargo.toml` 里的 `FIXME(TLS)` 写明了移除条件）。默认构建的普通依赖树里因此没有 ring。
- TLS 后端由产品在 `aster_forge_db` 上选一次（`aster_forge_db_migration` 转发同名 feature），其他 Forge crate 一律 `default-features = false`，不替产品选。产品直接依赖 sea-orm 时只开 `runtime-tokio`，不要开 `runtime-tokio-rustls`：它会带进 ring，`aster_forge_tls` 的编译期检查会拒绝。
- 依赖 `aster_forge_db` 时写了 `default-features = false` 的产品必须自己点名一个后端，否则数据库连接只能明文。

### 测试专用 feature 与 release 构建

`test-support`（`database-container-tests` 也会隐式开启它）把活的 `pause_point!`、`testing::interleave` 场景 API、
`fail_commit` 提交失败注入和锁等待探针 `testing::lock_wait`（见「测试要求」）编进二进制，只能在 `[dev-dependencies]` 里开启。若产品在普通 `[dependencies]` 里开启，
Cargo 的 feature 合并会把这些测试钩子带进发布产物，所以 `aster_forge_db` 的 `build.rs` 直接拒绝构建：

- **检测条件**：feature 开启（`CARGO_FEATURE_TEST_SUPPORT`）**且** Cargo 的 `PROFILE` 为 `release`。`PROFILE`
  对 `release`、内置的 `bench` 以及所有（直接或间接）`inherits = "release"` 的自定义 profile（例如模板的
  `profiling`、`release-performance`）都是 `release`；对 `dev`、`test` 和继承 `dev` 的 profile 是 `debug`。
  `cargo check`、`cargo clippy` 与 `cargo build` 行为一致。
- **不看 opt-level 和 debug assertions**：产品常在 dev profile 里调高 `opt-level` 加速测试，release 派生
  profile 也可能重新打开 debug assertions，两者都区分不了「会发布」和「不会发布」。从继承 `dev` 的 profile
  发布的产品不在这道检查之内，由 aster-automation 的测试专用 feature 守卫（CI 里的依赖图检查）覆盖。
- **报错**：构建失败并说明是哪个 crate 的哪个 feature、只能经 `[dev-dependencies]` 开启，以及用
  `cargo tree -e features -i aster_forge_db` 找出是哪条依赖边开启了它。
- **逃生口（仅限测试）**：确实需要在 release profile 下跑测试（`cargo test --release`、`cargo bench`）时设置
  `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`。只认 `1`，其他值视为未设置并在报错里指出；放行时输出一条
  Cargo warning。改变该变量会让 build script 重新运行，已缓存的构建不会掩盖新设置或取消的逃生口。
  产出发布产物的构建永远不要设置它。

## 连接与关闭

核心类型：

- `DatabaseConfig::opener()` 返回的 builder `DatabaseOpen`
- `DatabaseConfig`、`DatabaseConfigInput`（URL 类型是 `aster_forge_utils::url::CredentialedUrl`）
- `DbHandles`
- `DbMetricsRecorder`、`SharedDbMetricsRecorder`
- `DbQueryMetric`（`DbMetricBackend`、`DbQueryKind`、`DbQueryOutcome::{Succeeded, Failed}`）和 `DbPoolMetric`

典型接入：

```rust
// 不调用 .metrics(..) 就没有 DB 指标，调用处一眼可见。
let writer = config.database.opener()
    .metrics(Arc::new(aster_forge_metrics::DbClientMetrics::new(&provider)?))
    .open()
    .await?; // DbWriter
run_migrations(writer.writer()).await?;
let db = writer.attach_reader().await?; // DbHandles
db.record_pool_metrics("main");
```

- `open()` 返回只有 writer 的 `DbWriter`，失败是 `DbOpenError`（#611，见下文「错误」）。它先执行
  `DatabaseConfig::validate()`（空 URL、无法合并的凭据、`pool_size` 为 0 都直接返回 `DbOpenError::Config`，
  不进入重试），再按 `retry_count` 连接 writer，重试用完是 `DbOpenError::Connect`。URL 只接受 `sqlite:`、`postgres://`、
  `postgresql://` 和 `mysql://`（scheme 不区分大小写）；其他 scheme，包括 `mariadb://`（不支持 MariaDB，
  #174），在连接前返回 `DbConfigProblem::UnsupportedUrlScheme { scheme }`，错误信息列出支持的 scheme。
- 连上 MySQL 之后，每次 `open()` 先用一条语句读 `VERSION()` 和有没有 Aria 存储引擎（`open_dedicated` 不再读），
  拒绝 Forge 不支持的服务器（#536），关掉刚建的池，返回 `DbOpenError::Server(ServerProblem)`：低于 8.0.19 是
  `ServerProblem::TooOld { found, minimum }`（`ServerVersion`，只有三个数字，不带服务器原文）；MariaDB 是
  `ServerProblem::Unsupported { server: UnsupportedServer::MariaDb, minimum }`，任何版本都拒绝（#174）：
  `VERSION()` 带 `-MariaDB` 后缀（MariaDB 文档规定的格式），或者服务器有 Aria 引擎（每个 MariaDB 都有，MySQL
  没有；用 `--version=…` 去掉了后缀的 MariaDB 也认得出）；TiDB 是
  `ServerProblem::Unsupported { server: UnsupportedServer::TiDb, minimum }`，任何版本都拒绝（#863），也没有兼容路径：
  它的 `VERSION()` 是固定的 `8.0.11` 加 `-TiDB-` 再加 TiDB 自己的版本（如 `8.0.11-TiDB-v8.5.3-serverless`，
  分隔符在 TiDB 源码里固定不变），所以不会被当成旧 MySQL 报 `TooOld`；用 `server-version` 配置改掉版本文本的
  TiDB 认不出来；读不出开头的
  `major.minor.patch` 是 `ServerProblem::VersionUnreadable { minimum }`。版本号后面跟非数字后缀
  （`8.0.36-0ubuntu0.22.04.1`、Percona 的 `8.0.36-28`）照常识别。PostgreSQL 还没有写下最低版本，不检查；
  SQLite 用内置的 libsqlite3。
- 这项检查公开为 `aster_forge_db::check_server(&DatabaseConnection) -> Result<(), DbOpenError>`（#866），
  `open()` 调的就是它，只有这一份实现。产品自己建连接、不经过 `open()` 的离线工具（例如 AsterYggdrasil 的
  `database-migrate`：源库只读、目标库单连接池）在连接上先调它，拒绝和 `open()` 完全一样：
  `DbOpenError::Server(ServerProblem)`；查询失败是 `DbOpenError::Connect`；不会返回 `DbOpenError::Config`。
- 打开后只有 writer（`DbWriter`：`writer()`、`attach_reader()`、`close()`）。产品跑完 migration 后调用
  `writer.attach_reader()`，它消耗 `DbWriter`、返回 `DbHandles`（typestate，#611）：文件型 SQLite 打开独立的
  `query_only` reader 池（最多 `pool_size` 个连接，writer 仍是单连接）；其他后端和内存 SQLite 继续经
  writer 读。reader 必须在 migration 之后接上，因为全新安装时只读 reader 无法在数据库文件和 schema
  存在之前打开。类型保证只接一次，也保证接上之前没有 `reader()`；reader 连不上时关掉 writer，返回
  `DbOpenError::Connect`。migration 失败时用 `writer.close()` 关池。
  **SQLite URL 的 `mode=rwc`**：只有不带 query 的 `sqlite://` 文件 URL 会自动补 `?mode=rwc`；已经带 query 的 URL
  （例如 `sqlite://data/app.db?cache=private`）原样保留，要创建尚不存在的数据库文件必须在 query 里自己写
  `mode=rwc`（只写 `cache=…` 时 sqlx 按默认 `mode=rw` 打开，缺文件会失败为 `DbOpenError::Connect` /
  `Unreachable`）。这种情况下 Forge 在连接失败时补一条 DEBUG 日志（`reason = "sqlite_url_missing_mode_rwc"`），
  提示缺的是 `mode=rwc`；`sqlite:` 省略 `//` 的写法同样适用。
- PostgreSQL 和 MySQL 的池在交出空闲连接之前检查服务器是否接受写入（#467），代替原来每次取连接时的 ping，
  代价相同（一次往返）：PostgreSQL 读 `current_setting('transaction_read_only')`，MySQL 读
  `@@global.read_only OR @@global.innodb_read_only`（`super_read_only` 会同时置上 `read_only`）。服务器拒绝写入时，
  整个池每 2 秒最多关掉一个连接（第一次拒绝立即关）、新建一个；新连接按主机名重新解析（sqlx 每次建连都
  `TcpStream::connect((host, port))`），所以故障切换后主机名已指向新主库时，池在大约「连接数 × 2 秒」内全部移到新主库，
  不用重启，也不用等 sqlx 默认 30 分钟的 `max_lifetime`。两次替换之间，拒绝写入的连接照常交出：读正常，写入照常
  失败为 `ReadOnly`。所以只读窗口（维护时的 `super_read_only`、提升前的几秒、DNS TTL）里不会每个请求都重连，
  被降级的服务器每个池每 2 秒只多一个新连接。第一次拒绝记一条 WARN，它的恢复记一条 INFO；同时连到可写和只读
  服务器（切换中新旧连接并存，或轮询 DNS 混进了副本）时每次探测都会翻转，WARN 每分钟最多一条，只有记过 WARN
  的拒绝才在恢复时记 INFO，其余是 DEBUG（只是继续用着的连接是 TRACE）。探针的每条日志都带 `backend` 和池的
  `role`（`writer`，或 `DbHandles::open_dedicated` 的 `dedicated`），同一进程里的多个池能区分开。SQLite 保持 ping。
  `tests/read_only_failover.rs` 让池经过一个测试自己的 TCP 转发器（代替主机名）连接，旧服务器变只读后把转发器指向
  另一台可写服务器，断言替换频率和写入落到新服务器。
  - 每个 Forge 池都是写池，都会检查。把 Forge 池指向只读副本，会每 2 秒换一个连接（不会失败，但连接持续重建）；
    产品以后要加副本池时，再为它加一个明确的访问类型。
  - MySQL 上拥有 `SUPER` 或 `CONNECTION_ADMIN` 的账号在只有 `read_only`（没有 `super_read_only`）时仍能写入，
    检查照样把服务器当作只读；产品的数据库账号不要有这两个权限（这也能防止写到被降级的旧主库）。
  - 不覆盖：前面有代理（PgBouncer、ProxySQL 等）、代理把新连接继续路由到旧主库的情况。关掉客户端连接不会让代理
    换后端。也不设 `max_lifetime`。
- **语句级与锁级超时（#91）**：Forge 打开连接时不设置任何语句级或锁级超时。PostgreSQL 的 `statement_timeout`、
  `lock_timeout` 和 MySQL 的 `innodb_lock_wait_timeout`、`lock_wait_timeout`、`max_execution_time` 都保持服务器、
  角色或账号的默认值（PostgreSQL 默认 `0`，即无上界；MySQL 默认行锁等待 50 秒、元数据锁等待 1 年）。Forge 显式设置的
  只有连接获取等待 `acquire_timeout`（30 秒，等池里的空闲连接）和 SQLite 的 `busy_timeout`（15 秒）。所以一个卡住的
  事务可能让同池其他事务在 PostgreSQL 上无上界地排队，直到持有者结束；可选的事务期限
  `RetryConfig::within(deadline)` 是 Forge 提供的运行期兜底（到点取消服务器上正在执行的语句并回滚，见「事务期限」）。
  产品需要语句或锁超时时自己选择：写事务加 `RetryConfig::within(deadline)`；或按部署设置服务器、角色或账号默认值
  （PostgreSQL `ALTER ROLE … SET statement_timeout`/`lock_timeout`，或在 URL 的 `options` 参数里传
  `-c statement_timeout=…`，sqlx 原样交给 libpq；MySQL 在连接后 `SET SESSION innodb_lock_wait_timeout`、
  `lock_wait_timeout`、`max_execution_time`，例如 `aster_forge_audit` 的专用连接）；SQLite 依赖 15 秒 busy timeout。
  Forge 不提供超时配置字段，直到有产品需要它。
- 句柄保存打开时的 recorder：查询回调、reader 的回调和 `record_pool_metrics` 都用它。
  `DbHandles::single(connection)` 包装已有连接（writer 和 reader 是同一个），没有 recorder，也没有配置；只给测试用（feature `test-support`，#611），它跳过 `open()` 的所有检查，所以生产环境的句柄只能来自 `DbWriter::attach_reader`。

指标钩子归本 crate 所有，`aster_forge_db` 不依赖任何指标后端（RFC 0001：L0 不依赖 L1）。
`DbMetricsRecorder` 只描述 db 产出的事实：每条查询的后端、低基数类型、是否失败和耗时，以及
`record_pool_metrics` 读到的原生连接池快照；不含 SQL 文本和参数。打开时 `enabled()` 返回 `false`
则不安装逐查询回调。`record_db_pool` 默认什么也不做。label 和 instrument 由实现方决定：
`aster_forge_metrics::DbClientMetrics`（`db` feature）记录共享的 `db.client.*` instruments，产品也
可以自己实现这个 trait。SeaORM 只对 `execute_raw` 和查询方法调用指标回调，`execute_unprepared`
不计入，而且回调对外不可见；SQL 文本因此统一经 `ExecuteSql` 执行（下一节）。

### SQL 文本：`ExecuteSql`

`aster_forge_db::ExecuteSql` 为所有 `ConnectionTrait` 实现（连接、`DatabaseTransaction`、`TransactionRef`、
迁移里的 `SchemaManagerConnection`），用 `use aster_forge_db::ExecuteSql as _;` 引入。两个方法按协议区分：

| 方法 | 协议 | 指标 | 什么时候用 |
| --- | --- | --- | --- |
| `execute_sql(sql)` | 预处理语句（`execute_raw`） | 连接自己的回调记录，与查询构建器的语句完全相同 | 默认：一条语句，没有绑定参数。SQLite 也能顺序执行多条语句 |
| `execute_unprepared_sql(sql, metrics)` | 非预处理（simple query） | 记一条到传入的 recorder：后端、首个关键字的类型（脚本取第一条语句）、是否失败、`Instant` 计时 | 预处理协议拒绝的 SQL：PostgreSQL、MySQL 的多语句脚本，MySQL 不在预处理协议里的语句（错误 1295：`LOCK TABLES`、`UNLOCK TABLES`、`CREATE TRIGGER`、`DROP TRIGGER`、`SHUTDOWN`） |

```rust
use aster_forge_db::ExecuteSql as _;

db.execute_sql("CREATE INDEX idx_items_name ON items (name)").await?;
// 预处理协议不接受多语句，用非预处理路径，并把打开句柄时用的 recorder 传进来。
db.execute_unprepared_sql(
    "CREATE TABLE a (id integer); CREATE TABLE b (id integer)",
    Some(recorder.as_ref()),
)
.await?;
```

- 两个方法都原样返回 SeaORM 的 `DbErr`，记录指标不改变结果和错误分类（`database_error_kind` 照旧）。
- `execute_unprepared_sql` 的 `metrics` 是 `DatabaseConfig::opener().metrics(recorder)` 用的同一个 recorder；
  传 `None` 或 `enabled()` 为 `false` 时不记录。它的计时包含取池连接（事务里是事务锁），SeaORM 回调的计时不含。
- 不要直接调用 `ConnectionTrait::execute_unprepared`：`ExecuteSql` 是 Forge 里唯一的调用点（#191）。
  共享的 clippy 禁用清单会在 aster-automation 合入对应条目后强制这一点（aster-automation#15）。
- `aster_forge_test` 在 `aster_forge_db` 之下，不能依赖它；它的管理连接（建库、删库）用 `execute_raw`，不记指标。

`DatabaseConfig` 从产品配置段 `DatabaseConfigInput::resolve` 得到（见下一节），或者直接写结构体字面量（#611 起没有 `new` / `with_credentials` 构造函数）。`url` 是 `aster_forge_utils::url::CredentialedUrl`：完整 URL 是正常的写法，凭据要自己 percent-encode：

```rust
let config = aster_forge_db::DatabaseConfig {
    url: "postgres://user:encoded-password@db.example/app".into(),
    pool_size: 10,
    retry_count: aster_forge_db::DEFAULT_RETRY_COUNT,
};
let writer = config.opener().open().await?;
```

部署系统提供原始 username/password 时，使用显式分离凭据模式。base URL 不能包含
userinfo，原始凭据不需要 trim 或预编码：

```rust
let url = aster_forge_utils::url::CredentialedUrl::Credentials {
    base_url: "postgres://db.example:5432/app?sslmode=require".into(),
    username: Some("app-user".to_string()),
    password: Some(raw_password),
};
```

### 作为产品配置段

产品静态配置的 `[database]` 段直接用 Forge 的 `DatabaseConfigInput`（`serde`），产品不再复制一份 `DatabaseConfig` 再写转换函数（#197）：

| 字段 | 默认 | 说明 |
| --- | --- | --- |
| `url` | `None` | `Option<aster_forge_utils::url::CredentialedUrl>`；默认值属于产品（各自的 SQLite 路径） |
| `pool_size` | `10` | 非 SQLite 连接池和 SQLite reader 池的上限 |
| `retry_count` | `DEFAULT_RETRY_COUNT`（3） | 启动时连接的重试次数 |

整个段或其中任意字段都可以省略。`input.resolve(PRODUCT_DEFAULT_DATABASE_URL)?` 用段里的 URL，没有时用产品默认值，校验后返回连接用的 `DatabaseConfig`；`DatabaseConfig::url` 始终是 `CredentialedUrl`，不是 `Option`，所以 `DatabaseConfig::opener` 和其余消费方不处理“没有 URL”。输入的默认值就是 10 和 `DEFAULT_RETRY_COUNT`（3）。

```rust
// config.database: aster_forge_db::DatabaseConfigInput, validated by load_config
let database = config.database.clone().resolve(PRODUCT_DEFAULT_DATABASE_URL)?;
let writer = database.opener().open().await?;
```

`aster_forge_config` 的 `db` feature 给 `DatabaseConfigInput` 实现 `ValidatableConfig`（调用 `DatabaseConfigInput::validate()`）：段里写了的东西在加载时就校验（给出的 URL 不能为空、scheme 必须受支持、凭据要能与 base URL 合并、`pool_size` 至少为 1），坏配置在任何连接之前失败。没写 URL 在这一步合法，`resolve` 补上默认值后再整体校验。默认 SQLite 路径如果要相对配置文件目录解析，产品在 loader 里先把默认值填进 `url` 再解析路径，`resolve` 就用这个值。

URL 是 `aster_forge_utils::url::CredentialedUrl`（见 `aster_forge_utils` 文档，#626 取代了 `DatabaseUrl`）：`Url` 与 `Credentials` 是互斥模式，完整 URL 不会再次编码；untagged serde，产品配置可以继续使用字符串 URL，或使用包含 `base_url`、username/password 的结构化输入；再次序列化时只保留 `base_url`，不会输出原始凭据。
SQLite 继续使用完整 URL 模式，路径和 reader/writer pool 行为不变。结构化配置错误在进入
retry loop 前返回 `DbConfigProblem`（`validate`、`resolve` 直接返回它，`open` 包在 `DbOpenError::Config` 里）：`EmptyUrl`、`BaseUrl`（base URL
接不了凭据，原因在 `source()` 里，不含 URL 本身）、`ZeroPoolSize`、`UnsupportedUrlScheme`、`BackendNotCompiled`、`TlsNotCompiled`。`CredentialedUrl` 的 `Debug` 会脱敏，但产品仍然不能
记录解析后含凭据的 URL 或把它放进 health detail。

使用 `aster_forge_runtime::AsterRuntime` component 模式的产品用 `aster_forge_runtime` 的 `db` feature 把数据库句柄注册成 runtime component（`aster_forge_runtime::DatabaseRuntimeComponent::new(handles, &[..])`，见 `aster_forge_runtime` 文档“数据库组件”）。生命周期适配器在 runtime 一侧，这样 L0 的 db 不依赖 runtime（RFC 0001，#180）。

还没迁移到 `AsterRuntime` 的应用仍然需要在自己的关闭流程里直接关闭句柄：

```rust
db_handles.close().await?;
```

`DbHandles::open_dedicated()`（#457）按 writer 的连接方式（同一 URL、TLS、会话设置和指标 recorder）再开一个只有一条连接的池，给可能卡在语句中途的工作用，卡住时占的是这条连接，不是产品池里的。只丢弃工作不会结束连接（池会一直等对端应答）：先关闭这个池，再丢弃工作。SQLite 和 `DbHandles::single` 返回 `None`，用 `writer()`。目前只有 `AuditWriter` 使用。

产品侧应把 `DbError` 映射到自己的启动错误或内部错误。不要吞掉 close 错误，至少要记录。`close()` 总是尝试关闭所有池：split SQLite 配置下即使 reader 关闭失败，writer 池也会被关闭（`close` 消费句柄，提前返回会让 writer 池泄漏且无法重试），返回的是首个失败。

## 健康检查

数据库 ping 就是 sea-orm 的 `db.ping().await.map_err(DbError::from)`（#611 删掉了只转发这一行的 `ping_database`）。注册成 readiness/diagnostics 健康检查的组件在 `aster_forge_runtime` 的 `db` feature 里（`DatabaseHealthComponent`）。

## 重试

模块：`retry`

Forge 只重试整个事务：`transaction::with_transaction_retrying` / `with_transaction_effects_retrying`（见「事务」一节）重放完整的
`begin -> callback -> commit`，并分类 commit 结果，结果未知时从不重放。不再有单语句重试的公开 API（#611 删掉了
`with_retry`、它的 `attempt_timeout` 和 `DbError::Timeout`）：事务里逐语句重跑会落在 autocommit 上，产生部分写入；
幂等的单语句由产品自己决定是否重试。启动时的连接在 crate 内部重试（`operation = "connect"`、`"connect_reader"`），
每次重试记 WARN：运维默认就要看到数据库还连不上；不再重试时记 DEBUG "database operation not retried"，带
`reason`（`budget_spent`/`not_retryable`）。事务重试每次失败记 DEBUG "retrying transaction" 或 "transaction not retried"，
`reason` 多一种 `commit_outcome_unknown`。

`RetryConfig` 是事务 runner 的重试预算：从 `RetryConfig::deadlock()`（3 次、5 ms 基础、50 ms 上限——锁竞争窗口很短，
快退避才有效）开始，按需覆盖字段 `max_retries`、`base_delay`、`max_delay`（都是 `Duration`），`within(deadline)`
给整个事务加期限。连接启动用的画像在 crate 内部。

延迟由 `aster_forge_utils::backoff` 的指数退避 + 50%–150% 乘性抖动 + 硬上限组成，
连接启动重试和事务重试共用同一计算：一起死锁的两个事务不会同拍重试。产品侧决定哪些调用允许重试，尤其要区分：

- 幂等读取可以重试。
- 事务内写入一般不要在外层盲目重试。
- 已经产生外部副作用的流程不能简单重放。

### 结构化数据库错误

`database_error_kind(&sea_orm::DbErr)` 用于从 SeaORM/SQLx 驱动错误提取
产品无关、适合基础设施决策的错误分类。目前支持：

- `Deadlock`：MySQL `1213`、PostgreSQL SQLSTATE `40P01`；
- `SerializationFailure`：PostgreSQL SQLSTATE `40001`；
- `LockTimeout`：MySQL `1205`、PostgreSQL SQLSTATE `55P03`、SQLite `BUSY`(5)/`LOCKED`(6)
  家族（按扩展结果码低字节匹配，覆盖 `BUSY_SNAPSHOT` 等扩展码）；
- `UniqueConstraint`：SQLx `ErrorKind::UniqueViolation`；
- `ForeignKeyConstraint`：SQLx `ErrorKind::ForeignKeyViolation`；
- `ConnectionLost`（#288）：连接断了。SQLx 的 I/O 错误按 `std::io::Error::kind()` 判断（`UnexpectedEof`、
  `ConnectionReset`、`ConnectionAborted`、`BrokenPipe`、`NotConnected`，不看消息文本），以及服务器结束会话：
  PostgreSQL SQLSTATE `57P01`（`admin_shutdown`，如 `pg_terminate_backend`）/`57P02`/`57P03`，MySQL `1053`
  （服务器关闭中）和 `4031`（超过 `wait_timeout` 被断开）。每个 MySQL 错误号都由 `tests/connection_lost.rs`
  （测试集 `connection-lost`）真实触发，没触发过的错误号不加；PostgreSQL 的 `57P01` 也在那里触发，`57P02`/`57P03`
  按 SQLSTATE 定义归类。
- `ReadOnly`（#457）：服务器拒绝写入，例如被故障切换降级的主库。PostgreSQL `25006`、MySQL `1290`
  （`read_only`/`super_read_only`）和 `1836`、SQLite `SQLITE_READONLY` 家族。什么都没写入；是否重试由调用方
  决定，`is_retryable()` 不重试。PostgreSQL 和 SQLite 上由 `tests/read_only.rs`（测试集 `read-only`）真实触发。
  池不会一直把连接留在这样的服务器上：见“连接与关闭”里取连接前的写入检查（#467，`tests/read_only_failover.rs`）。
- `QueryCancelled`：服务器取消了语句：取消请求（PostgreSQL `pg_cancel_backend`、MySQL `KILL QUERY`，
  `RetryConfig::within` 的期限就这样取消）或语句超时。PostgreSQL `57014` `query_canceled` 两者都是；MySQL
  `1317` `ER_QUERY_INTERRUPTED` 和 `3024` `ER_QUERY_TIMEOUT`（`max_execution_time`）。连接还在；不重试。

- `IntegrityConstraint`：其他完整性约束拒绝了操作，只看错误码。NOT NULL、CHECK、排斥约束，后端不按外键上报的外键
  （SQLite 用触发器代码执行 `ON DELETE RESTRICT`，报 `SQLITE_CONSTRAINT_TRIGGER` 1811 而不是 787），以及抛完整性
  错误的触发器。PostgreSQL：SQLSTATE 23 类；MySQL：驱动没认作唯一键或外键的 SQLSTATE 23 类（如 `1048`
  和触发器的 `SIGNAL SQLSTATE '23000'`，即 `1644`），`1052` `ER_NON_UNIQ_ERROR`（列名有歧义，SQL 写错了）除外，加上 SQLSTATE 为 `HY000` 的 `3819`
  `ER_CHECK_CONSTRAINT_VIOLATED` 和 `1364` `ER_NO_DEFAULT_FOR_FIELD`；SQLite：主结果码 19 `SQLITE_CONSTRAINT`
  的全部扩展码。驱动能认出的唯一键和外键仍是各自的类别，`is_integrity_constraint()` 对三者都返回 true。
  抛别的类的触发器不算：PostgreSQL 不带 `ERRCODE` 的 `RAISE EXCEPTION` 是 `P0001`，MySQL 常用的
  `SIGNAL SQLSTATE '45000'` 是 45 类。三个后端都由 `tests/integrity_constraint.rs`（测试集 `integrity-constraint`）真实触发。

表不存在（PostgreSQL `42P01`、MySQL `1146`）、磁盘满（`53100`）、`P0001` 的触发器拒绝等仍不分类。

分类读取驱动提供的错误号、SQLSTATE 或 SQLx 的跨后端 `ErrorKind`，不匹配本地化的错误文本。`DbErr::sql_err()`
只覆盖常见唯一键和外键约束；deadlock 等其他错误仍应通过 `RuntimeErr::SqlxError`
下钻到驱动错误。Forge 只提供分类，不会替产品决定是否重跑事务。

从 `sea_orm::DbErr` 构造 `DbError` 时统一走 `DbError::from`：得到 `DbError::Driver(DriverError)`，阶段是
`DriverStage::Operation`（`DbErr::Conn`、`DbErr::ConnectionAcquire` 是 `DriverStage::Connect`），分类自动带上。
store 自己从数据库的返回推断出的冲突（插入时键被占、随后读不到那一行）没有驱动错误，用
`DbError::Inferred { kind, what }`：`kind` 按驱动会给的分类填，`what` 是 store 写死的固定文本。


`is_row_decode_failure(&sea_orm::DbErr)`（#695）区分“语句执行了、连接正常，但返回行里的某个值读不进它的 Rust 类型”（SQLx `ColumnDecode`/`Decode`，SeaORM `Type`/`TryIntoErr`：SQLite 列里超过 `i32::MAX` 的 int、解析不了的时间文本、PostgreSQL 的 `infinity`）和语句、连接、锁、约束失败。逐行读取的 store 可以据此把这一行当作坏行跳过，而不是整次读取失败（`aster_forge_tasks` 的 claim、purge、`find`、`list` 这样用）。**只用于读**：带 `RETURNING` 的写入返回同样的错误时，写入已经生效，只是返回的行解码失败，不能当作没写处理或重试。
### 驱动错误不进文本（#305、#261）

驱动的错误文本会带出连接 URL（含凭据）、SQL 片段和约束拒绝的值（MySQL 的 duplicate entry）。`DbError`
因此不保存文本：驱动失败是 `DriverError`，它持有原始 `sea_orm::DbErr` 和从中读出的结构化信号：

- `stage()`：`Connect`（没拿到连接：连接或从池取连接失败，语句没执行）、`Begin`、`Operation`、`Commit`、`Rollback`、`Close`；
- `kind()`：`database_error_kind` 的分类；
- `code()`：`DriverCode::SqlState`（PostgreSQL）、`MySql(错误号)`、`Sqlite(扩展结果码)`、`Io(io::ErrorKind)`。

`Display` 和 `Debug` 只打印这些信号和 Forge 起的驱动错误类别名，例如
`database operation failed (database error, mysql error 1062, unique constraint)`；`source()` 是 `None`，
链渲染器打不出驱动文本。原始错误只能通过 `driver()` 取，文档写明 **永远不要记日志、不要返回给客户端**。
连接错误不再靠字符串替换脱敏：`connection.rs` 里替换 URL 和 userinfo 的代码已删除，驱动文本根本不进入
`Display`、`Debug` 和日志。

错误分两种（#611）：打开数据库（启动）失败是 `DbOpenError`，运行期失败是 `DbError`。产品按 `kind()` 分支：
新增变体由 Forge 在 `kind()` 里归类，只按 `kind()` 分支的产品不用改。按 R7（#307）两者都不是 `#[non_exhaustive]`，
新增变体仍是 breaking change，穷举变体的映射会被编译器要求更新。

| `DbError` 变体 | 含义 | `kind()` | `is_retryable()` |
| --- | --- | --- | --- |
| `Driver(DriverError)` | 驱动失败；`Display` 透传 `DriverError` | `Connect` 阶段（没拿到连接，语句没发出）是 `Unavailable`；`Operation` 阶段只有确知什么也没应用时才是 `RolledBack`（服务器自己返回的数据库错误，例如约束、死锁、`statement_timeout`、`KILL QUERY`，但不含结束会话的那几个码；sea-orm 报零行；sea-orm 在发送前拒绝），其余（IO、TLS、协议错误、驱动 worker 崩溃、`RETURNING` 写入后行解码失败、会话被结束、`DbErr::RecordNotFound` 回读失败）都是 `OutcomeUnknown`；`BEGIN`/`ROLLBACK`/已知没发出的 `COMMIT` 失败是 `RolledBack`；关池失败是 `OutcomeUnknown`（它对之前的工作不提供任何证据） | `Connect` 阶段，或分类为瞬时锁冲突时为真 |
| `CommitOutcomeUnknown(DriverError)` | commit 失败且无证据证明已回滚，可能已提交 | `OutcomeUnknown` | 否 |
| `PastDeadline { deadline, cut }` | 事务超过 `RetryConfig::within` 的截止时间 | `cut: DeadlineCut::Commit` 时 `OutcomeUnknown`，`DeadlineCut::Statement` 时 `RolledBack` | 否 |
| `Inferred { kind, what }` | store 推断出的冲突（例如 MySQL 上 `ensure_locked` 的占位行撞了别的唯一键） | `RolledBack` | `kind` 是瞬时锁冲突时为真 |

`DbErrorKind`：`Unavailable`（语句没到服务器：连接失败、取连接超时、池已关闭、取连接时的检查失败；总可以重跑）、
`RolledBack`（有证据表明没留下任何写入；`is_retryable()` 为真时可以重跑）、`OutcomeUnknown`（可能已经生效：`COMMIT` 结果未知，
或语句失败时没有服务器的回答，autocommit 写入可能已应用；先读回再决定，不要直接重放）。事务内断线也报 `OutcomeUnknown`，
虽然服务器会中止未提交的事务：错误转换成 `DbError` 的地方不知道当时是否在事务里，代价只是一次读回，不会重复写入。sea-orm 把取连接的每种失败都映射成
`DbErr::Conn` / `DbErr::ConnectionAcquire`（`sqlx_conn_acquire_err`），`DriverError::new` 记为 `Connect` 阶段，这是能确定
"没发出"的唯一信号；语句执行中的 IO 错误不区分发送前后，所以按安全的一边归为 `OutcomeUnknown`。`kind() == OutcomeUnknown` 取代了原来的
`commit_outcome_is_unknown()`。

`sea_orm::DbErr::RecordNotFound`（`require_one` 找不到行，或 insert/update 后回读不到行，#979）在 `database_error_kind` 里单独分类为 `DatabaseErrorKind::NotFound`（`as_str()` 是 `not_found`）：`DbError::kind()` 保持 `OutcomeUnknown`（同一种错误可能出现在 insert/update 已写入、随后回读不到行时，不能宣称回滚；知道自己没写入的调用方可以自行按回滚处理）、`is_retryable()` 为假，驱动文本不进 `Display`/`Debug`。产品按它映射 404，不再自己截获 `sea_orm::DbErr`。

| `DbOpenError` 变体 | 含义 | `kind()` |
| --- | --- | --- |
| `Config(DbConfigProblem)` | 连接前拒绝的配置：`EmptyUrl`、`BaseUrl`、`ZeroPoolSize`、`UnsupportedUrlScheme { scheme }`、`BackendNotCompiled { backend, feature }`、`TlsNotCompiled` | `Misconfigured` |
| `Connect(DriverError)` | 重试用完仍连不上（服务器不可达、拒绝凭据），或会话设置（SQLite PRAGMA、MySQL 读 `VERSION()`）失败；`attach_reader` 连不上 reader 也是它（这时 writer 已关闭）。驱动拒绝 URL 里的选项（sqlx 的 `Error::Configuration`，例如未知的 SQLite 选项、无效的 `sslmode`）也是这个变体，但不重试，`kind()` 是 `Misconfigured` | `Unreachable`；驱动拒绝配置时 `Misconfigured` |
| `Server(ServerProblem)` | `open` 连上后（或 `check_server`）拒绝的 MySQL 服务器（#536）：`TooOld`、`Unsupported`、`VersionUnreadable`、`StatementBinlog` | `UnsupportedServer` |

启动错误都不重试（连接重试在 `open` 内部已经做完），所以 `DbOpenError` 没有 `is_retryable()`。
`DatabaseConfig::validate`、`DatabaseConfigInput::validate` 和 `resolve` 直接返回 `DbConfigProblem`，
`DbOpenError: From<DbConfigProblem>`，所以 `?` 两边都能用。

所有重试层的可重试判断都从 `database_error_kind` 派生，任何一层都不读取错误消息文本：

- 连接获取失败（`ConnectionAcquire`/`Conn`）始终可重试——语句还没执行，重放不会重复。`DriverError::new`
  把 `DbErr::Conn` 和 `DbErr::ConnectionAcquire` 一律记为 `DriverStage::Connect`（`is_retryable()` 为真），
  不论发生在连接、`transaction::begin_write` 还是 `rollback`。
- `ConnectionLost` 不可重试（不在 `is_transient_locking()` 里，`DbError::is_retryable()` 也不算）：连接断在
  语句中途时，语句可能已经执行，重放 autocommit 的非幂等写入会写两次。写入幂等的调用方自己决定
  重试，例如 `aster_forge_audit` 的 `AuditWriter`（每条记录带幂等键）在批次中途断线时保留整批、退避重写。`COMMIT` 已经发出
  后连接断开，两种后端都是结果未知：`CommitOutcomeUnknown`，其 `DriverError::kind()` 为 `ConnectionLost`（MySQL 上实测），
  服务器可能已经提交，调用方不能按已回滚处理。只有一种情况是已知失败：PostgreSQL 上 `transaction::commit`
  发出 `COMMIT` 前先探测事务是否已中止，会话在此之前已被结束时探测就失败，`COMMIT` 没有发出，返回
  `Driver`，阶段为 `Commit`、分类为 `ConnectionLost`（`pg_terminate_backend` 后实测）。
- 语句执行失败只在分类为 `Deadlock`/`SerializationFailure`/`LockTimeout` 时可重试
  （`DatabaseErrorKind::is_transient_locking()`）。
- 未分类错误不可重试：没有驱动证据证明操作以可安全重放的方式失败，应立刻让调用方看到
  失败。`DbError::is_retryable()` 遵循同一规则；连接启动路径把连接失败记为
  `DriverStage::Connect`，PRAGMA 等设置步骤按语句失败分类，
  因此启动重试只覆盖连接失败和 SQLite 瞬时锁竞争。

```rust
use aster_forge_db::{DatabaseErrorKind, database_error_kind};

if database_error_kind(&db_error) == Some(DatabaseErrorKind::Deadlock) {
    // 只有确认回调没有外部副作用时，产品侧才应开启有界事务重试。
}
```

## 排序、搜索

模块：

- `sort`
- `search_query`

典型用途：

- 按列和 id tie-breaker 排序。
- 生成 SQL LIKE 转义条件。
- 生成 SQLite FTS 或 MySQL boolean mode 查询。

LIKE 转义语义（三端一致）：`escape_like_query` 先转义 `\` 自身、再转义 `%` 和 `_`
（顺序不能换，否则已转义的 `\%` 会被二次转义成活通配符）；转义符约定为 `\`。MySQL 和
PostgreSQL 默认转义符就是 `\`，SQLite 没有默认转义符，所以自建条件必须显式配
`ESCAPE '\'` 子句（`search_query::lower_like_condition` 已通过
`LikeExpr::escape('\\')` 声明，三端渲染结果有测试锁定）。sea-query 只提供 ESCAPE
子句声明，不提供 pattern 内容转义，内容转义由 Forge 这一层负责。

产品侧仍然负责字段白名单和索引设计。

排序方向就是 `aster_forge_api::SortOrder`（#611 起 `aster_forge_db::sort` 不再重导出它，直接从 api crate 引入）。API 查询参数和 repository
排序必须复用同一个方向类型，不要在产品仓库或 DB crate 里再定义一套等价 enum，也不需要
编写 `API SortOrder -> DB SortOrder` 转换 facade：

```rust
use aster_forge_api::SortOrder;
use aster_forge_db::sort::order_by_column_with_id;

let query = order_by_column_with_id(query, UserColumn::CreatedAt, order, UserColumn::Id);
```

可空排序列用 `order_by_column_with_nulls(query, column, order, NullPlacement::First | Last, id_column)`：显式指定 NULL 在结果两端的位置（与方向无关），三个后端渲染一致（PostgreSQL / SQLite 生成 `NULLS FIRST/LAST`，MySQL 生成 `IS NULL` 项）。keyset 续页用配套谓词：`after_id(id_column, id, order)`（纯 id 顺序）、`after_value(column, id_column, value, id, order)`（非空列）、`after_optional_value(column, id_column, Option<value>, id, order, nulls)`（可空列，`nulls` 必须与排序用的一致）。谓词生成 `(value 越过 v) OR (value = v AND id 同向越过)` 的条件，升序的越过是 `>`、降序是 `<`；可空列的 `None` 游标继续落在 NULL 组内（`NullPlacement::First` 时随后是全部非空行），`Some(v)` 游标按放置位置决定是否把 NULL 行算作之后。`tests/keyset.rs` 在 PostgreSQL 和 MySQL、`sort` 模块的单测在 SQLite 上覆盖两种放置、两个方向和并列值。


## 绑定参数上限

一条语句能绑定的值有上限，超过时整条语句在执行前失败：SQLite 32,766（3.32.0 起 `SQLITE_MAX_VARIABLE_NUMBER` 的默认值，构建可能调高，Forge 不依赖），PostgreSQL 65,535（扩展查询协议的 16 位参数个数），MySQL 65,535（prepared statement 的占位符上限）。`aster_forge_db::bind_limit::max_bind_parameters(backend)` 返回它，`items_per_statement(backend, parameters_per_item)` 给出每项绑定 `parameters_per_item` 个值时一条语句能放几项（至少一项）。批量多行 `INSERT` 或从不定长批次构造的 `IN (..)` 按它分块；Forge 内批量写入的 store（目前是 `aster_forge_audit` 的 `create_many`）都用这一个 helper，不要另写上限。`tests/bind_limit.rs` 在三个后端上验证恰好上限能执行、多一个值被拒绝。

```rust
use std::num::NonZeroUsize;

let columns = NonZeroUsize::new(12).expect("non-zero");
let rows = aster_forge_db::bind_limit::items_per_statement(db.get_database_backend(), columns);
for chunk in models.chunks(rows.get()) {
    // 一条多行 INSERT
}
```

## 事务

模块：`transaction`

事务 helper 用来统一 SeaORM transaction 调用形式。Forge 负责事务机械行为，包括 begin、commit、rollback、rollback 失败日志和未显式结束事务的 guard 记录；业务规则仍然留在 repository/service 层。

手动事务边界直接返回 `DbError`：

```rust
let txn = aster_forge_db::transaction::begin_write(db).await?;
repository::write(&txn, input).await?;
aster_forge_db::transaction::commit(txn).await?;
```

产品仓库通过 `From<DbError>` 在 service/repository 返回边界转换错误；不要为了保留旧 import
路径再包装一套同名 transaction facade。调用点可以直接 import Forge 模块：

```rust
use aster_forge_db::transaction;
```

怎么选（#611 D6，`transaction` 模块文档里有六个入口的完整对照表）：

- **写事务默认用 `with_transaction_retrying(db, &RetryConfig::deadlock(), ..)`**（事务外还有工作时用
  `with_transaction_effects_retrying`）：PostgreSQL 和 MySQL 上任何写事务都可能被选为死锁牺牲者，它们在确知回滚后重跑整个事务。
- `with_transaction` / `with_transaction_effects` 只用于不能跑两次的工作（提交前就向数据库外发了东西，或第一次就消耗了输入）
  和只读工作；死锁直接作为错误返回。
- 多条查询必须一致的只读响应用 `with_read_snapshot`；事务要跨越一个回调时才用 `begin_write` + `commit` / `rollback`。

`with_transaction` 允许回调返回产品错误类型 `E`，并只把 Forge 自己创建的事务边界错误映射成 `E`。下面的例子只示意错误映射；
普通写入照上面的规则用 retry 形式：

```rust
impl From<aster_forge_db::DbError> for AsterError {
    fn from(value: aster_forge_db::DbError) -> Self {
        AsterError::internal(value)
    }
}

use aster_forge_db::transaction;

let user = transaction::with_transaction(
    db,
    async |txn| -> Result<User, AsterError> {
        let user = user_repo::create(txn, input).await?;
        audit_repo::record_user_create(txn, user.id).await?;
        Ok(user)
    },
)
.await?;
```

SQLite 上 `begin_write`、`with_transaction`、`with_transaction_retrying`、`with_transaction_effects` 都以 `BEGIN IMMEDIATE` 开启
事务：写事务在 BEGIN 时就拿到数据库写锁，一直持有到事务结束。

- 不会出现「先读、后写」时写锁升级失败。deferred 事务先读再写，若期间另一个连接（同一文件上的另一个写池或另一个
  进程）提交了写入，升级会直接失败为 `SQLITE_BUSY_SNAPSHOT`，不走 busy 等待，整个事务作废。现在第二个写者在自己的
  BEGIN 处等待（最长为连接的 busy timeout，Forge 设为 15 秒），超时以 `DatabaseErrorKind::LockTimeout` 失败；
  事务里读到的就是写入所基于的状态。
- 代价：只读的 `with_transaction` 也占着写锁直到结束。纯读取放进 `with_read_snapshot`（不取写锁）。在 SQLite 的
  只读 reader 句柄上开写事务会在 BEGIN 处失败，回调不会运行。
- 同一进程内 Forge 的 SQLite 写池只有一个连接，写者本来就在拿连接时排队；行为变化体现在多个写池或多进程共享
  一个数据库文件时。
- PostgreSQL/MySQL 忽略这个选项，行为不变。在已有事务上调用时仍是 savepoint，模式只作用于顶层 BEGIN。

PostgreSQL 和 MySQL 上这些写事务都以 `READ COMMITTED` 开启（#799），由 Forge 显式设置，不依赖服务器、角色或数据库的
默认值（MySQL 的默认是 `REPEATABLE READ`；PostgreSQL 的角色或数据库设了 `default_transaction_isolation = 'repeatable read'`
也不再影响）：每条语句（包括普通 `SELECT`）都读最新已提交的行，不再从事务第一次普通读固定下来的快照里读。于是锁之后的读一定能看到
上一个持锁者提交的内容，不管这个事务之前读过什么（`KeyOrdered` 的读主键就依赖这一点：在 `REPEATABLE READ` 下，
先做过一次普通读的事务会漏掉等锁期间别人提交的行）。

- 产品在 Forge 开的事务里跑的 SQL 也是这个级别。每个写事务多一条语句、多一次往返（MySQL 在 `BEGIN` 之前发
  `SET TRANSACTION`，PostgreSQL 在之后）。SQLite 没有对应的级别，不发；savepoint 沿用外层事务的级别（MySQL 不允许在事务
  中途 `SET TRANSACTION`）。没有切回 `REPEATABLE READ` 的开关。
- `READ COMMITTED` 下 MySQL 的搜索和索引扫描不加间隙锁（只有外键和唯一键检查还会加），没匹配上的行在判断后就放锁。
  只有 `name_key` 的 `fill` 靠间隙锁在 MySQL 上挡住插入；`fill` 本来就要求产品停机，现在只靠停机。
- MySQL 部署要求：开着二进制日志（`log_bin`）时，`binlog_format=STATEMENT` 下 `READ COMMITTED` 事务里的写会被服务器拒绝，
  所以打开数据库时就拒绝这样的服务器（`ServerProblem::StatementBinlog`；版本那条语句通过之后再用第二条语句读，TiDB
  没有 `@@log_bin`，放在一起会让 TiDB 只报查询失败）。`ROW`（5.7.7 起的默认值）和 `MIXED`（会自动
  改用行格式）都可以；没开二进制日志时没有这个要求。
- 只读快照（`with_read_snapshot`）不变：仍以 `REPEATABLE READ READ ONLY` 开启。迁移期直接 `begin()` 的两处一次性
  旧表导入（`aster_forge_db_migration` 的 legacy 导入、`aster_forge_tasks` 的 legacy 任务导入）和 SQLite、PostgreSQL 上
  包住迁移的那个事务不经 `begin_write`，按服务器默认级别运行：它们在迁移锁下，产品停机，没有并发的写者。迁移里
  经 `with_transaction` 开的事务和别处一样。

在连接上开始事务是取消安全的：`begin_write`、`with_read_snapshot` 或任何事务边界的 future 在开始事务时被丢弃，这个事务会回滚。
savepoint 属于外层事务：内层 begin 失败时，把错误从外层回调返回；要取消就取消整个外层边界，不要只取消内层 begin。
两个 retry 形式只在连接上运行，因为能重跑的只有整个外层事务。
里面要开事务的泛型函数写 `C: ConnectionTrait + BeginTransaction`（`DatabaseConnection`、`DatabaseTransaction`、migration 的
`DatabaseExecutor` 都实现了它）。

错误边界规则：

- begin、commit、rollback 失败是 Forge DB 边界错误，来源类型是 `DbError`。
- `with_transaction` 的回调错误是产品或子系统错误，会原样返回，不会包装成 `DbError`。
- `with_transaction` 的错误类型需要满足 `E: From<DbError>`，这样 commit/begin 失败可以进入产品错误边界；诊断只记录阶段与分类，回调原始错误不进入日志。
- 回调失败后 rollback 如果也失败，函数仍然返回原始回调错误，同时记录 rollback 失败日志；不要用 rollback 失败覆盖业务失败。
- `with_transaction` 不会自动重跑回调。需要重试时用 `with_transaction_retrying` / `with_transaction_effects_retrying`（写事务的默认），
  它们只对 `should_retry` 选中、且确知已回滚的错误重跑；已经执行外部对象存储、邮件、
  HTTP 或消息副作用的步骤必须放在事务重试边界之外（或交给 `with_transaction_effects_retrying` 的 effects）。

需要把完整事务边界纳入有限重试时，使用 `with_transaction_retrying`。它重新执行的是完整的
`begin -> callback -> commit`，回调失败后会先 rollback；产品通过 `should_retry` 明确选择
可重试的错误分类：

```rust
use aster_forge_db::retry::RetryConfig;
let config = RetryConfig::deadlock();
use aster_forge_db::{DatabaseErrorKind, DbError};
let file = transaction::with_transaction_retrying(
    db,
    &config,
    |Attempt { txn, .. }| Box::pin(async move { file_repo::create(txn, input).await }),
    |error: &DbError| {
        error.database_error_kind() == Some(DatabaseErrorKind::Deadlock)
    },
)
.await?;
```

未能确认事务已经回滚的 commit 错误会转换成 `DbError::CommitOutcomeUnknown`，表示服务端
可能已经提交；即使产品的 `should_retry` 接受该分类，Forge 也不会重放结果不确定的事务。
产品侧不应在这种错误上删除外部对象或无条件重放副作用。已确认回滚且被产品选为可重试
的 commit 错误在重试耗尽后仍以其原始分类返回，例如 MySQL `1213` 表示事务已回滚，不会
被误标为结果不确定。Forge 只提供事务机械层和错误分类，具体后端、重试种类、清理策略仍
由产品决定。

**事务期限**：`RetryConfig::deadlock().within(deadline)` 给整个事务（含重试）一个期限，`with_transaction_retrying`
和 `with_transaction_effects_retrying` 都认。期限一到，运行器用池外新开的一个连接（同样的连接参数，池里的连接全在等锁时也能取消）取消服务器上正在执行的语句（PostgreSQL
`pg_cancel_backend`、MySQL `KILL QUERY`；取消自己用户的会话不需要额外权限），事务失败并回滚，锁立刻释放，
返回 `DbError::PastDeadline` 且不再重试；期限之后这次尝试一律不提交，即使回调吞掉了被取消语句的错误或在库外等待后返回 `Ok`，也回滚；只是在客户端丢弃 future 不会取消服务器上的语句，锁会一直留到它
自己结束。每个带期限的事务在 BEGIN 后多一次往返，读会话号（`pg_backend_pid()`、`CONNECTION_ID()`）；取消时
运行器还持有这个连接，所以取消不会落到已经还回池里的连接。取消（含建连接）和之后的回滚共用 5 秒宽限，取消没送到时在客户端
丢弃兜底，这不会释放服务器上的锁，要等语句自己结束（改写 `KILL` 的连接代理如 ProxySQL 会落到这里；PgBouncer 会转发取消）。期限落在 COMMIT 上时 `cut` 是 `DeadlineCut::Commit`，结果未知。SQLite 没有取消：期限一到就丢弃，
正在执行的语句在连接的 busy timeout 内结束；等写锁的 SQLite 事务不持有别人在等的锁。

每次取消都要新开一个连接，所以服务器要留余量：在所有进程连接池上限之和之上，再留出同时可能被截断的带期限事务那么多的连接名额。没有余量时取消拿不到名额（WARN 写明 no free server connection slot，PostgreSQL `53300`、MySQL `1040`），退回到客户端丢弃，锁要等语句自己结束才释放。

所有提交入口（`commit`、`with_transaction`、`with_transaction_retrying`、`with_transaction_effects`）对提交
失败使用同一分类：只有错误能证明事务没有提交时返回带分类的普通数据库错误，其余一律返回
`DbError::CommitOutcomeUnknown`。能证明的情况按后端（#575）：

| COMMIT 失败的分类 | PostgreSQL | SQLite | MySQL |
| --- | --- | --- | --- |
| 死锁、序列化失败 | 已回滚 | 已回滚 | 已回滚 |
| 完整性约束（deferred 外键、deferred 唯一约束，`is_integrity_constraint()`） | 已回滚：COMMIT 失败时服务端回滚 | 已回滚：事务仍开着（只有 deferred 外键会在 COMMIT 失败），失败事务被丢弃时在这条连接的下一条语句之前排上 ROLLBACK | 结果未知：MySQL 没有 deferred 约束，COMMIT 不会这样失败；真遇到也没有证据 |
| 连接断开等其他错误 | 结果未知 | 结果未知 | 结果未知 |

### 事务内的参数：`InTransaction`

模块：`transaction`（`InTransaction`、`TransactionRef`）

所有在调用方事务里执行的方法（各领域 store 的 `_in` 变体，例如 `AuditLogStore::create_in`、
`MailOutboxStore::create_in`，以及 `aster_forge_runtime::RuntimeLeaseDbStore::check_fence_in`）都用同一种参数：`txn: &impl InTransaction`。

```rust
use aster_forge_db::transaction::InTransaction;

pub async fn create_in(&self, txn: &impl InTransaction, request: Request) -> Result<Entry> {
    create_row(txn, request).await
}
```

- `_in` 的意义是「和调用方的写入一起提交或回滚」，有的还要在事务里锁行（`FOR UPDATE`）。传连接池时每条语句
  各自提交，行锁随语句结束，两者都不成立。`ConnectionTrait` 接受连接池，表达不了这一点；`&DatabaseTransaction`
  能表达，却排除了「借出但不交出控制权」的事务。
- `InTransaction` 是 sealed trait，只为 `sea_orm::DatabaseTransaction`（事务或其中的 savepoint）和
  `TransactionRef` 实现。连接池、`DatabaseConnection` 和产品自定义的连接类型都不实现，传入编译失败（有
  compile-fail 文档测试）。
- `TransactionRef<'t>` 借用一个 `DatabaseTransaction`，只能执行语句和查询：实现 `ConnectionTrait` 和
  `InTransaction`，不实现 `TransactionTrait`/`TransactionSession`，所以开不了 savepoint，也不能 commit 或
  rollback，拿不到里面的原始事务。`TransactionRef::new(&txn)` 只会收窄能力。`aster_forge_auth` 的
  `AuthTxn::transaction()` 按值借出的就是它，所以 `AuthConnection` 的事务里也能调用其他领域的 `_in` 方法，
  让审计行或待发邮件和 auth 写入一起提交。它是 `Copy`（#404）：拷贝借出的是同一个事务、同样的生命周期 `'t`，
  所以先 `let txn = auth.transaction();`，经 `&txn` 拿到的锁见证借用的是这个局部拷贝，而不是 `AuthTxn`，
  `AccountStore` 的锁 / `advance` 按值推进阶段后见证仍然可用。
- `ConnectionTrait` 的实现是能力本身，不是转发 API：SeaORM 的查询都接受 `&impl ConnectionTrait`。每个方法
  原样返回内部事务的 future，不再装箱一层。
- 读快照不是 `InTransaction`（#622）：`with_read_snapshot` 的回调拿到 `&ReadSnapshot`，只实现 `ConnectionTrait`，
  所以 `_in` 方法、加锁读取、`ensure_locked`、savepoint 和嵌套边界都不接受它。SQLite 上快照以 `DEFERRED` 开始、
  不持有写锁，PostgreSQL/MySQL 上是 `READ ONLY`，在里面加锁要么什么也保护不了、要么报错。写入放在写事务里。
- 传参：自己持有的事务传 `&txn`；`with_transaction` / `with_transaction_effects` 回调里的 `txn` 已经是 `&DatabaseTransaction`，
  直接传 `txn`；`AuthConnection` 的事务里先 `let txn = auth.transaction();` 再传 `&txn`。回调里写 `&txn` 是 `&&DatabaseTransaction`，
  旧的具体参数类型靠解引用强制转换接受它，泛型参数不会（引用本身不是 `ConnectionTrait`，孤儿规则也不允许补上）。
- 新增 `_in` 方法用 `txn: &impl InTransaction`，不要用 `&DatabaseTransaction` 或泛型 `C: ConnectionTrait`。

### 提交副作用

模块：`transaction`（`with_transaction_effects`、`TransactionEffects`、`TransactionOutcome`）

缓存失效、reload 广播、外部对象删除这类数据库之外的副作用，不要写在 `with_transaction(..).await?`
之后：提交结果未知时 `?` 会直接返回，失效被跳过，而事务可能已经提交。改为在事务里登记，由
Forge 按真实结局执行：

```rust
struct Effects { cache: Cache, storage: Storage, hashes: Vec<String>, blobs: Vec<i64> }

impl transaction::TransactionEffects for Effects {
    async fn finish(self, outcome: transaction::TransactionOutcome) {
        if outcome.may_have_committed() {
            // 幂等的后续动作：提交成功或结果未知都执行
            for hash in &self.hashes { self.cache.invalidate(hash).await; }
        }
        if outcome.is_committed() {
            // 不可逆的后续动作：只在确认提交后执行，其余交给持久化清理路径
            for blob in &self.blobs { self.storage.release(*blob).await; }
        }
    }
}

let deleted = transaction::with_transaction_effects(db, Effects::new(state), async |txn, effects| {
    asset_repo::delete_on(txn, effects, id).await
})
.await?;
```

规则：

- `finish` 对每次跑完的 `with_transaction_effects` 恰好执行一次，参数是 `Committed`、`CommitOutcomeUnknown`
  或 `RolledBack`。begin 失败、回调失败、已确认回滚的提交失败都是 `RolledBack`。
- 收集器在事务闭包外部，回调在失败语句之前登记的副作用，仍会按真实结局执行。
- 参与更大操作的代码接受 `(&txn, &mut effects)`，组合进调用方的事务，不自己开事务。
- 第一个参数是 `TransactionSource`（#477），它决定回调拿到什么：连接给 `&DatabaseTransaction`，`aster_forge_auth::AuthConnection` 给锁序见证 `AuthTxn`。`with_transaction` 和两个 retry 形式同样如此。对连接泛型、里面调用 `with_transaction` 的函数写 `C: ConnectionTrait + BeginTransaction`。
- `with_transaction_effects`、`with_transaction_retrying`、`with_transaction_effects_retrying` 只接受连接是 `RootConnection`（即 `DatabaseConnection`）的 `TransactionSource`：`DatabaseConnection` 或 `AuthConnection`；`with_read_snapshot` 只接受 `RootConnection`。传入已有事务会编译失败：在事务上 begin 只是 savepoint，内层「提交」不持久，读也会看到外层未提交的写入。
- `finish` 不能失败；问题写日志或持久化重试记录，因为事务结局已经确定。
- 事务进行中丢弃 future，提交结果未知，`finish` 不会执行；在 `finish` 期间丢弃，剩余副作用中止。这两种情况分别记录日志（见下文事务诊断），都不会自动补做。必须最终完成的副作用要有独立的持久化重试或对账路径。
- 回调里的数据库错误要向上传播，不要吞掉：PostgreSQL 的事务在语句失败后已中止，Forge 会在 COMMIT 前探测到并
  按已回滚报告；MySQL 死锁回滚整个事务后再 COMMIT 无法被探测，会被误认成提交成功。
- `with_transaction_effects` 从不重试事务。错误语义与 `with_transaction` 相同，结果未知时先执行
  `finish(CommitOutcomeUnknown)` 再返回 `DbError::CommitOutcomeUnknown`。

需要有限重试时用 `with_transaction_effects_retrying(db, &config, make_effects, operation, should_retry)`。每次尝试都由
`make_effects` 新建收集器，并按**该次尝试**的结局 `finish` 一次：被回滚的尝试拿到 `RolledBack`，登记的
副作用不会混进最终提交的那一次。重试规则与 `with_transaction_retrying` 相同：只在已确认回滚、预算未用完且
`should_retry` 接受时重跑；结果未知从不重放。

回调有两种形状（#483）。只跑一次的 `with_transaction`、`with_transaction_effects` 收 async 闭包，最好读。重试的回调会跑多次，
要把用到的状态借给每次尝试，而这样的 async 闭包不是 `Send`，放进 `tokio::spawn` 或 axum handler 编不过。所以两个
retry 形式都收 `|Attempt { txn, effects, .. }| Box::pin(async move { .. })`：future 可以直接借用调用方的状态，不用为
每次尝试 clone；不是 `Copy` 的值先绑定成引用（`let store = &store;`）。

测试「提交结果未知」时，开启 `test-support` feature，在事务回调里调用
`testing::commit_failure::fail_commit(txn)`：它在事务里建一张临时表和一个 deferred 约束触发器，COMMIT 时触发器
执行 `pg_terminate_backend(pg_backend_pid())` 结束自己的会话。客户端看到连接在 COMMIT 中途断开，这正是结果未知的
那种失败，Forge 报告 `CommitOutcomeUnknown`（`kind()` 为 `ConnectionLost`），副作用收到同样的结局。会话在提交记录之前
结束，实际没有提交，所以测试应断言报告的结局和副作用，而不是断言写入已持久化；连接池会换一个新连接。**只支持
PostgreSQL**（#575，#987）：它是一个 PostgreSQL-only 的测试接缝。COMMIT 时失败的约束在 PostgreSQL 和 SQLite 上都是已确认回滚，
SQLite 和 MySQL 也没法从事务内部丢掉一次 COMMIT，所以「结果未知」的测试跑在 PostgreSQL 容器上；SQLite、MySQL 上
`fail_commit` 直接返回 `BackendNotSupported`。测试要覆盖多个结局时，用 `testing::commit_failure::fail_commit_supported(backend)`
判断当前后端能否注入，不要把 `backend == Postgres` 写进产品测试：

```toml
[dev-dependencies]
aster_forge_db = { workspace = true, features = ["test-support"] }
```

```rust
// 只在能注入未知提交结果的后端跑这个结局；其他后端跑各自支持的结局。
if testing::commit_failure::fail_commit_supported(db.get_database_backend()) {
    let error = transaction::with_transaction_effects(db, effects, async |txn, effects| {
        asset_repo::delete_on(txn, effects, id).await?;
        testing::commit_failure::fail_commit(txn).await.map_err(AppError::from)
    })
    .await
    .unwrap_err();
    // 断言：缓存已失效（may_have_committed），对象未删除（!is_committed）
}
```

### 交错测试（pause points）

模块：`testing::interleave`（`Scenario`、`PausePoint`、`Paused`、`ScenarioTask`），宏：`pause_point!`

竞态缺陷（读后写覆盖新快照、并发 claim、延迟递减复活旧代数）都依赖「A 停在两步之间、B 跑完」这一种交错。
不要用 sleep 碰运气：在生产代码里给这一步起名，测试里把交错固定下来。

```rust
async fn refresh(db: DatabaseConnection, snapshot: Arc<PolicySnapshot>, user: i64) -> Result<(), DbError> {
    let group = read_group(&db, user).await?;
    aster_forge_db::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}
```

- **零成本**：不开 `test-support` 时宏只展开为编译期的点名类型检查（一个匿名 `const`，块的值为 `()`），release
  构建里没有任何代码、符号或依赖，`pause_point!(42)` 在任何构建里都编译失败；开启后只多一次
  task-local 查询。产品照 `fail_commit` 的方式只在 `[dev-dependencies]` 里开 feature，`cargo build --release`
  不会带上它；误开在普通依赖里时 release 构建直接失败（见[测试专用 feature 与 release 构建](#测试专用-feature-与-release-构建)）。名字必须是字符串字面量；宏只能写在 async 函数或 async 块里（开启后的展开会 `.await`）。
- **作用域**：没有全局注册表。`Scenario::spawn`（以及非 `Send` future 用的 `Scenario::spawn_local`）在 Tokio
  task-local 上下文里运行 future，暂停点通过这个上下文
  找到所属场景。不属于任何场景的任务、或场景没有 arm 的点，都直接返回，所以并行运行的测试即使用同名暂停点
  也互不影响。上下文跟随 future（嵌套调用、`join!`、`select!` 都算），但**不会**跨越 `tokio::spawn`、
  `spawn_local`、`spawn_blocking` 或线程：被测操作自己 spawn 的子任务里的暂停点是 no-op，需要暂停时由测试通过场景 spawn
  这段操作。
- **非 `Send` 的 future**：`spawn` 要求 `Send + 'static`；持有 `!Send` 值跨过暂停点的操作（典型是 actix-web
  handler 持有 `HttpRequest`，或 `test::init_service` 得到的 app）用 `spawn_local`，只要求 `'static`。两者共用同一套
  登记、暂停、取消和超时逻辑，返回的 `ScenarioTask` 行为相同，唯一差别是 `spawn_local` 把任务放到当前线程的
  `LocalSet` 上：`#[actix_web::test]` / `#[actix_rt::test]` 的测试体本来就跑在 actix-rt 的 `LocalSet` 里，直接调用即可；
  `#[tokio::test]` 要把测试体包进 `LocalSet::new().run_until(async { ... })`。不在 `LocalSet` 里调用会像
  `tokio::task::spawn_local` 一样 panic，场景里不留下任务。本地任务只在它的 `LocalSet`
  运行时前进，所以 `reached()` / `join()` 要在 `LocalSet` 里 await；`LocalSet` 被 drop 时未完成的任务随之 drop，
  `join()` 返回 `TaskCancelled`。

  ```rust
  #[actix_web::test]
  async fn link_waits_after_locking_the_flow() -> Result<(), InterleaveError> {
      let app = test::init_service(/* ... */).await;
      let scenario = Scenario::new();
      let locked = scenario.arm("link.flow_locked")?; // 产品服务里的暂停点
      let link = scenario.spawn_local("link", async move {
          test::call_service(&app, link_request()).await // 持有 HttpRequest，非 Send
      });
      let paused = locked.reached().await?;
      clock.advance(TimeDelta::minutes(10)); // 流程在等待中过期
      paused.release();
      assert_eq!(link.join().await?.status(), 400);
      Ok(())
  }
  ```
- **超时**：测试侧的等待（`reached()`、`join()`）受场景超时约束（默认 `DEFAULT_TIMEOUT` = 10 秒，
  `with_timeout` 可改），需要 Tokio 时间驱动（`#[tokio::test]` 默认开启）。`reached()` 超时返回 `NotReached`；
  `join()` 超时返回 `TaskTimeout`：先 abort 任务，再最多等一个超时窗口让 future 被 drop，`future: AbortedFuture::{Dropped, NotDropped}`
  说明是否已 drop，`spawned`（`TaskSpawn::Runtime` / `TaskSpawn::Local`）说明任务怎么 spawn 的。只有 `AbortedFuture::Dropped`
  时任务持有的资源才已释放；`LocalSet` 没在运行时（例如把本地任务带出 `run_until` 再 `join`）本地任务同样无法被
  drop，错误文本会点明；在一次 poll 里阻塞、不让出的任务无法被 drop，报告
  `NotDropped`。两者都写明
  点名或任务名，并列出此刻停在哪些点上的任务。停住的任务本身没有超时，它一直等测试放行。
  没有仍在运行的场景任务时 `reached()` 立即返回 `Unreachable`，不等超时。
- **释放与生命周期**：`reached()` 按到达顺序认领下一次暂停，返回的 `Paused` 在 `release()` 或被 drop 时放行。
  `pass(n)` 让接下来 n 次命中直接通过（先放行已停住但未认领的命中），可以在命中发生之前调用。
  `disarm()` 或 drop `PausePoint` 后，新命中直接通过、未认领的命中被放行，已认领的仍等它的 `Paused`；
  之后可以重新 `arm`，命中编号从 1 开始。drop `ScenarioTask` 会 abort 任务，不会留下停住的任务。
- **失败**：`abort()` 或 drop `ScenarioTask` 立即把任务标为已取消，它的命中不再被 `reached()` 认领（Tokio 要到
  下一次 poll 才真正 drop future）；`join()` 返回 `TaskCancelled`。panic 的任务返回 `TaskPanicked { task }`
  （panic 消息和位置已由 panic hook 打印到测试输出，错误不复制 payload），其他停住的任务继续等待测试放行，不会死锁。`reached()` 只说明「没有任务还能到达」（`Unreachable`），
  要区分正常结束、取消和 panic，检查 `join()` 的结果。错误都是结构化变体，不要按消息文本判断。
- **`select!`**：暂停只挡住到达暂停点的那个 future。暂停点在 `select!` 的某个分支里、而另一个分支先完成时，
  该分支被 drop，任务继续执行，即使测试还持有 `Paused`。要求任务在放行前不能前进时，把暂停点放在操作的顺序路径上。

#### 示例：读后写覆盖快照

下面两个测试对应 AsterDrive#799 的策略组快照回写，完整代码在
`crates/aster_forge_db/src/testing/interleave/tests/snapshot_race.rs`。

不加串行化时，A 读到旧值后停住，B 读到新值并写入，A 再写回旧值：

```rust
let scenario = Scenario::new();
let after_read = scenario.arm("policy_snapshot.after_read")?;

let a = scenario.spawn("a", refresh(db.clone(), snapshot.clone(), USER));
let a_paused = after_read.reached().await?; // A 已读到 g1
change_group(&db, "g2").await;
after_read.pass(1); // B 不在同一个点停下
scenario.spawn("b", refresh(db.clone(), snapshot.clone(), USER)).join().await??;
assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));

a_paused.release();
a.join().await??;
assert_eq!(snapshot.get(USER).as_deref(), Some("g1")); // 竞态复现：数据库已是 g2，快照却是旧值
```

按用户加锁后，读和写都在锁内，B 在 A 写完之前读不到数据。`lock_contended` 标出「锁已被占用、即将等待」的路径，
测试由此观察到 B 确实在等 A 的锁，再验证最终值：

```rust
async fn refresh_serialized(db: DatabaseConnection, snapshot: Arc<PolicySnapshot>, locks: Arc<KeyLocks>, user: i64) -> Result<(), DbError> {
    let lock = locks.for_key(user);
    let _serialized = if let Ok(guard) = lock.try_lock() {
        guard
    } else {
        aster_forge_db::pause_point!("policy_snapshot.lock_contended");
        lock.lock().await
    };
    let group = read_group(&db, user).await?;
    aster_forge_db::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}

let a = scenario.spawn("a", refresh_serialized(db.clone(), snapshot.clone(), locks.clone(), USER));
let a_paused = after_read.reached().await?; // A 持锁，已读到 g1
change_group(&db, "g2").await;
let contended = scenario.arm("policy_snapshot.lock_contended")?;
let b = scenario.spawn("b", refresh_serialized(db.clone(), snapshot.clone(), locks.clone(), USER));
// B 发现锁被 A 占用：竞态顺序已不可能。去掉锁后 B 不会走这条路径，这里以点名
// `policy_snapshot.lock_contended` 的 NotReached 失败
contended.reached().await?.release();
assert_eq!(after_read.hits(), 1); // B 还没读

a_paused.release();
a.join().await??;
let b_paused = after_read.reached().await?; // B 在 A 写完后才读到 g2
b_paused.release();
b.join().await??;
assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));
```

生产实现里按 key 的锁表要有淘汰或上限，示例为了简洁没有写。

#### 与 `fail_commit` 组合

`fail_commit` 固定「提交结果未知」，暂停点固定之后的交错。例如 A 的提交结果未知、在对账前停住，B 抢先提交同一行，
A 对账时必须按自己的 token 判断，而不是看到行存在就认为自己成功
（`crates/aster_forge_db/tests/commit_outcome.rs`，PostgreSQL）：

```rust
let claimed = transaction::with_transaction_effects(&db, effects, async |txn, _effects| {
    insert_claim(txn, token).await?;
    testing::commit_failure::fail_commit(txn).await
})
.await;
if let Err(error) = &claimed && error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown {
    aster_forge_db::pause_point!("claim.before_reconcile");
    // 重新读取并按 token 对账
}
```

### 读快照

模块：`transaction`（`with_read_snapshot`、`ReadSnapshot`；#611 起 `begin_read_snapshot` 是 crate 私有的）

一个响应由多条查询拼成、且这些查询必须彼此一致时（选择与投影、列表与总数），在同一个只读快照里执行：

```rust
let page = transaction::with_read_snapshot(handles.reader(), async |snapshot| {
    let rows = catalog_repo::select_published(snapshot, cursor).await?;
    let rounds = round_repo::published_for(snapshot, &ids(&rows)).await?;
    Ok::<_, AppError>(project(rows, rounds))
})
.await?;
```

- PostgreSQL/MySQL 以 `REPEATABLE READ READ ONLY` 开启；SQLite 不传选项，WAL 读事务本身保持首次读取时的快照。
  快照都不在 begin 时固定：PostgreSQL 在第一条语句时建立；MySQL（InnoDB）在第一次一致性读表时建立，`SELECT 1`
  这类不读表的语句不会固定它；SQLite 在第一次读取时建立。需要彼此一致的读取都放在快照内部执行。
- 传 reader 句柄。SQLite 的写池只有一个连接，快照会在整个生命周期占住它。
- 回调参数是 `&ReadSnapshot`（#622）：只实现 `ConnectionTrait`，不是 `InTransaction`，也不能开 savepoint 或嵌套边界。
  读取函数写成 `C: ConnectionTrait` 泛型即可照旧传入；要求 `&impl InTransaction` 的 `_in` 方法和加锁读取
  （`LockingSelect`、`ensure_locked`）都编译不过，因为快照不持有写锁（SQLite）或是只读事务（PostgreSQL/MySQL）。
- 结束时总是 rollback，回调即使写入也不会持久化（SQLite 没有只读模式）。读取成功后的释放失败只记日志，不丢弃结果。
- 快照保证只读查询的结果对应某一个已提交状态，不保证响应发出时仍是最新状态。回调若先写入再读取（SQLite 允许），
  会读到自己尚未提交的写入；结束时的 rollback 撤销的是数据库里的写入，不会从回调返回值里移除它，所以快照内只做读取。

### 加锁读取与锁见证

模块：`lock`（`LockingSelect`、`LockedOne`、`Locked`、`Shared`、`insert_locked`、`ensure_locked`、`touch_one_for_update`、`KeyOrdered`）

写入的前置条件（存在性、归属、状态、唯一性）要在写事务内加锁读取并复查。`LockingSelect` 按后端选择写法，
调用点不再 `match` 后端；它只接受 `&impl InTransaction`（#256），在连接池上调用编译不过：

```rust
use aster_forge_db::lock::{LockedOne, LockingSelect};

let LockedOne::Found(user) = user::Entity::find_by_id(id).one_for_update(txn).await? else {
    return Err(NotFound); // 没有匹配的行：什么也没锁住
};
let rows = item::Entity::find().filter(item::Column::OwnerId.eq(owner)).all_for_update(txn).await?;
let owner_name = &user.name; // `Locked` 解引用到这一行；放弃见证用 user.into_row()
```

只需要“锁住的那一行（如果有）”时用 `LockedOne::into_option()`（#373）：`Found` 变成仍是见证的 `Some(Locked)`，
`Absent` 变成 `None`（什么也没锁，不能作为读时钟的见证）。没有直接丢掉见证的 `LockedOne` 方法，只要模型时写
`.into_option().map(Locked::into_row)`，并且放在需要见证的时钟读取之后。

- PostgreSQL/MySQL 生成 `SELECT ... FOR UPDATE`。SQLite 没有行锁，查询保持原样：Forge 的 SQLite
  写事务从 BEGIN 起持有数据库写锁（`BEGIN IMMEDIATE`，见[事务](#事务)），与同一文件上的所有其他写者互斥，
  包括其他写池和其他进程。
- 只在写事务上调用。SQLite 下它本身不加锁，互斥来自写事务在 BEGIN 时拿到的写锁。读快照的回调拿到的是
  `ReadSnapshot`，它不是 `InTransaction`，加锁读取在快照里编译不过（#622）。其余事务的类型不记录它怎样开始：
  写事务一律经 `transaction` 开始（共享 clippy 清单禁止 `TransactionTrait::begin`）；
  `_in` 方法收到的调用方事务可能以 `DEFERRED` 开始时，用 `touch_one_for_update`（SQLite 上先做一次不改值的 `UPDATE`
  拿写锁，再读）。
- 锁等待超时和死锁以驱动错误返回，由 `database_error_kind` 分类。`for_update_on` 不再公开（#611）：自己组装的查询
  用 `one_for_update` / `all_for_update` 在事务里加锁，拿到见证。只在某个后端加锁的（例如 MySQL 上冲突后的
  current read）按 `txn.get_database_backend()` 分支，一边 `one_for_update`，一边普通的 `one`。
- `LockingSelect` 是加行锁的唯一入口（#622）。除了独占锁，还有：
  - `one_for_update_skip_locked` / `all_for_update_skip_locked`（`FOR UPDATE SKIP LOCKED`）：别的事务持有的行直接跳过、
    不等待，适合任何实例都能接手的工作（清理、领取任务）；单行版本跳过时返回 `LockedOne::Absent`。
  - `one_for_share` / `all_for_share`（共享锁，PostgreSQL `FOR SHARE`，MySQL 的共享锁子句）：要读到最新已提交的行
    并且不让它被改，但不让其他读者排队（例如插入被拒后的唯一性复查）。见证是 `Shared`，只用于只读的行；
    本事务要写的行从一开始就用 `one_for_update`，不要先共享再升级（会死锁）。

  SQLite 上这些都是普通读取：SQLite 没有行锁，事务从 `BEGIN IMMEDIATE` 起持有写锁，其他写者都进不来，所以独占或共享锁
  不增加任何保护，`SKIP LOCKED` 也没有可跳过的行。
- sea-orm / sea-query 的其余加锁方法（`QuerySelect::{lock, lock_shared, lock_with_behavior}`，
  `SelectStatement::{lock, lock_shared, lock_exclusive, lock_with_behavior, lock_with_tables, lock_with_tables_behavior}`）
  被 clippy 拒绝：它们不要求 `InTransaction`，也不给见证，可以在连接池上跑，锁随语句结束。这些条目在 aster-automation
  契约 v0.1.6 的托管块里（`since: 0.1.0-beta.1`，产品升到 beta.1 时一并生效），`lock::lock_family_canary` 守住路径。没有实体的原始 sea-query 语句（运行时才知道表名，没有 Model 可做见证）在语句上写
  `#[expect]`，理由写明它所在的事务和加锁顺序；Forge 里只有三处：账号导入修复和 name-key 回填的两处。

`Locked` 像锁守卫一样解引用（`Deref`）到行，所以仓储函数直接返回见证，调用方照旧读字段；没有单独的 `row()`。
store 要交出自己的类型（解码后的条目、投影）时用 `Locked::map(f)`，锁和生命周期不变，见证随之交给调用方
（`SystemConfigStore::lock_key_in` 返回 `Locked<'_, SystemConfigEntry>`，#404）。

**锁见证（#286）**：加锁语句的结果是借用事务的见证，不能从连接池构造，也不能活过事务：

| 见证 | 来源 | 是否 `Held` |
| --- | --- | --- |
| `Locked<'t, M>` | `one_for_update` / `one_for_update_skip_locked` 找到的行（`LockedOne::Found`）、`all_for_update` / `all_for_update_skip_locked` 的每一行、`touch_one_for_update` | 是 |
| `LockedOne::Absent` | 没有匹配的行（skip-locked 时也包括被别人持有的行） | 否：PostgreSQL 上 `FOR UPDATE` 没匹配就什么也没锁 |
| `Shared<'t, M>` | `one_for_share` / `all_for_share` 读到的行 | 是，但不是 `Locked`：要求 `Locked` 的写入路径拿不到它，编译器拒绝这种替换。要写的行从一开始就用 `one_for_update` 独占锁住，不要先 `for_share` 再独占：对本事务已共享持有的行再加独占锁是升级，会和另一个这样做的事务死锁，而第二次加锁读取本身能编译 |
| `Locked<'t, M>`（ensure） | `ensure_locked(txn, placeholder)`：占位行是整行 `Model`（不是 `ActiveModel`），key 就是主键，类型保证每个 key 列都有值（#611）。`INSERT … ON CONFLICT (主键) DO UPDATE SET pk₀ = 表.pk₀`（不改值），插入占位行或碰一下已有行，再按主键加锁读出这一行；占位行占了别的行的另一个唯一键时在所有后端都报 `UniqueConstraint`（MySQL 上是 `DbError::Inferred`），不改任何行（MySQL 的 `ON DUPLICATE KEY` 匹配任意唯一键，所以不能写 `pk₀ = VALUES(pk₀)`，那会把别的行改成占位行的 key）。错误是 `DbError` | 是 |
| `Inserted<'t, E>` | `insert_locked(txn, row)`：写入成功的行（插入持有该行的锁直到事务结束）；`None` 表示某个唯一键已被占用，什么也没写，事务可以继续 | 否：只能经 `Inserted::stamp` 读时钟 |

`insert_locked` 不让被占用的键中止事务：PostgreSQL 和 SQLite 用 `ON CONFLICT DO NOTHING`；MySQL 上生成主键的表用
`ON DUPLICATE KEY UPDATE id = id` 加生成的 id（0 表示冲突，冲突行被排他锁住），给定主键的表用普通 `INSERT`，
重复键错误只回滚这条语句。不用 `ON DUPLICATE KEY UPDATE` 判断给定主键的表：sqlx 设置了 `CLIENT_FOUND_ROWS`，
插入和未改值的匹配影响行数都是 1。给定主键的表在 MySQL 上冲突时留下 InnoDB 的**共享**锁，之后不要再对那一行加锁，
并发调用方会各自等待升级而死锁。

`Inserted::stamp(&txn_clock, [(列, 偏移); N])`（传 `&Clock` 也行，deref 成 `&TxnClock`）在插入之后读一次时钟，把每列设为读数加偏移（`TimeDelta::zero()`
是读数本身，有效期是过期时间），一条 `UPDATE`，返回写入的值。`Inserted` 持有插入它的那个事务，`UPDATE` 就在那里执行：
调用方没有事务可选，别的事务或别的数据库里同键的行不会被改写（传另一个事务的写法不能编译）。失败是它自己的 `StampError`
（`Clock(TimestampProblem)`、`Database(DbError)`、`RowGone`：事务在插入和 stamp 之间删掉了这行或改了它的键）：
**行已经写入**，调用方必须回滚；被提交的行
保留插入时的占位时间（Unix epoch），已过期。领域错误把它包成一个变体（`ExternalAuthStoreError::AfterInsert`、
`SystemConfigStoreError::AfterInsert`），不能冒充「什么也没写」的变体。

#### 按主键顺序写多行：`KeyOrdered`

一条多行 `DELETE` / `UPDATE` 按执行计划访问行的顺序加锁；MySQL 上小表的谓词还可能变成整表扫描，把扫过的行
（包括别的主体的行）都锁住。别处按主键顺序加锁的写者会和它死锁（#543）。`lock::KeyOrdered` 改成：

1. 在事务里不加锁读出 `rows(select)` 选中的主键（`select` 的过滤、排序和 `limit` 决定选哪些行，写入不按这个顺序）；
2. 排序、去重；
3. 按主键顺序逐行写，每条语句按完整主键加上 `recheck` 条件：按完整主键的语句只加记录锁，不管优化器怎么看表的大小。
   `skip_locked()` 时每行先按完整主键和 `recheck` 条件 `FOR UPDATE SKIP LOCKED`，别的事务持有的行、或已不匹配的行原样留下。

```rust
use aster_forge_db::lock::KeyOrdered;

// 最旧的 256 行已过期、没人持有的行，在锁下仍是过期的才删。
let deleted = KeyOrdered::rows(
    token::Entity::find().filter(token::Column::ExpiresAt.lte(now)).order_by_asc(token::Column::ExpiresAt).limit(256),
)
.skip_locked()
.recheck(Condition::all().add(token::Column::ExpiresAt.lte(now)))
.delete(txn)
.await?;

// 一个账号的所有会话：等待别人持有的行，逐行更新。
KeyOrdered::rows(session::Entity::find().filter(session::Column::AccountId.eq(account)))
    .update(txn, |update| update.col_expr(session::Column::RevokedAt, Expr::value(now)))
    .await?;
```

- `select` 的过滤是不加锁读的，不会在锁下再查：读出之后可能被别的事务改掉的条件（过期时间、状态）写进 `recheck`，
  多次调用会叠加。
- 语句数：读主键 1 条，每行 1 条（`skip_locked` 时 PostgreSQL/MySQL 每行 2 条）。不用加锁之后的一条 `IN` 列表写：
  MySQL 上那条语句仍可能扫过别人持有的行。
- 读出之后被删掉的行不再写。
- SQLite 上事务从 `BEGIN IMMEDIATE` 起持有写锁，各步之间没有别的写者，`skip_locked` 什么也不会跳过。
- 主键顺序是 Rust 对键值的 `Ord`。别的写者用 SQL `ORDER BY` 锁同样的行时，只有数据库的排序和 Rust 一致才同序：
  整数、UUID、逐字节比较的字符串（`binary_key`、`"C"` 排序规则）；按区域或 `_ci` 排序规则比较的文本键可能不一致。
- 重新判断依赖 `READ COMMITTED`（Forge 写事务在 PostgreSQL 和 MySQL 上的隔离级别，#799）。
- Forge 里 sea-orm 的批量写（`EntityTrait::delete_many`/`update_many`、`Delete::many`、`Update::many`、sea-query 的
  `Query::delete`/`update`）由 clippy 拦下：`clippy.toml` 里 aster-automation 管理块之外的 Forge 本地
  `disallowed-methods`，别名、glob 导入和宏里的调用都认得。多行写用 `KeyOrdered`。以下三种放进每个 store 一个的具名 helper，
  加 `#[expect(clippy::disallowed_methods, reason = "…")]` 写明原因：按完整主键（可再加 fence 条件）只写一行、单独执行的
  一条语句（helper 接收连接或连接池，不接收调用方开着的事务，所以它只锁这一行，没有加锁顺序可言）；在调用方已按文档顺序
  持有的锁下按完整主键写一行；迁移期的写。语句若跑在已经持有别的锁的事务里，就不算“单独执行”，要按第二种或改用
  `KeyOrdered`。#543 的调用点都已改写。裸 SQL 不在 lint 范围内，留给 review。
- `tests/key_ordered.rs`（测试集 `key-ordered`）在 PostgreSQL 和 MySQL 上钉住：两个写者以相反顺序选中同样的行时
  排队而不死锁、等待中的写者不持有别的行；`SKIP LOCKED` 写者越过被持有的行不等待；`recheck` 在锁下判断。

### 读时钟：`Clock` 与 `TxnClock`

模块：`clock`（`Clock`、`TxnClock`、`WaitBound`；测试用的 `LockAwareClock` 在 `testing::clock`，feature `test-support`）

`Clock` 是 Forge 和产品读墙钟的唯一方式（#286、#404）。先加锁、再检查时间（过期、冷却、claim 截止时间、会话）时，
时钟必须在锁之后读（D1）：锁之前的读数漏掉了等锁的时间，插入会记下过时的时间而少活一段，消费会拿过时的 `now`
比较并接受等待期间已过期的行。这条规则写在类型里，对 store 和产品一样：

- 产品在启动时用 `Clock::new(time_source)`（`time_source` 是进程唯一的 `Arc<dyn TimeSource>`：生产 `SystemClock`，
  测试 `ManualClock`）建一个句柄，克隆一份传给生成 `ForgeReady` 的那个调用（`run_product_migrations`、`SchemaPreflight::new`
  或 `verify`，#445），另一份留在自己的状态里；store 经 `Verified::into_parts()` 拿到同一个句柄。
  `Clock` 里包着一个 `TxnClock`（`Deref` 到它）；两者只能读下面列出的方法，`TxnClock` 没有公开的
  构造函数（只能是某个 `Clock` 里的那一个）。`Clock::time_source()` 是 `Clock` 上唯一的来源出口（#988）：交给构造时
  收 `Arc<dyn TimeSource>` 的 Forge 类型（`GcraLimiter::new`、`LoginBackoff::new`、`JwtSigner::new`、`JwtVerifier::new`），
  让它们与时钟共用一个来源，不是读数的方法（直接调 `TimeSource::now` 仍被 clippy 拒绝）；加锁函数只拿到 `&TxnClock`，
  拿不到来源。读只能是：
  - `TxnClock::now(&held)`：需要一个 `Held` 见证（`Locked`，来自加锁读、`ensure_locked`，或 store 用 `Locked::map` 交出的
    自己的类型），即已持有的锁；
  - `Inserted::stamp`：插入行的那次读取；
  - `Clock::now_unlocked(WaitBound)`：没有锁在前的读取，`WaitBound` 在代码里写明之后的语句可能等什么：`NoLock`
    （普通读、`SKIP LOCKED` 语句、提交之后、不加锁的操作的开头、离开数据库的值如响应时间、对端校验的时间、诊断），
    或 `RowLocksOf("…")`（读数可能比写入早那段等待，比较要在这种过时下仍然正确，例如清理只删按读数已过期的行、
    信息性的 `updated_at`）。
- 读数是存储形式（微秒、在三种后端都能存的范围内、不早于 Unix epoch），失败返回 `TimestampProblem`，调用方映射成
  自己的时钟错误。
- 直接读 `TimeSource` 由共享 clippy 契约拒绝（`aster_forge_utils::time::TimeSource::now`），产品没有豁免；
  Forge 内只有五处写明理由的豁免（见 `aster_forge_utils` 文档的 time 一节）。
- **加锁且收到时钟参数的函数接收 `&TxnClock`**（#849）：它只有锁之后的两种读法（`now(&held)`、`Inserted::stamp`），没有
  `now_unlocked`，所以在那里读时钟必须拿着锁的见证，丢掉见证（`Locked::into_row`）再读的 helper 编译不过。状态和
  store 持有 `Clock`、照旧传 `&Clock`，它 deref 成 `&TxnClock`，调用点不用改。时钟参数只在传不出见证时保留 `&Clock`
  （审计批量插入前的读数；旧账号导入修复用裸语句加锁、没有见证，#622），并在代码里写明原因。只有纯函数接收
  `DateTime` 参数。产品实现的 Forge trait 只收到时长，在自己的锁之后读自己的 `Clock`。
- **store 里锁之后的读取，在只看得到 `&TxnClock` 的地方做**（#852）：store 持有 `Clock`（多数 store 还有不加锁的
  读取，如 `SKIP LOCKED` 认领、清理），加锁的方法把 `&self.clock` 传给一个没有 `self` 的函数，由它在锁之后读：承接方法
  加锁工作的 store 关联函数、加锁并返回读数的 helper，或 `Inserted::stamp`。那里没有 `now_unlocked`。类型管不到的是方法体
  的其余部分和捕获了 `Clock` 的闭包：在那里加一次不加锁的读取仍能编译，由共享 CI 守卫（aster-automation #48）覆盖。
- 见证证明的是“在某个锁之后”，不是“在最后一个锁之后”：传最后一次加锁的见证（Forge 的 store 同样如此）。

把读取挪到锁之前就编译不过：`clock.now()` 少参数（E0061），`clock.now(txn)` 不是 `Held`（E0277），在 `&TxnClock`
上调 `now_unlocked` 没有这个方法（E0599），在 crate 外构造 `TxnClock` 不行（E0423）。

### Clippy 禁用清单

SeaORM 危险入口的禁用清单包括：直接开事务（`TransactionTrait::begin*`、`transaction*`）、直接提交（`commit`）、
手写 `lock_exclusive`、手写 `DbErr::sql_err` 判断。每一条都写明 Forge 替代原语。查询构建器、实体和迁移不在禁用范围内。

清单的唯一来源是 aster-automation 的 `contracts/clippy-disallowed-methods.json`，每条记录提供替代原语的首个
`aster_forge_db` 版本（`since`）。Forge 和产品的 `clippy.toml` 都只放一段受管区块：

- 产品在 `.github/aster-automation.json` 里配置 `"clippyContract": { "path": "clippy.toml" }`，`validate-repository`
  按 `Cargo.lock` 中的 `aster_forge_db` 版本检查区块是否一致，不会要求还没发布替代品的 lint。
- 升级 Forge 或 automation pin 后，用 pin 住的 aster-automation 运行
  `node scripts/clippy-contract.mjs sync <仓库路径>` 更新区块；产品自己的条目放在同一个 `disallowed-methods`
  数组的受管区块之外，同步不会改动。
- 确实需要底层入口的地方用 `#[expect(clippy::disallowed_methods, reason = "...")]` 豁免，理由留在调用点，失效时编译器会报。

只有对应的 Forge 原语已经发布，条目才进入清单。SeaORM 2 的 `#[sea_orm::model]` 宏展开会调用
`begin`/`commit`，采用这种实体写法的模块需要在模块级豁免；经典的 `DeriveEntityModel` 写法不受影响。

不要把校验错误、权限错误、协议错误等业务失败转换成 `DbError`。如果子系统有自己的错误类型，例如协议层错误，可以直接为该类型实现 `From<DbError>`，或者先转成产品错误再由子系统错误接收。

### 事务诊断

`with_transaction` / `with_transaction_retrying` 保持原调用方式与错误返回语义，
同步 `#[track_caller]` 入口在构造 future 时捕获真实 caller，再执行 async body；不再把 helper
自身的 `transaction.rs` 行号作为业务调用点。每次边界有独立 `transaction_id`，retry 另有 attempt。
调用者需要稳定业务 operation 时，把**包含 helper 调用的外层 async block**放进静态 operation span：

```rust
use aster_forge_logging::{Instrument, span};
async {
    transaction::with_transaction(db, async |txn| {
        repository::claim(txn).await
    }).await
}.instrument(span!(TRACE, "storage_claim", operation = "quota_claim")).await
```

`db_transaction`、`db_transaction_retry`、`db_read_snapshot` 三个 span 是 DEBUG（#294）：默认的 INFO 下
每个事务不再付出生成 `transaction_id` 和构造 span 的成本。`attempt` 从 1 开始。
用 `RUST_LOG=info,aster_forge_db::transaction=trace` 定向开启阶段日志；无需把全局 SQL/SDK 调为 DEBUG。
TRACE 记录 begin、callback、commit/rollback 的单调毫秒数（`elapsed_ms`、`phase_ms`）、真实 caller 和稳定 outcome。
返回给调用方的边界失败（`begin_error`、`commit_error_rolled_back`、`commit_error_outcome_unknown`）记 DEBUG，
由调用方决定怎么记；回调失败后 rollback 也失败、读快照释放失败时记 WARN（带 `rollback_error`）。

事务边界 future 在一次尝试中途被丢弃时，`dropped_outcome_unknown` 表示结果未知，不推断取消原因，也不代表已回滚。日志按进程合并，不区分调用方或连接：

- 两次丢弃之间没有边界结束时，第一次记 WARN，后续只记 DEBUG，即使来自其他调用方。
- 下一个结束的边界记一次 INFO 并重置告警，包括回滚或返回错误的边界。繁忙时若丢弃和结束交替发生，每次丢弃都可能对应一条 WARN 和一条来自无关事务的 INFO。INFO 不说明原事务的结果。
- 副作用另有两组独立的进程级告警：事务结束前丢弃、执行 `finish` 时丢弃。各自首次 WARN、重复 DEBUG，下一次 `finish` 完成时对每个活跃组各记一条 INFO 并重置。无副作用的事务不会重置它们，INFO 也不代表丢失的副作用已补做。

连接时每个池记一条 INFO "database connected"（`backend`、`role` = `writer`/`reader`、`max_connections`），
池参数（"database pool options resolved"）、SQLite PRAGMA（"SQLite PRAGMAs applied"）和读写分离决定
（"database read/write split decided"，`split`、`reason`）是 DEBUG。行锁（`lock` 模块）在 TRACE span
`db_row_lock`（`table`、`mode`、`outcome`）里执行，驱动错误分类是 TRACE（`stage`、`error_kind`、`driver_code`），
`schema::verify` 在 DEBUG span `schema_verify` 里，结束时记 DEBUG "schema verified"（`tables`、`gaps`）。
这些是可观察的整个 begin/callback/finalization 耗时，不把 pool acquire、服务端锁等待等没有独立
测量的时间拆成假指标。helper 既不打印原始回调错误/DSN/SQL 参数，也不修改返回给产品的错误。
重试条件、结果不确定时禁止重放、rollback 失败不覆盖原 callback error 等语义保持不变。

## 保留期清理：`retention`（#706）

源码：`src/retention.rs`

- `cutoff(now, retention) -> Option<DateTime<Utc>>`：`now - retention`；减法溢出（如 `Duration::MAX`）或结果不晚于 Unix epoch 时是 `None`，调用方不发查询。所有存储的时间都晚于 epoch，而远早于它的时间 PostgreSQL 和 MySQL 绑定不了。
- `delete_in_batches::<E>(db, oldest_first, expired, limit)`：删除至多 `limit` 行匹配 `expired` 的行，按 `oldest_first` 升序，每个事务最多 `DELETE_BATCH`（256）行：`KeyOrdered` 直接拿这一批的选择（过滤、排序、limit）读主键，按主键顺序逐个删，`SKIP LOCKED` 跳过别的事务持有的行，锁下再判断一次 `expired`。任何主键类型都行（不假设 `i64`，复合主键也不会多删）。一批什么都没删（没有剩下的，或整批都被别的事务持有）或预算用完时结束；有被持有的行时继续下一批：下一批重新选最旧的行（被持有的也在内），只要每批至少放掉一行就继续；如果选出的整批都被持有（最旧的头部被持有），立刻结束，不会反复选同一批。代价是最后多一个什么都没删的批次。PostgreSQL 和 MySQL 上从不等别的事务、不锁范围；SQLite 上每批以 `BEGIN IMMEDIATE` 开始。出错时之前已提交的批次保留。
- 用在 scheduled task 事件、audit 和 mail outbox 的保留期上。tasks 的 `purge_finished` 按 `Candidates` 遍历（要经 lifecycle 的 `Purge` 并隔离解不开的行），循环形状不同，只共用 `cutoff` 和批大小。

## Store 的构造：ForgeReady 与 ForgeStore

Forge 自有表的 store 实现 `schema::ForgeStore`（RFC 0001）：`DOMAIN` 是拥有这些表的领域的反向域名（`ReverseDns`，如 `com.astercosm.forge.audit`，也是它迁移条目的前缀；领域 crate 只定义一次这个常量，store 和迁移集合都引用它），
`tables()` 用 `TableSpec::of::<Entity>()` 列出它读写的表
（表名和列都从 entity 读出，不手写列表），`assemble` 接收一个 `Verified<Self>` 和 store 的 `Config`。store 只能经
trait 提供的 `S::connect(&ready, config)` 构造；没有配置的 store（`Config = ()`）传 `()`（只有这一个入口，#611）。
store 离不开的输入（哈希密钥、registry）就是它的 `Config`，在构造时一并传入，store 不会以“配置了一半”的状态存在。
`ready` 是 `ForgeReady`：

- `ForgeReady` 只有一个构造函数 `schema::verify(&db, tables, clock)`：它在 `db` 上查询 catalog，检查每张表的每一列，
  一次报出全部缺口，没有缺口才返回 `ForgeReady`（持有被校验的那个连接池和已校验的表），所以证明永远属于被检查的
  那个池。同一张表的多个规格先合并，所有表用一条 catalog 查询读完（#449），证明来自同一次观察。跑迁移的产品从
  `aster_forge_db_migration::run_product_migrations` 拿到它（迁移提交并释放锁之后在 `db` 上只读校验，不受迁移锁保护）；不跑迁移的纯运行时
  消费方用 schema preflight。
- `S::connect(&ready, config)` 是同步的，不查询数据库：只在内存里检查 `S::tables()` 的每一列都在 `ready` 的已校验集合里，
  不在就返回 `StoreNotReady`，点名 store、它的领域和缺少的表或列（启动时就失败）。所以持有 store 就证明它的表检查过，
  store 的方法不再检查 schema，也没有“已验证”标志位。
- `ForgeReady` 还带着所有 store 共用的时钟（#286）：产品启动时建的 `Clock` 句柄，生成 `ForgeReady` 的调用必须传入
  （`verify(db, tables, clock)`、`SchemaPreflight::new(db, clock)`、`run_product_migrations(.., clock)`；#445 起没有
  `SystemClock` 默认值，也没有事后替换的 `with_clock`）。测试传包着 `ManualClock` 的句柄；`ForgeReady` 的 clone 带同一个时钟。
  `assemble` 收到的 `Verified<Self>` 经 `into_parts()` 交出 `(DatabaseConnection, Clock)`；不读时间的 store
  丢掉时钟（`let (db, _clock) = proof.into_parts();`），读时间的 store 只经这个 `Clock` 读，方法不再接收时钟参数。

```rust
// 纯运行时消费方：
let ready = aster_forge_db::schema::SchemaPreflight::new(&db, clock.clone())
    .require::<ThingDbStore>()
    .require::<OtherDbStore>()
    .run()
    .await?;
let things = ThingDbStore::connect(&ready, ())?;
let others = OtherDbStore::connect(&ready, ())?;
```

- 缺口按检查顺序排列：先按 store 被 require 的顺序，再按每个 store 的表顺序（同一张表按第一次出现的位置）；
  每张表列出全部缺失的列。SQLite 的生成列（`pragma_table_xinfo` 里的隐藏列）也算列。
- 表名的解析和 store 不带 schema 的 SQL 一致：PostgreSQL 按 `search_path`（普通表或分区表），MySQL 按当前
  database（`BASE TABLE`），SQLite 依次是 `temp`、`main`、按附加顺序的附加库；同名 view 不算表，报
  `SchemaGap::NotATable`（不是“缺表”）：错误提示去查当前数据库、search path 和同名的 view 或临时对象，而不是重跑迁移。检查在连接池的
  一个会话上进行，代表整个池，所以 search path 或 database 要在连接 URL 或连接选项里为整个池配置，不要在某个
  会话上 `SET` / `USE`。
- 表和列都齐全后，还检查它们能否存下全部 UTF-8（#457）：MySQL 上每个 Forge 列的字符集必须是 `utf8mb4`（常见的是从库的默认字符集继承了 `latin1` 或 `utf8mb3`），PostgreSQL 上数据库的 `server_encoding` 必须是 `UTF8`，SQLite 总是 Unicode。不满足时返回 `SchemaCheckError::NotUtf8`，`NotUtf8::gaps()` 列出每个 `Utf8Gap::Column { table, column, charset, fix }`、`Utf8Gap::Session { charset }` 或 `Utf8Gap::Database { encoding }`，错误文本给出改法：执行 `fix` 里的 `ALTER TABLE ... MODIFY`，它只转换这一列；去掉 URL 里的 `charset` 参数（会话不是 `utf8mb4` 时，MySQL 会拒绝或改写四字节字符）；或用 `ENCODING 'UTF8'` 建库。**不要用 `CONVERT TO CHARACTER SET` 转换整张表**：它会把按字节比较的 key 列也改成不区分大小写的 collation。Forge 不替运维转换。这仍是同一条目录查询，不多发语句。
- 同一条查询还读出 MySQL 的 `max_allowed_packet`（`Verified::max_allowed_packet()`，其他后端是 `None`）。store 用关联常量 `ForgeStore::MIN_ALLOWED_PACKET` 声明自己最大的一条不可拆语句要多少字节（默认 0，不要求），服务器的值更小时 `connect` 返回 `StoreNotReady`，错误里写明变量名、最小值和当前值，`packet_too_small()` 给出两个数。只有声明了下限的 store 受影响。
- `verify` 失败返回 `SchemaCheckError::{SchemaOutdated, NotUtf8, Catalog}`；preflight 返回
  `SchemaPreflightError::{DuplicateStore, Check}`，同一个 store 被 require 两次时在任何 catalog 查询之前就报
  `DuplicateStore`。`SchemaOutdated::gaps()` 是 `SchemaGap` 列表；`Catalog` 的 `source()` 是 `DbError`，
  它的 `Display`、`Debug` 都不带驱动错误文本。
- `ForgeReady::missing_tables(&["表名", ...])`（#530）问的是数据库本身，不是这份证明校验过的集合：在已校验的连接上跑
  一次同样的 catalog 查询，按传入顺序返回什么都解析不到的表名（传两次报两次；不传名字就不查询），失败返回 `DbError`。
  同名的表和 view 在三个后端都不算缺失；其他对象按各后端的 catalog 算：PostgreSQL 是 `to_regclass` 能解析的任何关系
  （索引、序列、本会话的临时表都算存在）；SQLite 是 `pragma_table_list` 列出的表、view 和虚拟表（同名索引、触发器算缺失）；
  MySQL 是当前库 `information_schema.tables` 里的基表和 view（`TEMPORARY` 表算缺失）。用于启动时取决于别的组件迁了哪些表的决定，比如 `aster_forge_auth` 的 `NoSecondFactors::connect`
  在库里已有二次验证表时拒绝构造，哪怕自己的组件只校验了账号表。它不是 store 方法里的 schema 检查。
- store 在启动时构造一次，之后复用或 clone（clone 共享连接池），不要每个请求构造。
- 每张 Forge 自有表的 store 都是 `ForgeStore`，表、store 和迁移集合都在拥有它的领域 crate 里：

  | 领域 crate | 表 | store | 迁移集合 |
  | --- | --- | --- | --- |
  | `aster_forge_audit`（领域 crate 的模板） | `aster_forge_audit_logs` | `AuditLogStore` | `aster_forge_audit::migrations()` |
  | `aster_forge_mail` | `aster_forge_mail_outbox` | `MailOutboxStore` | `aster_forge_mail::migrations()` |
  | `aster_forge_tasks` | `aster_forge_scheduled_tasks` | `ScheduledTaskDbStore` | `aster_forge_tasks::migrations()` |
  | `aster_forge_runtime` | `aster_forge_runtime_leases` | `RuntimeLeaseDbStore` | `aster_forge_runtime::migrations()` |
  | `aster_forge_config` | `aster_forge_system_config` | `SystemConfigStore` | `aster_forge_config::system::migrations()` |
  | `aster_forge_auth`（`accounts`） | `aster_forge_auth_verification_tokens`、`aster_forge_auth_verification_cooldowns` | `verification::VerificationTokenStore`（crate 私有，经 `flows`）、`verification::CooldownStore` | `aster_forge_auth::verification::migrations()` |
  | `aster_forge_auth`（`accounts`） | `aster_forge_auth_accounts` | `accounts::AccountStore` | `aster_forge_auth::accounts::migrations()` |
  | `aster_forge_auth`（`mfa`） | `aster_forge_auth_totp_factors`、`aster_forge_auth_recovery_codes` | `mfa::MfaStore` | `aster_forge_auth::mfa::migrations()` |
  | `aster_forge_auth`（feature `external`） | `aster_forge_external_auth_identities`、`aster_forge_external_auth_login_flows`、`aster_forge_external_auth_pending_flows` | `external::store::ExternalIdentityStore`（两张流程表由外部登录内核使用，它的 store 是 crate 私有的） | `aster_forge_auth::external::store::migrations()` |

## 错误边界

`DbError` 表达运行期的共享数据库基础设施失败（语句、事务边界、关闭）；打开数据库时的配置拒绝、连不上和服务器拒绝是 `DbOpenError`（#611）。产品侧应该在启动、service 或协议边界映射成自己的错误类型。`DbError` 的 `Display`、`Debug` 和整条 `source()` 链都不含驱动文本，可以记日志；但脱敏之后它仍是内部错误：阶段、类别、SQLSTATE 或错误码只给日志看，不能出现在任何面向用户的地方。产品把 `DbError` 以及其他所有 Forge 错误映射成自己面向客户端的文案，5xx 响应只带通用文案（相关产品侧问题见 AsterYggdrasil#149）。

推荐边界：

- repository 只表达数据库读写需要的输入输出，不构造 HTTP 或协议错误。
- service 使用产品错误类型组合 repository、事务、audit 和外部副作用。
- API handler 把产品错误映射为稳定响应码、状态码、审计字段和本地化文案。
- Yggdrasil/Authlib-injector 这类协议端点可以使用协议错误类型，但仍然应该在协议边界接收 `DbError`，不要让 Forge 错误文案泄漏到协议响应。
- 数据库 URL 写的后端没有编进来时，`DbConfigProblem::BackendNotCompiled { backend, feature }` 在配置校验阶段返回，不重试；产品启动时按配置错误处理，直接拒绝启动。
- 需要区分的领域失败用结构化数据表达，例如 `DbError::database_error_kind()` 和领域 store 自己的错误枚举（如 `aster_forge_config::system::SystemConfigStoreError`）；产品不要匹配 `to_string()` 文本。
- 产品的 `From<DbError>` 按 `kind()` 映射（`kind()` 是推荐的分支方式；两个枚举按 R7 不是 `#[non_exhaustive]`，新增变体是 breaking change，穷举变体的映射会被编译器要求更新）：`OutcomeUnknown` 是结果未知（标记出来，不盲目重放），`Unavailable` 是语句没到服务器（可以重试），`RolledBack` 是普通内部错误；`is_retryable()`、`database_error_kind()` 决定重试和冲突语义。`From<DbOpenError>` 也按 `kind()`：`Misconfigured` 是启动配置错误，`Unreachable` 是连接错误，`UnsupportedServer` 是部署错误（换服务器），都直接拒绝启动。不要调用 `DriverError::driver()` 拼文案。

## 测试要求

- SQLite 内存库至少覆盖连接、事务和基础 query helper。
- 后端 feature（#293）：测试集 `backend-sqlite`、`backend-postgres`、`backend-mysql`、`backend-none` 分别在单一后端和无后端下跑测试和 Clippy；`backend-*-isolated` 在 workspace 之外的隔离 consumer 里只开对应后端（网络后端不带 TLS）构建。打开 SQLite 的单元测试模块和集成测试 target 都标了 `#[cfg(feature = "sqlite")]` 或 `required-features = ["sqlite"]`；`connection` 的测试在每种构建里检查没编进的后端被 `BackendNotCompiled` 拒绝。
- PostgreSQL/MySQL 原始凭据实连测试通过 `database-container-tests` feature 运行，密码应覆盖
  URL 保留字符，并同时断言连接错误和 debug 输出不泄露 secret。
- 产品 repository 要覆盖 token fence、状态转换和并发保护。
- 错误分类至少覆盖 MySQL `1213`/`1205`、PostgreSQL `40P01`/`40001`/`55P03`、SQLite
  `BUSY`/`LOCKED` 家族（含扩展结果码）、unique/FK 约束和非驱动/普通业务错误不误判；`ConnectionLost` 的 I/O
  错误种类、`57P01`–`57P03`、`1053`/`4031` 在单元测试里覆盖，真实断连（`pg_terminate_backend`、
  `KILL CONNECTION`、`wait_timeout`、对一次性 MySQL 容器执行 `SHUTDOWN`）在 `tests/connection_lost.rs`
  （测试集 `connection-lost`）里断言下一条语句和随后的提交。
- MySQL 服务器版本检查（#536）：`connection::server` 的单元测试覆盖版本解析（带后缀、缺段、溢出）、最低版本两侧、
  MariaDB、TiDB 和读不出版本；`tests/server_version.rs`（测试集 `server-version`）在真实的 MySQL 8.0.18 上断言
  `open` 拒绝、在 8.0.19 上断言能打开，在用 `--version` 去掉了后缀的 MariaDB 11.4、TiDB v8.5.3 和
  `binlog_format=STATEMENT` 的 MySQL 8.4 上断言拒绝；每种情况都先在测试自己建的单连接池上调 `check_server`，
  断言它的答案和 `open` 相同，并断言它放过 PostgreSQL 和 SQLite 连接（#866）。
- 事务重试测试要验证每次重试都会重新 begin，回调失败会 rollback，达到上限后返回最后一个
  数据库错误，并且非数据库错误不会进入重试。
- shutdown 测试要确认 `DbHandles::close()` 被调用或错误被记录。
- 提交副作用测试覆盖三种结局、回调失败前已登记的副作用、丢弃日志的分组、级别和恢复，以及结果未知不重试。
- 竞态修复用 `pause_point!` 和 `testing::interleave::Scenario` 固定交错，并同时保留「未修复时复现」和「修复后通过」
  的测试，不用 sleep 制造竞态。
- `test-support` 和 `database-container-tests` 只放在 `[dev-dependencies]`。release profile 下跑需要它们的测试时，
  只给这次测试命令设置 `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`。
- 读快照与加锁读取在 PostgreSQL/MySQL 上用 `database-container-tests` 真实验证：快照看不到并发提交，
  `FOR UPDATE` 阻塞并发写者，SERIALIZABLE 下提交时的 `40001` 被识别为已回滚。
- 锁见证在三种后端上由 `tests/lock_witness.rs`（集合 `lock-witness`）验证：被占用的主键和次级唯一键都返回 `None` 且事务
  继续，给定主键和生成主键的表都覆盖（MySQL 的 `CLIENT_FOUND_ROWS` 陷阱），未提交的插入、ensure 的行和加锁读到的行都让
  另一个事务等到锁超时。
- 锁等待测试只用 `testing::lock_wait`（`test-support`，#270），不要自己写探针：
  - 竞争者用**只有一个连接的连接池**，在竞争开始前取 `Session::of`（`SQLite` 返回 `None`），再用
    `wait_for_lock_waiter(observer, &[session], &mut contender, what)` 等到服务器显示它在等锁；多个竞争者各用一个
    连接池、一起等。`Session::of` 和 `short_lock_waits` 拒绝多连接的池。竞争者是 future 本身或它的
    `JoinHandle`；`Scenario` 任务用 `tokio::spawn(task.join())` 包一层（`spawn_local` 的任务在它的 `LocalSet` 里用
    `tokio::task::spawn_local(task.join())`）。竞争者先结束、或 30 秒内没等锁时
    panic，消息带 5 秒时和失败时的 `LockEvidence`（等待关系、锁、会话列表，MySQL 还有 `SHOW ENGINE INNODB
    STATUS` 的事务段）。
  - MySQL 上只读 `performance_schema.data_lock_waits`（行锁）和状态为 `PENDING` 的 `metadata_locks`
    （`LOCK TABLES`、DDL），经 `threads.PROCESSLIST_ID` 关联；不读 `information_schema.innodb_trx` 或
    `sys.innodb_lock_waits`：它们背后的缓存只有距上次读取超过 100 ms 才刷新，20 ms 一次的轮询会一直看到第一次
    的快照，错过之后才开始的等待。`scripts/ci/check-lock-wait-views.py` 拒绝在模块之外的 `.rs` 文件里出现这些视图。
    实测（MySQL 8.4 / PG 16，20 ms 轮询，竞争者在轮询开始后 0/300/600 ms 才开始等）：`data_lock_waits` 第
    27/326/621 ms 看到，`innodb_trx` 和 `sys.innodb_lock_waits` 一直看不到；`metadata_locks` 看到 `LOCK TABLES`
    的等待（27/330/609 ms），PostgreSQL `pg_stat_activity` 看到行锁（5/332/615 ms）和表锁（30/330/623 ms）。
  - 需要竞争者快速失败时用 `short_lock_waits`（SQLite `busy_timeout` 50 ms，PostgreSQL `lock_timeout` 50 ms，
    MySQL 同时设 `innodb_lock_wait_timeout` 和 `lock_wait_timeout` 为 1 秒，分别管行锁和元数据锁）加
    `assert_contends`（必须是可重试的 `LockTimeout`，成功也算失败）。SQLite 在 `BEGIN IMMEDIATE` 处竞争，用
    这一对断言。事务级的 `SET LOCAL` 留在测试里。
  - `tests/lock_wait.rs`（测试集 `lock-wait`）在 PostgreSQL/MySQL 上验证探针，SQLite 部分在模块单元测试里。
- 断言一次 store 调用执行了哪些语句时用 `testing::statement_log::StatementLog`（`test-support`，#449）：把它作为 handles 的
  metrics recorder，准备完成后 `clear()`，调用之后用 `take()` 按顺序取出每条语句的类型和成败。它数的是语句，不是网络
  往返：`BEGIN`/`COMMIT`/`ROLLBACK`、没传 recorder 的 unprepared SQL、连接池取连接时的 ping、连接初始化语句，以及每个
  连接首次执行某语句时的 prepare 往返都不在其中。
- 领域 store 的 D1 交错测试用 `testing::clock::LockAwareClock`（`test-support`）：锁被另一个事务持有时读到 `while_held`、释放后读到
  `after`，并统计释放前的读取次数；store 应在锁之后读，所以释放前读取为 0、记录的是 `after`。

## 参考项目

- AsterDrive：复杂 repository、跨数据库行为和 migration CLI。
- AsterYggdrasil：较轻服务启动/关闭链路和任务 repository token fence。

## 连接错误脱敏

连接层在构造错误前移除完整数据库 URL 及原始/编码后的 userinfo，重试日志与返回错误均使用脱敏结果；`CredentialedUrl` 的 `Debug` 脱敏保持有效。
