---
title: "aster_forge_db_migration"
---

> API 参考：[docs.rs/aster_forge_db_migration](https://docs.rs/aster_forge_db_migration)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_db_migration` 提供产品无关的 SeaORM migration 并发协调、执行包装、schema helper，以及 Forge 自有迁移的执行器：产品按领域显式收集迁移集合（`ForgeMigrations`），由 `run_product_migrations` 在独立历史表 `aster_forge_migrations` 里执行并校验（RFC 0001）。产品仓库继续拥有自己的 migration 名称与顺序、历史兼容策略、业务表定义、数据回填和应用 schema 判定。

## 适用场景

- 多个服务实例同时启动时，串行执行数据库 migration。
- 在同一个跨进程锁内运行标准 `MigratorTrait`，或运行产品自有的 migration history callback。
- 在 PostgreSQL、MySQL 和 SQLite 上幂等删除索引，以及按 MySQL 语义重命名索引。
- 构建通用 bigint 自增主键、UTC 时间列和 JSON text 分阶段迁移列。
- 构建 SQLite FTS5、PostgreSQL trigram 和 MySQL ngram full-text 的 migration 语句。

这个 crate 不接管产品 migration 列表、产品 entity、历史版本识别、升级策略和业务数据回填。

## Forge 自有表的 migration

Forge 自有基础设施表都带 `aster_forge_` 前缀（完整清单见下文[当前列表](#当前列表)，索引为 `idx_aster_forge_*`），由各领域的迁移集合（`ForgeMigrationSet`）创建，条目以 `<领域>/<条目名>` 记录在 Forge **自己的**历史表 `aster_forge_migrations` 里，与产品的 `seaql_migrations` 分开。领域名是反向域名（`ReverseDns`，如 `com.astercosm.forge.audit`），与该领域 store 的 `ForgeStore::DOMAIN` 是同一个常量。产品的 Migrator 不再注册任何 Forge 条目。

```rust
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};

// 领域列表只写一次；extend 的先后不影响结果，同一个领域 extend 两次会报错。
let forge = ForgeMigrations::new()
    .extend(aster_forge_runtime::migrations())
    .extend(aster_forge_audit::migrations())
    .extend(aster_forge_mail::migrations());

// 迁移和校验一步完成；校验通过才返回 ForgeReady，store 从它构造。
let ready = run_product_migrations::<Migrator>(
    &db,
    forge,
    &MigrationLockOptions::new("aster_product:database_migrations"),
    clock.clone(),
)
.await?;
```

store 读的时钟是 `run_product_migrations` 的最后一个参数，随 `ForgeReady` 交给每个 store（`aster_forge_db::clock::Clock`，#286、#404、#445）：
store 凭锁见证读它，无锁读时写明 `WaitBound`，方法不接收时钟参数。没有默认时钟：产品在启动时从进程唯一的时间来源建一个 `Clock`
句柄，传给 `run_product_migrations` 并留一份自己读；测试要控制时间时，传包着 `ManualClock` 的句柄：

```rust
use std::sync::Arc;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_utils::time::ManualClock;
use chrono::DateTime;

// 克隆共享同一个读数：测试推进 manual，从这个 ready 构造的所有 store 和测试自己的 clock 一起看到。
let manual = ManualClock::new(DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time"));
let clock = Clock::new(Arc::new(manual.clone()));
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
manual.advance(chrono::TimeDelta::seconds(30));
let expected = clock.now_unlocked(WaitBound::NoLock)?; // 期望值也经同一个句柄读
```

拥有表的领域 crate 自己提供迁移集合：`aster_forge_audit::migrations()`（feature `migrations`，领域 `com.astercosm.forge.audit`）是第一个，也是其余领域照搬的模板；`aster_forge_mail::migrations()`（领域 `com.astercosm.forge.mail`）、`aster_forge_tasks::migrations()`（领域 `com.astercosm.forge.tasks`）、`aster_forge_runtime::migrations()`（领域 `com.astercosm.forge.runtime`）、`aster_forge_config::system::migrations()`（领域 `com.astercosm.forge.config`）、`aster_forge_auth::verification::migrations()`（领域 `com.astercosm.forge.auth`）、`aster_forge_auth::accounts::migrations()`（领域 `com.astercosm.forge.auth.accounts`）、`aster_forge_auth::mfa::migrations()`（领域 `com.astercosm.forge.auth.mfa`）和 `aster_forge_auth::external::store::migrations()`（feature `external`，领域 `com.astercosm.forge.external_auth`）已经照搬。本 crate 不再提供任何表的迁移集合，也没有表 feature。领域 crate 的结构（以 `aster_forge_audit` 为准）：

```text
src/store/        pub const DOMAIN、store（impl ForgeStore）、crate 私有的 entity   ← feature `store`
src/migrations/   pub fn migrations()、每个条目一个冻结模块、schema 名字、legacy 导入  ← feature `migrations`（依赖 `store`）
```

```rust
pub fn migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(DOMAIN, AuditLogStore::tables())
        .entry(m20261204_000001_audit_logs::ENTRY)
        // 发布之后要加列：新条目追加在末尾，已发布的条目不再改。
        .entry(m20270110_000002_audit_logs_origin::ENTRY)
}

// m20261204_000001_audit_logs.rs
pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    "m20261204_000001_audit_logs",
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(names::IDEMPOTENCY_KEY_INDEX, &[names::IDEMPOTENCY_KEY]).unique(),
        ForgeIndex::new(names::CREATED_AT_INDEX, &[names::CREATED_AT]),
    ],
);

// m20270110_000002_audit_logs_origin.rs（示意）
pub(super) const ENTRY: AddForgeColumns = AddForgeColumns::new(
    "m20270110_000002_audit_logs_origin",
    ForgeTableName::new(names::TABLE),
    columns,
    &[ForgeIndex::new(names::ORIGIN_INDEX, &[names::ORIGIN_ID])],
);

fn columns(backend: DatabaseBackend) -> Vec<AddedColumn> {
    vec![
        AddedColumn::nullable(names::ORIGIN_ID, ColumnType::String(StringLen::N(64))),
        AddedColumn::with_default(names::ORIGIN_KIND, ColumnType::String(StringLen::N(16)), "none"),
        AddedColumn::nullable(names::ORIGIN_AT, ddl::timestamp_type(backend)),
    ]
}
```

- 表规格直接取 store 的 `ForgeStore::tables()`，所以集合声明的表和 store 需要的表不会对不上；这些就是执行后要校验的表。
- 建表条目用本 crate 的 `CreateForgeTable`（`IF NOT EXISTS` 建表，再按名称检查后建索引）和冻结的 `ddl::{timestamp, binary_key}` helper。
- `ddl::binary_key` 是按字节比较、按字节排序的 `varchar`，三个后端一致（#503）：MySQL 是 `utf8mb4_0900_bin`（二进制、`NO PAD`；不用 `PAD SPACE` 的 `utf8mb4_bin`）；PostgreSQL 是 `COLLATE "C"`（默认排序规则的等值比较本来就按字节，但 `ORDER BY` 和行值比较跟随数据库的 locale；`C` 按字节排序）；SQLite 是默认的 `BINARY`。所以同一个 keyset 列表在三个后端上返回同样的顺序。前缀查询用范围（`k >= 'ab' AND k < 'ac'`）：SQLite 的 `LIKE` 不管排序规则都忽略 ASCII 大小写，而 PostgreSQL 的 `"C"` 索引虽然能用于字面量模式的前缀 `LIKE`，预编译语句的通用计划（`LIKE $1`）却用不上，范围在三个后端上都一致、都能走索引。
  - **和其他列比较**：PostgreSQL 上 `"C"` 列和默认排序规则的列（产品表的普通 `varchar`）直接比较没有问题：两个隐式排序规则里，非默认的那个优先，所以比较按 `"C"` 进行，`LegacyImport` 拿 Forge 表的键和产品旧表比较也因此不用改。只有和定义里声明了另一个非默认排序规则的列（`COLLATE "en_US"` 之类）比较时，PostgreSQL 才报 “could not determine which collation”，这时在表达式的一侧写 `COLLATE "C"`。
  - **大小写折叠只管 ASCII**：PostgreSQL 的 `LOWER()`、`UPPER()`、`ILIKE`、`~*` 按操作数的排序规则折叠，`"C"` 下只折叠 ASCII 字母（SQLite 的 `lower()` 也一样；MySQL 的 `utf8mb4_0900_bin` 上 `LOWER` 折叠 Unicode）。`aster_forge_db::search_query::lower_like_condition` 用 Unicode 规则把模式转小写，在 PostgreSQL 的 `binary_key` 列上就找不到非 ASCII 字母的大小写变体。需要不区分大小写的搜索时，比较一个折叠后的键列，不要靠 `LOWER`。`aster_forge_auth` 的账号搜索（`AccountSearch`）不受影响：它用不带 `LOWER` 的 `LIKE`，存储的地址和搜索词都按 `fold_like_email` 折叠（只把 ASCII 字母转小写），本来就按字节比较。
- 表名和索引名**在编译期检查**：条目的表名是 `ForgeTableName::new(names::TABLE)`，索引是 `ForgeIndex::new(名, 列)`（唯一索引加 `.unique()`），两者的构造函数都是 `const fn`，断言 `aster_forge_` / `idx_aster_forge_` 前缀和 PostgreSQL 的 63 字节上限（表名连同 PostgreSQL 生成的 `<表>_pkey` 计算，所以表名最长 58 字节；索引至少一列，每个列名也不超过 63 字节）。`ENTRY` 是 `const`，名称不合规就是编译错误；条目的索引是 `&'static [ForgeIndex]`，只能在常量表达式里写出来，所以每个索引名也在编译期检查。没有接受 `&str` 的旧写法。
- 给已有的表加列用 `AddForgeColumns`，它**只能表达扩张**，由类型保证：列只能是 `AddedColumn::nullable(名, 类型)` 或 `AddedColumn::with_default(名, 类型, 常量)`（`NOT NULL DEFAULT 常量`，旧版本写入时不带这一列也会落到默认值）；索引是 `ForgeIndex::new(名, 列)`，`.unique()` 的索引在编译期被 `AddForgeColumns::new` 拒绝（已有数据或旧版本的写入可能违反唯一约束）；没有删除、改名、改类型的写法，也没有唯一、主键、自增。按后端不同的类型用 `ddl::timestamp_type(backend)`、`ddl::binary_key_type(backend, 长度)`。每一列都先查 `has_column`、每个索引先查 `has_index`，中途中断后重跑会补完（MySQL 没有 `ADD COLUMN IF NOT EXISTS`，DDL 也不在事务里）。`SQLite` 只接受常量、非 NULL 的默认值；MySQL 的 `TEXT`、`BLOB` 不能有字面默认值，带默认值的列用 `varchar`。收缩类的步骤（删列、收紧约束）以后需要时另立条目类型。
- 其他 DDL 的条目直接实现 `MigrationTrait`。
- 条目名只能是 `[a-z][a-z0-9_]*`、最长 126 字节（不含 `/`，所以 `<领域>/<条目名>` 只有一种拆法），同一个集合里不能重名。序号在领域内从 `000001` 起算。
- 领域 crate 依赖 `aster_forge_db`、`aster_forge_db_migration` 时一律 `default-features = false`，不选 TLS 后端。数据库 TLS 后端由产品在 `aster_forge_db_migration`（或 `aster_forge_db`）上选：`rustls-aws-lc-rs`（默认）或 `native-tls`，原样转发给 `aster_forge_db`，见 [aster_forge_db 的数据库 TLS 后端](/crates/aster_forge_db/#数据库-tls-后端)。
- feature `test-support`（只用于 dev-dependencies）提供每个领域都要跑的检查：`testing::assert_forge_identifiers(&ENTRY)`（条目的构造器运行时才生成的名称不超过 63 字节：列名，以及 PostgreSQL 按列生成的 `<表>_<列>_seq`、`<表>_<列>_key` 和建表语句里内联声明的索引、外键；表名、前缀和条目的索引名已在编译期检查。建表和加列两种条目都适用）、`testing::assert_expand_only(&ENTRY)`（加列条目渲染出的 DDL 在每个后端上都只是扩张：可空或非 NULL 常量默认值，没有唯一、主键、自增、生成列、外键、检查约束，索引不唯一；用来兜住借 `ColumnType::custom` 夹带约束的写法）和 `testing::assert_schema_equals_entities(&migrated, &expected, [EntityTable::of::<Entity>().index(..).binary_key(..)])`（schema 等于 entity），以及它所基于的 `testing::capture_schema`（单张表的 `SchemaCapture`）。entity 是 crate 私有的，所以后者写成领域 crate 的单元测试，在三个后端上跑。

### 结构：migration 是历史，entity 是当前状态

- **DDL 只在 migration 条目里**：每个 Forge 条目是一个模块（领域 crate 的 `src/migrations/m<date>_<seq>_<table>.rs`），自带冻结的 DDL（表、列类型、默认值、索引、约束）。条目发布后永不修改，之后的任何变更都是新条目。共享的列 helper（`ddl`）同样冻结。
- **名称有唯一来源**：领域 crate 的名称常量在它的 `migrations` 模块里（crate 私有）。条目引用这些常量，名称漂移会直接编译失败；store 一侧不导出任何建表 builder，也不知道 migration 条目名。
- **entity 是当前状态**：entity、store 和查询描述当前 schema。entity 的列类型、长度和默认值与最新条目一致。
- **一次 schema 变更 = entity 变更 + 新条目，同一个 PR**。以下测试保证迁移出的 schema 与 entity 一致，发布快照保证已发布的条目不再改变：
  - 领域 crate 的单元测试调用 `testing::assert_schema_equals_entities`：在 SQLite、PostgreSQL、MySQL 上用迁移集合迁移空库，再在同一后端的另一个空库上按 entity 建出期望的表，两边都用 `capture_schema` 取数据库**自己**对这张表的描述后逐行比较：PostgreSQL 用服务端的反解析函数（`format_type`、`pg_get_expr`、`pg_get_constraintdef`、`pg_get_indexdef`、`pg_get_triggerdef`，加上自增列拥有的序列参数），MySQL 用 `SHOW CREATE TABLE`（加触发器），SQLite 用 `sqlite_master` 里保存的 `CREATE` 文本（分词后比较，字符串字面量逐字节保留）。只去掉噪声：顺序、拼写（大小写、引号、空白、注释、`IF NOT EXISTS`、SQLite 默认的裸 `NULL` 约束）、MySQL 的 `AUTO_INCREMENT=N` 计数器。精度、排序规则、部分索引和表达式索引、生成列、默认值、触发器、表选项因此都按数据库实际存储的样子比较，不再靠手写的目录读取器逐项建模（旧读取器看不到 MySQL 的排序规则）。
  - entity 表达不了的部分用 `EntityTable` 显式声明，作用在期望侧的建表语句上（从不改抓取到的文本）：`.index` / `.unique_index`（具名索引；entity 的唯一列必须声明成单列 `unique_index`，期望侧去掉列约束、改建该索引）；`.binary_key(col)`（与 `ddl::binary_key` 同名，MySQL 上加 `utf8mb4_0900_bin`，PostgreSQL 上加 `COLLATE "C"`）；MySQL 上 entity 的 `DateTimeUtc` 自动按 `datetime(6)` 期望（迁移侧的普通 `timestamp` 会失败）。没声明的差异一律报错；迁移库里没被声明的 `aster_forge_*` 表也报错。
  - **产品也用同一个检查**（#403）：`assert_schema_equals_entities(&migrated, &expected, forge, tables)` 的 `forge` 是一组 Forge 领域集合。产品传入它交给 `run_product_migrations` 的同一组集合，`tables` 只放产品自己的 `EntityTable`。Forge 的 entity 仍然私有：检查先在 `expected` 上用 `run_product_migrations` 跑这些集合，再逐表比较迁移库里的 Forge 表，所以产品迁移改动了 Forge 表也会报错。领域 crate 检查自己的表时传它的集合所依赖的其他领域集合（没有就传 `ForgeMigrations::new()`），用 entity 声明自己的表。同一张表不能既由 `EntityTable` 又由集合声明。SQLite 的 `expected` 用单连接的池打开。
  - 检查自己有回归套件：`tests/schema_cases.rs` 和 `tests/fixtures/schema_cases/`（`cases.toml` 列出每个用例及其来源，`<后端>/<id>/` 下有 `expected.sql`、必须抓取相等的 `equal-<n>.sql`、必须抓取不同的 `wrong-<n>.sql`）。SQLite 部分始终运行，PostgreSQL、MySQL 部分在 RFC 0002 的 `containers` 测试集中运行。检查的任何漏洞都先作为一个失败的用例加入，修复让它变绿。
  - 同一测试经公开 store 每表写一行（微秒时间戳、最大长度、只差大小写的 id），读回逐字段比较。
  - **发布快照**：拥有 Forge 表的 crate 提交 `schema/<后端>/<表>.sql`（三个后端各一份），由 `testing::assert_schema_snapshot(&current, &released, 依赖的其他 crate 的集合（通常为空）, 该 crate 的全部集合, schema 目录)` 检查。快照先列出集合里的条目（按顺序），再记录这些条目跑完后表的 `SchemaCapture`。发版 PR 的工作流（`scripts/ci/stamp-schema-snapshots.py`）把本次发布的 crate 的条目都标上 `(released)`，并记下“已发布 schema”。此后：已发布条目改了它建出的 schema 就失败（旁边再加新条目也一样）；已发布条目不能改名、删除、调换顺序；条目全部发布后，schema 变更只能靠新条目（`AddForgeColumns`、`CreateForgeTable`）。首次发布前没有任何标记，条目可以照常修改：用 `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1` 重新生成，它永远不会改写已发布的 schema。快照文件不要手改，也不要手动加标记。已发布的外部信号是 git tag `<crate>/<version>`（例如 `aster_forge_db/0.1.0-beta.1`）：发布成功后由 `forge-release.yml` 的 `tag` job 在发布提交上为 `release-plan.json` 里的每个 crate 打 tag；重跑补齐缺失的 tag，已有 tag 指向别的提交则失败、不会移动。快照的 `(released)` 标记仍由发版准备流程生成，作为迁移条目的机械护栏。
  - 每张表都有一个不需要数据库的单元测试：entity 的表名、列集合与名称常量完全一致（在领域 crate 的 `migrations` 模块）。
- **依赖方向只能是 migration → db**：只用表功能的程序（只发邮件的 worker、只查审计日志的读服务）只依赖 store：领域 crate 的 `store` feature（例如只查审计日志的读服务依赖 `aster_forge_audit` 的 `store`）；migration 由拥有 schema 的组件（服务启动、迁移 CLI）运行。`scripts/ci/check-db-runtime-isolation.py` 检查 `aster_forge_db` 本身和每个只开 `store` 的领域 crate 都能构建，且依赖树里没有 `aster_forge_db_migration` 和 `sea-orm-migration`（领域 crate 的树里也没有 TLS 后端）。

### 产品规则

1. 启动、迁移命令和测试统一调用 `run_product_migrations::<Migrator>(&db, forge, &options, clock.clone())`，它在同一个跨进程 migration 锁内依次：判定 Forge 历史（unknown 时在任何改动之前失败）→ 按领域顺序（被依赖的领域在前）运行扩展进来的 Forge 条目 → 运行产品 Migrator → 校验 Forge 历史（锁内，看到的正是这次运行留下的状态）→ 提交、释放锁 → 在 `db` 上校验每个扩展领域声明的每张表、每一列（所有缺口一次报出；校验后才有缺口同样是启动失败，MySQL 的 DDL 本来就逐条自动提交）→ 返回属于 `db` 这个池的 `ForgeReady`。每个错误都点名失败的步骤。日志（#294）：整个调用在 INFO span `migrations`（`backend`、`namespace`）里，两个 migrator 各在 INFO span `migrator`（`migrator` = `forge`/`product`、`pending`）里，所以 sea-orm-migration 自己的两条 "Applying all pending migrations" 能分清；只有确实应用了 Forge 条目时才记 INFO "forge migrations applied"，没有待执行迁移的启动不记任何 Forge INFO。锁在 DEBUG span `migration_lock` 里：第一次尝试发现锁被别的写入者持有时记一次 INFO "waiting for the migration lock held by another instance or another writer in this process"（SQLite 的写锁也可能被本进程另一个写入者持有），拿到锁时记 DEBUG（`waited_ms`）；`SQLite` 没有立即失败的尝试，`BEGIN IMMEDIATE` 超过 100 ms 还没返回就算在等。每个 Forge 条目在 DEBUG span `forge_migration`（`migration`、`domain`）里；旧表导入成功或丢弃记 INFO，没有旧表记 DEBUG。它从不修表，不在迁移条目之外建表或改表，也不碰产品自己的表。不直接调用 `Migrator::up`。
2. Forge 先于产品运行，所以产品 migration 可以依赖 Forge 表已经存在，但只能通过 Forge 的 facade（store）和导入 helper（`legacy::LegacyImport`）使用它们：不对它们做 DDL、不直接写入，也不建指向它们的外键；唯一的例外是领域公开的键（RFC 0001 2026-12-08 修订），用 `ON DELETE RESTRICT`。
3. 产品保留原有的锁 namespace（以及 PostgreSQL advisory key）。它是部署契约，换成 `run_product_migrations` 时原样传入 `MigrationLockOptions`。
4. 扩展过的领域一旦运行就保持扩展。去掉后历史里会出现本次构建不认识的条目，启动时按“unknown”拒绝。
5. 产品的升级测试（迁移到某个数据迁移之前，写入旧形状的行，再跑完剩下的迁移并断言结果）用 `testing::run_product_migrations_until::<Migrator>(&db, forge, &options, ProductMigrationStop::Before(name) | Through(name), clock)`（feature `test-support`，只在 `[dev-dependencies]` 里开，它会启用 `aster_forge_db/test-support`，release profile 构建会被拒绝）。它就是 `run_product_migrations` 本身，不是第二条路径：同一个锁、Forge 条目先全部运行、锁内的历史校验和之后的 schema 校验，只是产品 migrator 停在指定 migration 之前（`Before`）或之后（`Through`）。按名字而不是按步数停，后来插入的 migration 不会悄悄改变测试的位置。名字不存在时在访问数据库之前返回 `MigrateUntilError::UnknownProductMigration`；这个 migration 已经运行过时返回 `AlreadyApplied`（Forge 条目已运行，产品 migration 一个都没运行）。之后用 `run_product_migrations` 跑完剩下的。没有回滚 API：产品自己 `down` 的测试不经过它。

```rust
use aster_forge_db_migration::testing::{ProductMigrationStop, run_product_migrations_until};

run_product_migrations_until::<Migrator>(&db, forge(), &lock(), ProductMigrationStop::Before(
    "m20261208_000001_import_forge_system_config",
), clock.clone())
.await?;
// 写入旧形状的行
run_product_migrations::<Migrator>(&db, forge(), &lock(), clock.clone()).await?;
// 断言迁移结果
```

```rust
use aster_forge_db_migration::{MigrationLockOptions, run_product_migrations};

impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20260606_000001_foundation_schema::Migration),
            // ... 产品 migration ...
        ]
    }
}

// 启动、测试和测试模板构建统一调用它。
let ready = run_product_migrations::<Migrator>(
    &db,
    forge,
    &MigrationLockOptions::new("aster_product:database_migrations"),
    clock.clone(),
)
.await?;
```

6. **升级下限**（#401）：产品压缩或删掉旧 migration（以及随之而去的数据升级代码和测试）后，只支持从应用过某个 migration 的版本升级。用 `MigrationLockOptions::with_upgrade_floor(UpgradeFloor::new(migration, release))` 声明一次：`migration` 是那个版本最后应用的产品 migration，`release` 是错误里让运维先升级到的版本（如 `v0.7.3`）。`run_product_migrations` 在锁内、任何改动之前读产品历史表（`M::migration_table_name()`，表不存在算空）：历史不为空且没有这个 migration 时返回 `ForgeMigrationsError::BelowUpgradeFloor`，提示先升级到 `release` 并启动一次，再升级到当前版本；Forge 条目也不运行。新库（没有产品历史）不受影响。下限指向的 migration 不在 `M::migrations()` 里时，在访问数据库之前返回 `UnknownUpgradeFloor`。只用 `with_migration_lock` 的调用方不读这个设置。
7. **SQLite 上的产品步骤可以安全重建表**（#402）：SQLite 改列要重建表（建新表、复制、删旧表、改名），删掉被引用的父表时外键开着会失败或断开子行，而 `PRAGMA foreign_keys` 在事务里无效。所以在 SQLite 上 `run_product_migrations`：先要求 `db` 是恰好一个连接的池（否则在碰连接之前返回 `SqliteWriterPool { max_connections }`；pragma 只作用于执行它的那个连接），在锁的 `BEGIN IMMEDIATE` 之前关掉外键（事务开始后先在自己的连接上确认外键是关的：单连接池在旧连接过期或出错时会换新连接，新连接的外键是开的，这时在任何改动之前返回 `SqliteForeignKeyState`），产品 migration 应用了至少一个时在提交前跑 `PRAGMA foreign_key_check`，有违规就回滚整次运行（Forge 条目一起回滚）并返回 `ForeignKeyViolations`（逐行列出子表、rowid、父表和外键序号，`Display` 只写个数），最后在每条路径上恢复连接原来的外键设置（读写 pragma 失败是 `SqliteForeignKeys`，设置没生效是 `SqliteForeignKeyState { requested }`，`requested` 是 `ForeignKeyEnforcement::{On, Off}`，连接仍是另一个值）。数据里原本就有的违规同样会挡住这次升级，修好数据后重跑即可；没有产品 migration 要跑的启动不做这项检查。产品不再需要自己的外键开关、`foreign_key_check` 和单连接检查。
8. **产品历史的判定**（#423）：`run_product_migrations` 在锁内、运行 Forge 条目之前先判定产品历史（MySQL 上 Forge 条目的 DDL 一旦执行就已提交，所以拒绝必须在它们之前）；同一个判定也以只读形式公开：`inspect_product_history::<Migrator, _>(&db, &options)` 返回 `ProductHistory::Empty { pending }`（新库）或 `Current { applied, pending }`，`pending()` 是一次运行会应用的产品 migration，`applied()` 是历史已记录的产品 migration（都按运行顺序；新库的 `applied()` 为空）。工具和测试从 `applied()` 读已记录的版本，不要自己查历史表（#431）。它不建任何表，不需要 DDL 权限，适合迁移命令的预检和 `doctor`，与真正的运行给出同一个答案。按顺序拒绝：
   - 历史为空，但存在产品声明的“已有安装”标记表（`MigrationLockOptions::with_existing_install_markers(&["users", ...])`，产品的核心表；Forge 表和历史表本身不算，运行会创建它们）：`UnanchoredProductHistory { markers }`，列出存在的标记表。不声明就不检查，空历史一律当新库。除了历史丢失或从未写入的已有安装，**MySQL 上第一次运行失败**也会留下这种状态：产品的第一个 migration 建了标记表后失败，DDL 已逐条提交，历史表却还是空的。修好原因后重启仍会被拒绝（这是有意的：再跑一次第一个 migration 会撞上已存在的表）。恢复前先看两张历史表（`aster_forge_migrations`、`seaql_migrations`）和列出的标记表的实际状态，删掉这次失败留下的残表，或从备份恢复；错误文本里的“使用空数据库”指的就是这一步之后的库。
   - 历史不为空且缺少升级下限 migration：`BelowUpgradeFloor`（规则 6）。
   - 历史里有产品 migrator 不认识的版本（更新的或另一个构建迁移过）：`UnknownProductHistory { unknown }`。“不认识”就是不在 `M::migrations()` 里，下限之前的也一样：sea-orm 的产品步骤本来就拒绝列表里没有的已应用版本（“migration file is missing”），这里只是把同一个拒绝提前到 Forge 条目之前，并给出类型化的错误。所以产品从列表里删掉旧 migration（压缩成新的 baseline）时，带着这些旧版本记录的库会被拒绝；规则 6 的下限要选在产品仍然保留的 migration 上。
   - 历史缺少排在已记录 migration 之前的 migration（不是这个产品写出的历史）：`ProductHistoryGap { missing }`。
   读历史或 catalog 失败是 `ProductHistory(DriverError)`；下限不在 `M::migrations()` 里时在访问数据库之前返回 `UnknownUpgradeFloor`。
9. **升级预检**（#874）：产品因为数据而拒绝升级的检查（例如在新的唯一键下会冲突的行）**全部放在这一个钩子里**。用 `MigrationLockOptions::with_preflight(preflight)` 声明一次，`preflight` 是函数指针 `ProductPreflight`（`for<'a> fn(PreflightConnection<'a>, &'a PendingProductMigrations, &'a ProductContext) -> PreflightFuture<'a>`）。`run_product_migrations` 在锁内、两次历史判定之后、第一个 Forge 条目之前调用它；这次运行不应用任何产品 migration 时不调用。`PendingProductMigrations` 是这次运行要应用的产品 migration（按运行顺序；`testing::run_product_migrations_until` 走同一个钩子，只给出停止点之前的那些），产品只在它守护的 migration 待执行时才做对应检查（`contains(name)`）。第三个参数是本次运行的 `ProductContext`（#1000）：用 `MigrationLockOptions::with_product_context(ProductContext::new(...))` 传入产品运行时才有的值（Forge 不知道的 key，例如产品迁移解密旧数据用的密钥和 `MfaSecretKeys`），`context.get::<T>()` 取，没设或类型不对是 `None`。同一个 context 也供产品迁移读取：`MigrationTrait::up` 不接收运行参数，在里面用 `ProductContext::current::<T>()` 取（`run_product_migrations` 和 `testing::run_product_migrations_until` 把 context 作用在整个运行上；运行之外返回 `None`），产品不需要再自己用 `tokio::task_local!` 把 key 套在调用外面。预检里每个检查都跑完，把各自的拒绝 `push` 进同一个 `PreflightRefusal`，最后 `finish()`：有拒绝就是 `ForgeMigrationsError::PreflightRefused`，什么都没改，SQLite、PostgreSQL、MySQL 都一样（MySQL 上 DDL 逐条提交，在这之后再拒绝就已经晚了）。拒绝是产品自己的类型：实现 `RefusedCheck`（`std::error::Error` 加上 `report() -> RefusalReport`），`Display` 和 `Debug` 都不写存储的值（`PreflightRefusal` 自己的 `Debug` 只写个数和每一项的 `Display`）；`report()` 列出要修的行，只通过 `operator_detail()` 给运维。预检里的语句失败是 `ForgeMigrationsError::Preflight(DriverError)`。检查本身不适合这个库（名字不是标识符、要读的表或列不存在、id 重复这类产品 bug 或意外的 schema，不是要运维改的行）时，检查自己的错误类型按变体放进 `PreflightError::Unfit`，结果是 `ForgeMigrationsError::PreflightUnfit`（`Misconfigured`），产品可以 downcast 回原类型；各检查的转换都是穷举 `match`，不经过 `DbErr` 文本。放进 `Unfit` 的错误，`Display`、`Debug` 和整条 source 链都不写存储的值；失败的语句必须走 `PreflightError::Database`，不许包进 `Unfit`（驱动文本里可能有值）。**只读是契约**：`PreflightConnection` 只能读（`query_all`、`query_one`、`has_table`、`has_column`），没有 `execute`，不给 `SchemaManager` 或事务，也不实现 `ConnectionTrait`，任何写入 helper 都收不下它；但 `query_all`、`query_one` 的 SQL 文本不受检查，写入的语句违反契约。拒绝不会撤销写入：预检拒绝时，写进去的内容在三种数据库上都会提交；只有之后失败（预检自己的语句失败，或预检通过后某个 migration 失败）才会回滚，而且只在整次运行是一个事务时（SQLite，以及没有关掉外层事务的 PostgreSQL）。测试比较被拒绝的运行前后的数据库内容，就能发现写入。钩子之外（升级前的命令行、测试）用 `PreflightConnection::new(&SchemaManager)` 调用同一个检查。`NameKeyColumns::check` 和 `aster_forge_auth` 的 `AccountImport::check`、`TotpImport::check` 只收 `PreflightConnection`，就是在这里调用的。

```rust
pub fn lock_options() -> MigrationLockOptions {
    MigrationLockOptions::new("aster_product:database_migrations").with_preflight(refusals)
}

fn refusals<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    _context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        // 建表的 migration 已应用（有缺口的历史在预检之前就被拒绝），表一定存在。
        if pending.contains(PLAYER_NAME_KEYS) && !pending.contains(FOUNDATION) {
            if let Some(refused) = player_names().check(&db).await? {
                refusal.push(refused);
            }
        }
        refusal.finish()
    })
}
```

### Forge 历史的判定

运行任何东西之前，先按扩展进来的集合判定 `aster_forge_migrations`（`inspect_forge_history(&db, &forge)`，只读，不建表）：

| 状态 | 含义 | 处理 |
| --- | --- | --- |
| empty | 没有任何 Forge 条目运行过（新库，或采用 Forge 表之前的产品库） | 运行全部条目 |
| current | 记录的条目都属于扩展进来的集合 | 运行缺失的条目 |
| unknown | 记录了扩展进来的集合里没有的条目（更新的 Forge、另一条发布线，或这次没有扩展的领域；也包括改用领域前缀之前的旧条目名，它们未发布，不做迁移） | 什么都不运行，返回 `ForgeMigrationsError::UnknownHistory`，提示从受支持的发布线升级、扩展缺失的领域或恢复备份 |

`run_product_migrations` 的错误都是 `ForgeMigrationsError`，每个变体对应一个步骤。`Display` 只写步骤，原因是类型化的 `source()`（#305）；驱动失败是 `aster_forge_db::DriverError`，只打印阶段、错误码和分类，不带驱动文本。迁移自己的错误文本（失败语句的驱动消息、产品 migration 的 `DbErr`、被拒绝的旧表导入，例如键冲突）由 `ForgeMigrationsError::operator_detail()`（`MigrationLockError` 也有）给出：返回 `aster_forge_utils::error::OperatorDetail<'_>`，通过 `Display` 输出整条错误链和驱动原文。它**只给启动时的运维人员看（控制台或启动日志），绝不能返回给客户端、HTTP 响应、API 错误体或任何面向用户的地方**，里面可能有 SQL 片段、值和连接信息。启动迁移失败时，把它打到 stderr 或启动日志，再以非零状态退出（模板 `aster-service-actix` 的 `report_migration_failure` 就是这样做的）。各步骤：

- `Assembly(ForgeMigrationsAssemblyError)`：集合组装错误（`DuplicateDomain`、`InvalidEntryName`、`DuplicateEntry`），在访问数据库之前返回。
- `UnknownHistory(UnknownForgeMigrations { unknown })`：见上表。
- `History(DriverError)`：读取历史失败。
- `Lock(MigrationLockError)`：获取或释放锁、开启或提交迁移事务失败。`MigrationLockError::Timeout` 表示另一个实例在整个等待时间内都持有迁移锁（PostgreSQL 的 advisory lock 轮询与 MySQL 的 `GET_LOCK` 都等满 `lock_timeout_seconds`，SQLite 的 `BEGIN IMMEDIATE` 等满 busy timeout），产品可以据此提示“另一个实例正在迁移”。提交失败走 `aster_forge_db::transaction::commit` 的分类：`CommitRolledBack` 已确认没有提交；`CommitOutcomeUnknown` 表示 COMMIT 失败但没有证据证明服务端回滚（例如 COMMIT 时连接断开），迁移可能已经生效，错误文案要求重启后以迁移历史为准再决定是否重跑。
- `ForgeEntries(DriverError)` / `ProductMigrations(DriverError)`：Forge 条目或产品 migration 失败。只有整次运行在一个外层事务里时才整体回滚：SQLite，以及默认设置下的 PostgreSQL。PostgreSQL 用 `MigrationLockOptions::without_postgres_transaction()` 关掉外层事务时，以及 MySQL（DDL 逐条自动提交）上，失败之前已完成的条目会保留并记录在历史里，下次启动只跑剩下的；恢复前先看两张历史表（`aster_forge_migrations`、`seaql_migrations`）确认实际状态。
- `Schema(SchemaCheckError)`：表结构校验发现缺口（例如迁移后被手工删掉的列），或读不了 catalog。
- `UnknownUpgradeFloor(UpgradeFloor)` / `BelowUpgradeFloor(UpgradeFloor)`：见产品规则 6。
- `ProductHistory(DriverError)` / `UnanchoredProductHistory(UnanchoredProductHistory)` / `UnknownProductHistory(UnknownProductMigrations)` / `ProductHistoryGap(ProductHistoryGap)`：见产品规则 8。
- `SqliteWriterPool { max_connections }` / `SqliteForeignKeys(DriverError)` / `SqliteForeignKeyState { requested }` / `ForeignKeyViolations(ForeignKeyViolations)`：见产品规则 7。
- `PreflightRefused(PreflightRefusal)` / `Preflight(DriverError)` / `PreflightUnfit(Box<dyn Error + Send + Sync>)`：见产品规则 9。

**按分类处理，不要罗列变体**（#431）：`ForgeMigrationsError::kind()` 返回 `ForgeMigrationsErrorKind`，Forge 在一个穷举 `match` 里给每个变体分类，新增变体不分类就编译不过，产品不用跟着改：

| 分类 | 变体 | 含义 | 产品怎么处理 |
| --- | --- | --- | --- |
| `RefusedHistory` | `UnknownHistory`、`BelowUpgradeFloor`、`UnanchoredProductHistory`、`UnknownProductHistory`、`ProductHistoryGap` | 数据库的历史不是这次调用能迁移或使用的；什么都没改 | 把 `Display` 给运维（它写明下一步做什么），校验类错误 |
| `RefusedData` | `PreflightRefused` | 产品的预检拒绝了升级：数据不符合待执行的 migration；什么都没改 | 要修的行只在 `operator_detail()` 里（`Display` 不写存储的值）：把它打到运维控制台，校验类错误 |
| `Misconfigured` | `Assembly`、`UnknownUpgradeFloor`、`SqliteWriterPool`、`PreflightUnfit` | 产品自己的声明或设置错了，或不适合这个库；任何改动之前拒绝 | 产品 bug：`operator_detail()` 只进运维通道 |
| `Failed` | `History`、`UnrecordedAfterRun`、`Lock`、`Preflight`、`ForgeEntries`、`ProductMigrations`、`Schema`、`ProductHistory`、`SqliteForeignKeys`、`SqliteForeignKeyState`、`ForeignKeyViolations` | 数据库或迁移失败；已应用了什么见各变体说明 | `operator_detail()` 只进运维通道，产品错误只带 `Display` |

`run_product_migrations` 最后在锁内复核 Forge 历史：运行之后还有条目没记录，说明某个条目没有记录自己，这是 `UnrecordedAfterRun`（`Failed`，本次运行已提交）。

```rust
use aster_forge_db_migration::ForgeMigrationsErrorKind;

let product = inspect_product_history::<Migrator, _>(db, &lock_options())
    .await
    .map_err(|error| match error.kind() {
        ForgeMigrationsErrorKind::RefusedHistory => AsterError::validation_error(error.to_string()),
        ForgeMigrationsErrorKind::RefusedData => {
            // The rows to fix: the operator's console only.
            eprintln!("{}", error.operator_detail());
            AsterError::validation_error(error.to_string())
        }
        ForgeMigrationsErrorKind::Misconfigured | ForgeMigrationsErrorKind::Failed => {
            // The cause with driver text goes to the operator's console only; the product error
            // carries the redacted `Display`, never the detail.
            eprintln!("{}", error.operator_detail());
            AsterError::database_operation(error.to_string())
        }
    })?;
```

`as_str()` 给出稳定的小写名（`refused_history`、`refused_data`、`misconfigured`、`failed`），用于日志字段。

只想查看（只读副本、诊断命令）时调用 `inspect_forge_history(&db, &forge)`：`Empty` 或 `Current { pending }`，`pending` 为空就是都已应用（#611 删掉了只包这一个判断的 `verify_forge_migrations_applied` 和它的 `Pending` 变体）。不跑迁移的进程在启动时由 `SchemaPreflight` 校验自己要用的表。

`down`、`fresh`、`refresh`、`reset` 没有加锁版本，只用于本地开发。`fresh` 会删掉所有表（包括 Forge 的），之后要再跑一次 `run_product_migrations`。运维命令确实需要时，在 `with_migration_lock` 的 callback 里调用，并在调用点用 `#[expect(clippy::disallowed_methods, reason = "...")]` 说明原因。

### 表的选择

产品只扩展自己用到的领域。领域 crate 的集合挂在它的 `migrations` feature 后面，不选数据库 TLS 后端。

### 当前列表

每个领域的条目在集合里按添加顺序执行，领域之间按领域名排序（与 extend 顺序无关）；集合用 `.requires(domain)` 声明的领域先于它运行，没有 extend 被依赖的领域或循环依赖时，在访问数据库之前报错。声明之后，条目可以用 `ForgeForeignKey`（一律 `ON DELETE RESTRICT`，用 `CreateForgeTable::foreign_keys` 声明）引用那个领域的表，测试里用 `EntityTable::foreign_key` 声明。已有部署升级时只运行历史里缺少的条目。发布后，名称是持久契约：某张表之后的 schema 变更作为新条目追加到该表的组里，条目永不改名、删除或重排。序号在领域内从 `000001` 起算（领域前缀已经把不同领域的名字分开）。发布记录之前给已有表加的列（邮件 outbox）并入该表的建表条目。

| 名称 | Feature | 创建 |
| --- | --- | --- |
| `com.astercosm.forge.audit/m20261204_000001_audit_logs` | `aster_forge_audit` 的 `migrations` | `aster_forge_audit_logs`；`idx_aster_forge_audit_logs_idempotency_key`（唯一）、`_created_at`、`_action`、`_user_id`、`_action_created_user`、`_created_id`、`_user_created_id`、`_action_created_id`、`_entity_type_created_id` |
| `com.astercosm.forge.auth/m20261203_000001_verification_tokens` | `aster_forge_auth` 的 `accounts` + `migrations` | `aster_forge_auth_verification_tokens`；`idx_aster_forge_auth_verification_tokens_token_hash`（唯一）、`_expires_at` |
| `com.astercosm.forge.auth/m20261203_000002_verification_cooldowns` | 同上 | `aster_forge_auth_verification_cooldowns`；`idx_aster_forge_auth_verification_cooldowns_available_at` |
| `com.astercosm.forge.auth.accounts/m20261208_000001_accounts` | `aster_forge_auth` 的 `accounts` + `migrations` | `aster_forge_auth_accounts`；`idx_aster_forge_auth_accounts_public_id`、`_username`、`_email`（三个唯一）、`_created`、`_status` |
| `com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors` | `aster_forge_auth` 的 `mfa` + `migrations` | `aster_forge_auth_totp_factors`；`fk_aster_forge_auth_totp_factors_account_id`（→ 账号表，集合 requires 账号的领域） |
| `com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes` | 同上 | `aster_forge_auth_recovery_codes`；`idx_aster_forge_auth_recovery_codes_account_hash`（唯一）；`fk_aster_forge_auth_recovery_codes_account_id`（→ 账号表） |
| `com.astercosm.forge.config/m20261204_000001_system_config` | `aster_forge_config` 的 `migrations` | `aster_forge_system_config`；`idx_aster_forge_system_config_key_unique`（唯一） |
| `com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities` | `aster_forge_auth` 的 `external` 和 `migrations` | `aster_forge_external_auth_identities`；`idx_aster_forge_external_auth_identities_namespace_subject`、`_provider_subject`、`_account_provider`（三个唯一）、`_account_created_id`；`fk_aster_forge_external_auth_identities_account_id`（→ 账号表，集合 requires 账号的领域） |
| `com.astercosm.forge.external_auth/m20261203_000002_external_auth_login_flows` | 同上 | `aster_forge_external_auth_login_flows`；`idx_aster_forge_external_auth_login_flows_expires_at` |
| `com.astercosm.forge.external_auth/m20261203_000003_external_auth_pending_flows` | 同上 | `aster_forge_external_auth_pending_flows`；`idx_aster_forge_external_auth_pending_flows_expires_at` |
| `com.astercosm.forge.mail/m20261204_000001_mail_outbox` | `aster_forge_mail` 的 `migrations` | `aster_forge_mail_outbox`；`idx_aster_forge_mail_outbox_idempotency_key`（唯一）、`_due`、`_processing`、`_sent_at` |
| `com.astercosm.forge.runtime/m20261204_000001_runtime_leases` | `aster_forge_runtime` 的 `migrations` | `aster_forge_runtime_leases`（含 `generation` fencing 列） |
| `com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks` | `aster_forge_tasks` 的 `migrations` | `aster_forge_scheduled_tasks`；`idx_aster_forge_scheduled_tasks_namespace_name`（唯一）、`idx_aster_forge_scheduled_tasks_next_run` |

表按领域名排序，也就是执行顺序。

复制或检查产品数据库、必须带上 Forge 表的工具（跨后端复制数据库、备份校验）不要手写 `aster_forge_*` 表名，用产品迁移时的同一组集合取：`forge.tables()?` 返回已 extend 的集合声明的表，按执行顺序（领域按运行顺序、被依赖的领域在前，领域内按声明顺序），也就是运行后校验的那些表，不含历史表 `FORGE_MIGRATION_TABLE`。它先做与 `run_product_migrations` 相同的集合检查，集合组装错误时返回同一个 `ForgeMigrationsAssemblyError`，不访问数据库。这样 Forge 新版本加的表会自动出现在列表里，工具不用跟着改。

```rust
let forge = product_migration::forge_migrations();
// 产品自己的表在前，Forge 的表按执行顺序接在后面
let copy_order: Vec<&str> = PRODUCT_TABLES.iter().copied().chain(forge.tables()?).collect();
```

条目规则：

- 每条都建出表的最终形状和全部索引，**每一步**都幂等：表用 `IF NOT EXISTS`，索引按名称检查。MySQL 没有事务性 DDL，中途失败后整条从头重跑。`down` 删除表，只给本地开发用。
- 只做扩张（expand-only），按滚动部署安全的标准编写：只会新增表、nullable 或带默认值的列和索引。删除、改名、收窄类型、无默认值的 `NOT NULL` 走 expand/contract，跨两个版本完成。**滚动部署的支持范围**：Forge 发布 1.0 正式版之后，才保证 Forge 条目可以滚动部署；产品则从它自己的首个正式版开始保证。在此之前，某次发版可能要求所有实例一起升级（采用 `aster_forge_` 表的这次就是），会在 release notes 里写明。
- 每个后端行为一致。Forge 创建的每个标识符（表、列、索引、约束、PostgreSQL 自动生成的 `<表>_pkey` 和 `<表>_id_seq`）都不超过 PostgreSQL 的 63 字节，也就满足 MySQL 的 64；名称按长度选定，不依赖截断。表名（连同 `<表>_pkey`）、前缀和条目的索引名在编译期检查（`ForgeTableName`、`ForgeIndex`）；构造器运行时才生成的列名和 PostgreSQL 按列派生的名称（`<表>_<列>_seq` 等）由单元测试检查（`testing::assert_forge_identifiers`）。
- 每个追加条目的 Forge 发版都会在 CHANGELOG 的 **Migrations** 中写明。Forge 在 1.0 把自己的列表压成一个 baseline，规则与产品相同：更早的历史按 unknown 拒绝。
- schema 检查是启动预检：`run_product_migrations`（或只读写的组件用 `SchemaPreflight`）校验每个已 extend 领域的表和列，一次报全缺口，返回 `ForgeReady`；每个领域 store 都是 `ForgeStore`，再用 `S::connect(&ready, ())` / `S::connect(&ready, config)` 构造（如 `RuntimeLeaseDbStore::connect(&ready, ())`），领域没有被校验时在构造这一步失败。表或列缺失因此在启动时暴露，store 的方法里不检查 schema，也没有首次操作时才返回的 `SchemaOutdated` 这类错误。

### 采用：从旧的无前缀表导入（`legacy`）

采用 `aster_forge_` 表之前，产品在自己的 migration 里用 Forge 导出的 builder 建过无前缀的表（`runtime_leases`、`scheduled_tasks`、`mail_outbox`、`audit_logs`、`system_config`）。外部认证的旧表（`external_auth_identities`、`external_auth_login_flows`、`external_auth_email_verification_flows`）是产品自己建的，没有冻结的 builder，只有导入：`aster_forge_auth::external::store::legacy::identities().run(manager)` 导入身份，两张流程表用 `login_flows()` / `pending_flows()` 的 `discard(manager)` 删除，见 [aster_forge_external_auth](/crates/aster_forge_external_auth/)。验证 token、冷却和 MFA 表没有导入路径：产品的旧 token 在接入时丢弃，TOTP 因子用 `aster_forge_auth::mfa::TotpImport` 导入，见 [aster_forge_auth](/crates/aster_forge_auth/)。这些 migration 已经发布，不能修改行为。

- **冻结的旧 builder**：拥有每张表的领域 crate 的 `legacy` 模块（`aster_forge_audit::legacy`、`aster_forge_mail::legacy`、`aster_forge_tasks::legacy`、`aster_forge_runtime::legacy`、`aster_forge_config::system::legacy`）原样保留这些 builder、表名、索引名和列名常量（SQL 在每个后端上逐字节由测试钉住）。它们只有两个用途：产品**已发布**的 migration 继续生成原来的旧表（只把导入路径从 `aster_forge_db::` 改成该表的 `legacy` 模块，如 `aster_forge_config::system::legacy::`，SQL 完全相同），以及作为导入 helper 的源形状。新 migration 不得使用。本 crate 的 `legacy` 只留共用的导入机制 `LegacyImport`。
- **TODO(1.0) 删除**：产品把 migration 历史压成 baseline（AsterDrive 在 0.9.0 或 1.0.0，AsterYggdrasil 在 0.1.0）之后，没有已发布 migration 再引用旧形状，`legacy` 模块随之删除。
- **导入 migration**：每张旧表一条普通的产品 migration，追加在产品自己的列表末尾（它在 Forge migration 之后运行）：

```rust
async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
    aster_forge_audit::legacy::import().run(manager).await?;
    Ok(())
}
```

`aster_forge_audit::legacy::import()`、`aster_forge_mail::legacy::import()`、`aster_forge_tasks::legacy::import()`、`aster_forge_runtime::legacy::import()` 和 `aster_forge_config::system::legacy::import()` 给出每张表的列映射（`from_table(...)` 可改源表名）。领域 crate 用 `LegacyImport::new(legacy_table, target, columns, key)` 加 `.optional_columns(..)`、`.unique_keys(..)`、`.serial(..)`、`.derived_columns(..)`、`.parents(..)` 描述自己的映射。

Forge 表有、旧行没有的列用 `DerivedColumn { column, value }` 描述，导入在拷贝中从旧行算出它们，**从不修改旧表**：

- `DerivedValue::PrefixedText { prefix, from }`：`prefix` 加旧列 `from` 的文本（例如幂等键 `legacy:<id>`），由数据库在 `INSERT … SELECT` 里计算。它可以是唯一键的一部分：冲突检查在任何写入之前就比较它，已导入的行也必须带着同一个值。
- `DerivedValue::ComputedBytes { from, compute }`：数据库不能在所有后端上算出的值（SQLite 没有 SHA-256），由 `compute(&QueryResult)` 从旧行的 `from` 列算出。在拷贝事务里、插入之前对要插入的每一行算好（算失败就在任何写入之前拒绝），插入之后在同一事务里写入，所以没有已提交的行缺这个值。它不能是键，也不对中断后已导入的行做比较（它们在那次事务里已经写好）。需要单列整数主键。

`byte_limits(&[ByteLimit { column, max_bytes, named_by }])`：Forge 列存得下的最大字节数。`column` 和 `named_by` 必须是导入拷贝的列（可选列也算）或在 SQL 里派生的列（`Column`、`PrefixedText`），按拷贝写入的值量长度（派生列按派生出的值）；`named_by` 是给运维看的行名（例如 config 的 `key`）。旧表（PostgreSQL、SQLite 的 `text` 能存更长）里更长的值会让导入在任何修改之前失败，导入从不截断。调用方：`aster_forge_config::system::legacy::import()`（config 值，65 535 字节）。

列名按后端比较带引号标识符的规则比较，所有检查（旧表的列、派生列的查找）用同一个规则：PostgreSQL 逐字节比较（`"ACTION"` 和 `action` 是两列，旧表多出的大小写变体算作导入会丢掉的列）；SQLite 和 MySQL 忽略 ASCII 大小写（配置的 `USER_ID` 对应旧表的 `user_id`）。

`run(manager)` 的步骤：

1. **先检查，再修改**，失败时返回类型化的 `LegacyImportError`：
   - `ForgeTable`：源表名以 `aster_forge_` 开头（任何后端上都忽略 ASCII 大小写比较），也就是 `from_table` 指向了某张 Forge 表（本导入的目标或别的领域的表）。所有 Forge 表都带这个前缀，产品的旧表都不带，所以 `run` 和 `discard` 都在任何修改之前拒绝，否则导入后删源表就删掉了一张 Forge 表；
   - `TargetMissing`：Forge 没有先运行；
   - `ShapeMismatch { missing, unexpected }`：源表缺少映射的列，或有导入会丢掉的列（`missing` 用配置的拼写，`unexpected` 用旧表自己的拼写）；
   - `DuplicateKeys { key, values }`：旧表里有按字节比较重复的唯一键（Forge 的 key 列按字节比较；旧表丢了唯一索引或用了不按字节比较的 collation 时可能出现；`PrefixedText` 派生列按派生出的值比较），列出每个重复的值；
   - `Conflicts { key, rows }`：旧行在唯一键上（包括 `PrefixedText` 派生列）与 Forge 表中另一行冲突，或主键相同而内容（含派生的文本）不同；
   - `MissingParents { legacy_table, column, parent_table, ids }`：Forge 表的外键（`ParentKey { column, table, parent_column }`，`column` 可以是 `DerivedValue::Column` 派生列，只支持整数键）指向的父行还不存在，按升序列出每个缺失的父 id（父表不存在时全部缺失）。导入顺序错了（例如外部身份先于账号导入）时在任何修改之前点名，而不是在 PostgreSQL、MySQL 上插到第一行才报原始的外键错误，或在 SQLite 上等到产品 migration 全部跑完检查外键时才失败；
   - `UnmappedByteLimit { column }`：某个 `ByteLimit` 的 `column` 或 `named_by` 既不是拷贝的列也不是 SQL 派生的列（领域 crate 的导入写错了）；
   - `TooLong { column, named_by, max_bytes, values }`：旧值超过 `ByteLimit`，按 `named_by` 排序列出每一行的名字和字节数（`OversizedValue { row, bytes }`），消息里写明上限并让运维在旧表里改短后重跑 migration；消息里不含值本身。
2. **一个事务内、服务端** `INSERT … SELECT`（行不经过应用；只有 `ComputedBytes` 要读的列经过）：先算好 `ComputedBytes` 的值，插入主键还不在 Forge 表里的旧行，再写入算好的值。同一事务内核对插入数 = 应缺数、且每条旧行都已存在，否则回滚（`CountMismatch` / `Incomplete`）。PostgreSQL 上把主键序列推到导入的 id 之后。
3. **最后才删除旧表**。MySQL 上这是非事务 DDL，所以只在全部核对通过之后执行。
4. **幂等**：
   - 完成后重跑，发现没有旧表（`NoLegacyTable`）；
   - 在复制和删除之间中断后重跑，发现行都已存在，只删表（`Imported { inserted: 0, already_present }`）。

全新安装时，旧 migration 建出空表，导入什么也不搬，直接删掉它们。短期状态（租约、登录流程、待用 token）不导入：用 `discard(manager)` 只删除旧表。`runtime_leases` 推荐 discard。错误可直接 `?` 成 `DbErr`：语句失败（`LegacyImportError::Database(DriverError)`）交回驱动原本的 `DbErr`，其他拒绝变成 `DbErr::Migration`。

采用版本需要硬切换：旧实例读写旧表，新实例迁移之前必须全部停止。

## Cargo 接入

```toml
[dependencies]
aster_forge_db_migration = {
    git = "https://github.com/AsterCommunity/AsterForge",
    package = "aster_forge_db_migration",
}
```

feature `name-key` 加上 `NameKeyColumns`（名称键的预检和回填，见下文），依赖 `aster_forge_validation` 的同名 feature。

### 数据库后端

默认 feature 是三种数据库后端 `sqlite`、`postgres`、`mysql`，外加转发给 `aster_forge_db` 的 `rustls-aws-lc-rs`（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)「数据库后端」一节，#293）。

- **依赖这个 crate 的产品在这里选后端，只选一次**：每个后端 feature 同时开启 `aster_forge_db` 的同名 feature 和 sea-orm-migration 的 `sqlx-*`（sea-orm-migration 按后端编译它的表探测，缺了对应 feature 迁移就会失败，`get_current_schema` 甚至会 panic）。只用 SQLite 的产品写 `default-features = false, features = ["sqlite"]`。
- **只在 `aster_forge_db` 上开后端会编译失败**：`aster_forge_db` 通过 Cargo 的 `links` 元数据公布编进的后端，这个 crate 的 build script 发现 `aster_forge_db` 有而自己没有的后端时报错：

  ```text
  error: aster_forge_db_migration@…: aster_forge_db compiles the `postgres` database backend but
  aster_forge_db_migration does not, so migrations on `postgres` would fail: select the database
  backends on aster_forge_db_migration (enable its `postgres` feature, which forwards to
  aster_forge_db) rather than on aster_forge_db; find the edge with
  `cargo tree -e features -i aster_forge_db`
  ```

- 一个后端都不开也能编译；数据库 URL 在配置校验时被 `DbConfigProblem::BackendNotCompiled` 拒绝。没编进的后端的连接交给 `with_migration_lock` 时，返回 `MigrationLockError::UnsupportedBackend { backend }`。
- 领域 crate 依赖这个 crate 时 `default-features = false`，不开后端；它们的测试在 dev-dependencies 里像产品一样选后端。

**已知上游限制**：sea-orm-migration 2.0.4 依赖 sea-orm 时没有写 `default-features = false`，所以任何带这个 crate 的构建都会带上 sea-orm 的默认 feature（`with-json`、`with-uuid`、`with-time`、`with-rust_decimal`、`stream`、`sqlite-use-returning-for-3_35`）和 `schema-sync`（sea-schema）。实测多 14 个 crate、每个二进制大 0.18 到 0.39 MB；行为上的影响只有 SQLite 的 `RETURNING`，而 `aster_forge_db` 的 `sqlite` feature 已经显式开启它，有没有 migration 都一样。Forge 不用 `[patch]` 绕过：`[patch]` 只对 Forge 自己的 workspace 生效，测试会和产品构建不一致。

## Migration 并发协调

产品统一用 `run_product_migrations`（见上文），它在同一个锁内先跑 Forge 再跑产品 migration：

```rust
let options = aster_forge_db_migration::MigrationLockOptions::new(
    "aster_product:database_migrations",
);
let ready = aster_forge_db_migration::run_product_migrations::<migration::Migrator>(
    writer_db,
    migration::forge_migrations(),
    &options,
    clock.clone(),
)
.await?;
```

自行协调迁移的高级场景用 `with_migration_lock`：它只持有同一把锁并运行传入的 callback，不跑 Forge 的 migration，也不返回 `ForgeReady`。需要自行检查历史 migration 的产品，保留本地策略并传入 callback（callback 里必须先运行 Forge 的迁移；产品仍应优先使用 `run_product_migrations`）：

```rust
aster_forge_db_migration::with_migration_lock(writer_db, &options, |connection| {
    Box::pin(apply_supported_product_migrations(connection))
})
.await?;
```

PostgreSQL 使用私有单连接 pool 的 session advisory lock。等待时通过 `pg_try_advisory_lock` 每 25ms 重试，最多等满 `lock_timeout_seconds`，超时返回 `MigrationLockError::Timeout`；每次语句都在 autocommit 下结束，不在等待事务内保留 snapshot，避免与另一个实例的 `CREATE INDEX CONCURRENTLY` 形成等待环。session 锁与相同 key 的旧 transaction advisory lock 互斥，保留跨版本锁域。

默认 PostgreSQL callback 仍在事务内执行，失败时回滚。如果 migrator 包含并发建索引或需要每批独立提交的回填，显式关闭外层事务：

```rust
let options = aster_forge_db_migration::MigrationLockOptions::new("aster_product:database_migrations")
    .without_postgres_transaction();
```

此时 SeaORM 仍按每个 migration 的 `use_transaction` 决定内部事务。产品必须让非事务 migration 可恢复、可重试，并处理 PostgreSQL 并发建索引失败留下的 invalid index。

PostgreSQL 在成功、错误或取消时关闭私有 session，释放 session lock，不把带锁连接放回产品 writer pool。MySQL 在同一条连接上执行 `GET_LOCK` 和 `RELEASE_LOCK`。SQLite 用 `BEGIN IMMEDIATE` 开始 callback 的事务：数据库写锁就是 migration 锁，另一个进程在 busy timeout 内等待它。

锁标识是持久化部署契约。已经有 migration lock 的产品接入时必须保留原 PostgreSQL advisory key 和 MySQL namespace，避免滚动升级期间新旧实例使用不同锁：

```rust
let options = aster_forge_db_migration::MigrationLockOptions::new(
    "aster_product:database_migrations",
)
.with_postgres_advisory_key(EXISTING_PRODUCT_LOCK_KEY)
.with_lock_timeout_seconds(300);
```

MySQL namespace 必须为 1 到 64 字节且不得包含 NUL。timeout 必须能转换为有符号 64 位整数。非法配置在访问数据库前返回 `MigrationLockError::InvalidOptions(MigrationLockOptionsProblem)`（`NamespaceLength`、`NamespaceContainsNul`、`LockTimeoutOutOfRange`）。

## Schema helper

Migration 专用 helper 由 crate 直接导出：

```rust
aster_forge_db_migration::drop_index_if_exists(
    manager.get_connection(),
    "background_tasks",
    "idx_background_tasks_due",
)
.await?;

manager
    .create_table(
        Table::create()
            .table(Example::Table)
            .col(aster_forge_db_migration::big_integer_primary_key(Example::Id))
            .col(
                aster_forge_db_migration::utc_date_time_column(
                    manager,
                    Example::CreatedAt,
                )
                .not_null(),
            )
            .to_owned(),
    )
    .await?;
```

`big_integer_primary_key` 统一构建 signed 64-bit、非空、自增主键。`utc_date_time_column` 在 MySQL 使用 `datetime(6)`，在 PostgreSQL 和 SQLite 使用 SeaORM 对应的带时区时间表示。

`json_text_column_for_final_schema` 会避开 MySQL 不兼容的 TEXT 默认值，同时在 PostgreSQL 和 SQLite 上保留 `{}` 默认值。先加 nullable 列、完成数据回填、再收紧 `NOT NULL` 的分阶段 migration，第一步用 `ddl::large_text(backend, name)`（默认可空；原来的 `nullable_json_text_column_for_backfill` 已删除，#713）。两者都属于大文本尺寸档：MySQL 上是 `mediumtext`（16,777,215 字节；`text` 只有 65,535 字节，strict 模式下超长直接拒绝整条语句），其他后端是 `text`。#713 之前已发布的 migration 用它们建出的列在 MySQL 上仍是 `text`，产品需要自己的 migration 把它们升上来。

### 文本列的尺寸档（#713）

Forge 的 migration entry 用 `ddl` 里的 helper 建文本列，每个 helper 写明各后端的上限：

| helper | MySQL | PostgreSQL | SQLite |
| --- | --- | --- | --- |
| `ddl::binary_key(backend, column, n)`，参与比较的键 | `varchar(n)`，n 个字符，按字节比较 | `varchar(n)`，n 个字符，`"C"` | 不强制 |
| `ddl::short_text(column, n)`，自由文本 | `varchar(n)`，n 个字符（`utf8mb4` 下 n ≤ 16,383；一行所有 `varchar` 共享 65,535 字节，每列按 4n 字节计） | `varchar(n)`，n 个字符 | 不强制 |
| `ddl::large_text(backend, column)`，自由文本和 JSON | `mediumtext`，16,777,215 字节 | `text`，1 GB | `text`，1,000,000,000 字节 |

MySQL strict 模式拒绝超过列上限的值（不会截断），PostgreSQL 的任何文本列都拒绝 NUL。所以 store 写自由文本一律经过 `aster_forge_utils::text::FreeText`（NUL 换成 U+FFFD，按字符或字节在字符边界截断），把产品的大 payload 写进 large 列之前按文档上限用类型化错误拒绝。schema 校验里 `EntityTable::large_text(column)` 声明 migration 用 `large_text` 建的列（实体只能写 `Text`）。

`drop_index_if_exists` 在 PostgreSQL 和 SQLite 使用原生 `IF EXISTS`；MySQL 会先查询 `information_schema.statistics`。`rename_mysql_index_if_exists` 仅用于 MySQL，并在源索引不存在或目标索引已经存在时保持幂等。

## 已有列改成逐字节比较（`ByteExactColumns`）

MySQL 的默认排序规则 `utf8mb4_0900_ai_ci` 忽略大小写和重音，SQLite（`BINARY`）和 PostgreSQL（确定性的默认排序规则）按字节比较，所以同一个产品在 MySQL 上会把 `a.txt` 和 `A.txt` 当成重复、让令牌按大小写不敏感地匹配（#468）。新列用 `ddl::binary_key`；已有的列由产品 migration 交给这个 helper：

```rust
use aster_forge_db_migration::ByteExactColumns;

let prepared = ByteExactColumns::new()
    .table("shares", &["token"])
    .table("files", &["name"])
    .prepare(manager)
    .await?;
prepared.apply(manager).await?;
```

- `prepare` 不改任何东西：检查名称，在每种数据库上确认表和列存在（产品的 SQLite 测试也能发现拼错），在 MySQL 上读 catalog。已经是 `utf8mb4_0900_bin` 的列跳过，所以重跑是空操作；其余的列必须是 `utf8mb4` 的 `char`、`varchar` 或 `text` 列、不在任何外键的任一侧，所在 `FULLTEXT` 索引的其他列也要一起声明或已经逐字节比较。否则返回 `ByteExactColumnsError::Unsupported { table, column, problem }`（`NotAString`、`NotUtf8mb4`、`ForeignKey`、`FulltextPartner`、`DefinitionUnreadable`：会话的 `sql_mode` 有 `ANSI_QUOTES` 或关了 `sql_quote_show_create`，`SHOW CREATE TABLE` 不用反引号）。外键两侧必须同一个排序规则，单改一侧会失败，所以外键列由产品自己处理。
- `apply` 每张表一条 `ALTER TABLE ... MODIFY COLUMN`。列定义取自 `SHOW CREATE TABLE`，只替换字符集和排序规则，长度、可空性、默认值、注释、生成列表达式和 invisible 原样保留，`MODIFY` 也保留索引。返回改了多少列；在 SQLite 和 PostgreSQL 上什么都不做。
- 永远是 `utf8mb4_0900_bin`，不是 `utf8mb4_bin`：后者 `PAD SPACE`，会让默认排序规则下不同的 `"a"` 和 `"a "` 在唯一索引里冲突，`ALTER` 失败。
- **中断**：MySQL 的 DDL 每条语句是原子的、不能回滚。中断后前面的表已改完，后面的表原样，重跑会补完。
- **对查询的影响**：这些列上的 `=`、`IN`、`LIKE`、`ORDER BY` 和唯一索引按字节比较，`FULLTEXT` 的 `MATCH` 也变成区分大小写。已经改过的列和还是 `_ai_ci` 的列比较（`JOIN`、`IN (SELECT ...)`）时，MySQL 按 `_bin` 那一侧比较、不报错，所以这类比较也悄悄变成按字节。需要不区分大小写的搜索要比较折叠后的形式（`LOWER(column) LIKE ?` 配上小写的模式，或者 `aster_forge_validation::name_key` 这样的键列）。
- **锁表时间**：改索引列的排序规则会重建表（`ALGORITHM=COPY`），整个复制期间写入都要等待。各表在同一个 migration 里依次 `ALTER`，所以升级要等所有列出的表加起来的时间，按总量规划停机。
- **MariaDB** 不支持（#174）：版本号和 MySQL 的不可比，全新 migration 在它上面会中途失败，Forge 只支持 MySQL。它的 `utf8mb4_0900_bin` 从 11.4.5 起才有（10.11 没有），而且到 11.4.7 和 11.8.2 之前是补空格（`PAD SPACE`）的别名（MDEV-36361）。
- **PostgreSQL** 不改：它的默认排序规则是确定性的，等值比较本来就按字节；产品列的排序（`ORDER BY`）跟随数据库的 locale，这由产品决定（比如文件列表按用户语言排序）。

`testing::assert_byte_exact_keys(db, allowed)`（feature `test-support`）是对应的检查：在 MySQL 上列出产品表里所有唯一索引和主键中还不是 `utf8mb4_0900_bin` 的字符串列（`char`、`varchar`、`text` 系列；`enum`、`set` 不算），`allowed` 里显式列出的 `(表, 列)` 除外；`allowed` 里已经不是这种列的条目也报错，所以清单只会变短。Forge 自己的表（`aster_forge_*`）和 SeaORM 的 `seaql_migrations` 不在检查范围。在 SQLite 和 PostgreSQL 上什么都不做。产品在 MySQL 的 schema 测试里调用它，新加的键列就不会意外地按默认排序规则比较。

## 名称键回填（`NameKeyColumns`）

feature `name-key`（#474）。`aster_forge_validation::name_key` 的名称键让名称在同一作用域内不区分大小写和 Unicode 形式地唯一。已有数据的产品分三步接入，第 1 步在预检钩子里，第 2、3 步在产品自己的迁移里：

1. **预检**（产品的升级预检钩子里，见产品规则 9，在任何 Forge 条目和产品 migration 之前）：`NameKeyColumns::check(&PreflightConnection)` 读出每一行、计算键，同一作用域里有共享键的行就返回 `Ok(Some(NameKeyRefusal))`，列出每一组（表、作用域取值、id、存储的名称）；产品把它 `push` 进预检的 `PreflightRefusal`。不需要键列，不做任何改动，不自动改名：管理员改掉列出的行后重新启动，用什么工具改由产品自己的文案说明。
2. **加列并回填**：`ddl::name_key("name_key").null()` 加一个可空的 16 字节列（MySQL `binary(16)`、PostgreSQL `bytea`、SQLite `blob(16)`，和 `NameKey` 的 sea-orm 列类型一致），然后 `NameKeyColumns::fill`。它在一个事务里挡住写入（PostgreSQL `LOCK TABLE ... IN SHARE ROW EXCLUSIVE MODE`，MySQL 逐行 `FOR UPDATE`，SQLite `BEGIN IMMEDIATE`），再检查一遍，只写和存储值不同的键；每条语句按 `bind_limit` 能容纳的行数，用 `VALUES` 列表按 id 关联更新（id 列需要索引；MySQL 需要 8.0.19 以上的行构造器）。拒绝或语句失败都整体回滚。重复运行不写任何东西，折叠版本变化后也用它重算键。
3. **收紧**：产品把键列改成 `NOT NULL`，用键替换唯一索引里的名称列。

```rust
use aster_forge_db_migration::{NameKeyColumns, NameKeyTable};
use sea_orm_migration::prelude::*;

/// AsterDrive：文件和文件夹名称在个人或团队空间的同一个文件夹里、在未删除的行之间唯一。
fn live_names() -> NameKeyColumns {
    let space_kind = Expr::case(Expr::col(Alias::new("team_id")).is_null(), 0).finally(1);
    let space = Expr::case(
        Expr::col(Alias::new("team_id")).is_null(),
        Expr::col(Alias::new("owner_user_id")),
    )
    .finally(Expr::col(Alias::new("team_id")));
    let live = Expr::case(Expr::col(Alias::new("deleted_at")).is_null(), 1).finally(Expr::null());
    NameKeyColumns::new()
        .table(
            NameKeyTable::new("files", "id", "name", "name_key")
                .scope(space_kind.clone())
                .scope(space.clone())
                .scope(Expr::col(Alias::new("folder_id")).if_null(0))
                .scope(live.clone()),
        )
        .table(
            NameKeyTable::new("folders", "id", "name", "name_key")
                .scope(space_kind)
                .scope(space)
                .scope(Expr::col(Alias::new("parent_id")).if_null(0))
                .scope(live),
        )
}
```

**作用域**就是键所在唯一索引里除键以外的表达式：整数列或整数表达式（`CASE`、`COALESCE`），以 `BIGINT`/`SIGNED`/`INTEGER` 读出。两行冲突当且仅当键相同、作用域每一项都相同且都不是 `NULL`；作用域里有 `NULL` 或名称为 `NULL` 的行不和任何行冲突，与唯一索引里 `NULL` 互不相等一致。没有作用域表达式时整张表是一个作用域（AsterYggdrasil 的玩家名）。所有表放在同一次调用里，一次拒绝就列出全部冲突。

两个方法都按 id 分页读取（每页 10,000 行，所以 id 列要有索引），每行只保留键、id 和作用域取值：约 `32 + 8 × 作用域项数` 字节，`fill` 另外为每个需要改写的行记 32 字节；一百万行、四个作用域表达式约 64 MB，向量扩容时最多到两倍。名称只为冲突组里的行再读一次。

MySQL 上 `FOR UPDATE` 只锁读到的行：`fill` 的事务是 Forge 的写事务，以 `READ COMMITTED` 开启（#799），没有挡住插入的间隙锁，停机产品之外的写入者在 `fill` 期间仍能插入。所以和唯一索引建好之前的每一步一样，产品的实例必须停着。

作用域必须和产品之后建的唯一索引里除键以外的部分含义完全一致：这里写 `folder_id`、索引里写 `COALESCE(folder_id, 0)`，`check` 就会放过根目录下的重名，等 schema 已经改了才在建索引时失败。作用域表达式必须是整数；文本或小数表达式会被强制转换，可能把不同的作用域合并，拒绝时列出并不冲突的行。所以产品的迁移测试要在根目录、文件夹和回收站里都放重名的夹具，依次跑 `check`、`fill` 和自己的建索引语句，并期望在任何改动之前就被拒绝、列出全部。

同一次升级还要报告别的冲突时（比如转成小写后冲突的用户名），在同一个预检里每个检查都跑完、把每个拒绝都 `push` 进去，不要在第一个拒绝处停下（AsterYggdrasil#174）。`fill` 发现冲突时仍返回 `NameKeyColumnsError::Refused(NameKeyRefusal)`。

`fill` 之前不能建键的唯一索引；在那之前产品实例必须全部停止，旧实例写入的行没有键。

错误：`InvalidName`、`NoTables`、`DuplicateTable`、`DuplicateColumn`（任何数据库访问之前）；`TableMissing`、`ColumnMissing`（目录）；`IdNotUnique`（id 列有重复值，在读行之前）、`Refused`（行）；`Database`。`Display` 不含名称；产品 migration 用 `?` 转成 `DbErr` 时，完整报告（`RefusalReport`：每组的 id 和转义后的名称，最多 `REFUSAL_REPORT_LINES`（100）组、每组最多 20 行）写进 `DbErr::Migration`，只经由启动错误的 `operator_detail()` 给运维看。想给出路径而不是 id 的产品先匹配 `Refused` 自己组织报告。

## 搜索加速 helper

SQLite FTS5 同步、PostgreSQL trigram extension/index 和 MySQL ngram full-text builder 也属于 migration 机械层。产品只保留具体表名、字段名、索引名和 trigger 名：

```rust
let config = aster_forge_db_migration::SqliteFtsConfig {
    virtual_table: "documents_search_fts",
    source_table: "documents",
    columns: &["name", "description"],
    insert_trigger: "trg_documents_search_fts_ai",
    delete_trigger: "trg_documents_search_fts_ad",
    update_trigger: "trg_documents_search_fts_au",
};
aster_forge_db_migration::create_sqlite_fts(manager, &[config]).await?;
// down: aster_forge_db_migration::drop_sqlite_fts(manager, &[config]).await?;
```

`create_sqlite_fts` 只接受 SQLite 连接（别的后端在探测之前按类型拒绝，返回 `DbErr::Migration`），先用一条查询（`sqlite_compileoption_used('ENABLE_FTS5')` 和 `sqlite_version()`）确认这个
SQLite 有 FTS5 和它的 `trigram` 分词器（3.34.0 起），缺了就在执行任何语句之前返回 `DbErr::Migration`，写明缺什么、
怎么办（#611）；然后建虚表、从源表回填、加同步 trigger，以源表的 `id` 列作为 FTS `rowid`（以其他列为键的版本没有产品在用，
#611 删掉了，真有需要时再加）。`drop_sqlite_fts` 反过来删 trigger 和虚表。语句失败时返回驱动的原始 `DbErr`，带着分类，
不改写成字符串，也不附加提示文本（原来的 `execute_sqlite_statements(manager, statements, context)` 和两个生成语句的函数
不再公开）。探测读的是编译选项，所以有两个限制：FTS5 以可加载扩展或静态注册的方式提供、而不是编译时
`SQLITE_ENABLE_FTS5` 的 SQLite 会被拒绝；用 `SQLITE_OMIT_COMPILEOPTION_DIAGS` 编译的 SQLite 在探测时返回驱动原样的
“no such function” 错误。Forge 打包的 SQLite（`libsqlite3-sys` 的 `bundled`）带 `SQLITE_ENABLE_FTS5`。

生成 raw SQL 的 builder 会拒绝空字段列表，以及不是 plain identifier 的名称（`is_plain_identifier`：ASCII 字母、数字和下划线，不以数字开头，1 到 63 字节），避免把不受约束的字符串直接拼入 migration SQL。

## 错误边界

`with_migration_lock` 返回 `MigrationLockError`：

| 变体 | 含义 |
| --- | --- |
| `InvalidOptions(MigrationLockOptionsProblem)` | 选项不合法，没有访问数据库 |
| `UnsupportedBackend { backend }` | 这个构建没有该后端的迁移锁 |
| `Timeout` | 另一个实例在整个等待时间内持有迁移锁 |
| `NotHeld` | MySQL `RELEASE_LOCK` 发现锁不属于迁移会话 |
| `UnexpectedResult { step }` | 锁查询没有返回行、返回 `NULL` 或类型不对 |
| `Database(DriverError)` | 连接锁会话、锁语句、开启迁移事务失败 |
| `CommitRolledBack(DbError)` | 提交迁移事务失败，且已确认没有提交（死锁、序列化失败、PostgreSQL/SQLite 在 COMMIT 检查的完整性约束、PostgreSQL 探测到事务已中止或 COMMIT 从未发出） |
| `CommitOutcomeUnknown(DbError)` | 提交迁移事务失败且没有证据证明服务端回滚，迁移可能已经生效；重启后以迁移历史为准再决定是否重跑 |
| `Migration(DriverError)` | callback 失败；`driver()` 是 callback 原样返回的 `DbErr` |

Callback 失败时回滚失败只记日志，返回的仍是 callback 的错误。Callback 与 MySQL lock release 同时失败时返回 callback 的错误，release 失败记 warn 日志；随后关闭专用会话会释放锁。这些错误由产品启动边界映射成产品日志或退出错误，不使用文本匹配。

产品不需要再包一层只做透传的 migration helper。只有注入稳定 lock key、选择 migration history 分支、记录产品指标或映射产品启动错误时，才保留产品侧 adapter。

## 测试

```bash
cargo test -p aster_forge_db_migration --lib
# 容器测试（PostgreSQL、MySQL，需要 Docker）都在测试专用 feature `database-container-tests` 后面，
# 由 Cargo.toml 里声明的 `containers` 测试集运行（RFC 0002）：
uv run scripts/ci/crate-test-plan.py --run aster_forge_db_migration containers
# NameKeyColumns（feature `name-key`）在三种数据库上：
uv run scripts/ci/crate-test-plan.py --run aster_forge_db_migration name-key
cargo clippy -p aster_forge_db_migration --all-targets --all-features -- -D warnings
# 后端 feature（#293）：单一后端和无后端的测试与 Clippy、隔离构建，以及 `links` 检查的 fixture 构建：
uv run scripts/ci/crate-test-plan.py --run aster_forge_db_migration backend-sqlite backend-postgres backend-mysql backend-none
uv run scripts/ci/crate-test-plan.py --run aster_forge_db_migration backend-links
```

打开 SQLite 的单元测试都标了 `#[cfg(feature = "sqlite")]`，用 SQLite 的集成测试 target 在 `required-features` 里带 `sqlite`；容器套件也在 SQLite 上跑同样的用例，所以 `database-container-tests` 带上 `sqlite`。不需要数据库的单元测试在每种构建里都跑。隐式的 `feature-tests` 逐个 feature 配置单独跑 `cargo test -p`，没有别的 workspace 成员替它补 feature。

单元测试覆盖配置边界、SQLite commit/rollback、跨数据库 SQL 生成、索引幂等行为和非法 identifier。容器测试使用真实 PostgreSQL 与 MySQL，验证相同 namespace 的并发串行化，以及 callback 失败后锁可以继续获取。产品仓库仍需通过本地 Cargo patch 保留 migration history、fresh database 和滚动升级兼容测试。

## 标识符与 SQL 语句边界

extension 名称作为单个双引号 PostgreSQL identifier 输出；索引名称按目标数据库转义内嵌引号，包含公开 PostgreSQL index builders。PostgreSQL helper 允许合法带引号、连字符或非 ASCII 的名称，不把名称当作 SQL 片段。`rename_mysql_index_if_exists` 的表名和新旧索引名则只接受 plain identifier，其他名称会被拒绝。

名称检查和拒绝报告各只有一份实现（#514）：`is_plain_identifier` 是 `ByteExactColumns`、`NameKeyColumns`、索引和搜索 helper 共用的名称规则，领域 crate 自己的导入有额外规则（比如只收小写）时写成 `is_plain_identifier(name) && 额外规则`，不另写一份检查。`RefusalReport` 是拒绝写进 `DbErr::Migration` 的报告：错误的摘要，然后每个被拒绝的项一行，最多 `REFUSAL_REPORT_LINES` 行，再写还有多少；项里的换行等控制字符会被转义，存储的值伪造不了一行。产品继续拥有 migration 清单和名称来源；`create_sqlite_fts` / `drop_sqlite_fts` 只执行自己从 `SqliteFtsConfig` 生成、名称已校验的 SQL，不执行调用方的 SQL。
