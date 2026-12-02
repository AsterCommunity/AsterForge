---
title: "RFC 0001：Crate 分层与领域自有表"
---

| 字段 | 值 |
| --- | --- |
| 编号 | RFC 0001 |
| 状态 | 已接受（2026-12-03） |
| 日期 | 2026-12-03 |
| 跟踪 issue | [#178](https://github.com/AsterCommunity/AsterForge/issues/178) |
| 相关 | #110、#165、#170、#172、#175、#177 |

## 摘要

1. **分层**：每个 crate 属于 L0–L3 中的某一层。依赖只能指向更低的层。同层依赖必须逐条登记。optional 依赖照样计入，dev-dependency 不计入。CI 用 `cargo metadata` 强制检查。
2. **领域自有表**：`aster_forge_db` 和 `aster_forge_db_migration` 只提供机制，不认识任何具体的表。每张 Forge 表连同它的 entity、store/facade、迁移条目、旧表导入和容器测试，都放在拥有它的那个 crate 里，用显式的 `store` 和 `migrations` feature 开启。产品启动时显式传入各领域的迁移条目，迁移历史仍然沿用 #170 的独立 `aster_forge_migrations` 表。

## 背景：问题出在 crate 边界

最近反复遇到的结构性问题，最后都追到同一个原因：**一个领域的东西散在三个 crate 里，底层 crate 又反过来依赖领域 crate。**

以 audit 为例：

| 部分 | 现在的位置 |
| --- | --- |
| entity、store、CSV 导出的查询 | `aster_forge_db` 的 `audit_log` 模块（feature `audit-log`） |
| 建表迁移 | `aster_forge_db_migration` 的 `m20261202_000103_audit_logs`（feature `audit-log`） |
| 写入器、CSV 编码 | `aster_forge_audit` |

mail outbox、scheduled task、runtime lease、system config 都是同样的拆法。由此带来的问题：

- **底层往上依赖**：`aster_forge_db` 以 optional 的方式依赖 `aster_forge_mail`、`aster_forge_tasks`、`aster_forge_config`、`aster_forge_runtime`，还非 optional 地依赖 `aster_forge_metrics`。可 `aster_forge_audit` 又依赖 `aster_forge_db`。同样是领域 crate，有的在 db 下面，有的在 db 上面，方向不一致。
- **feature 两边镜像**：`db` 和 `db_migration` 各维护一套同样的表级 feature（`audit-log`、`mail-outbox`、`mail-outbox-native-tls`、`scheduled-task`、`system-config`）。
- **测试没有合适的位置**：用到真实 Forge 表的容器测试，需要同时有 store（在 `db`）和真实的 DDL（在 `db_migration`）。放进 `db` 就得让 `db` dev 依赖 `db_migration`，形成环；用 entity 建表在 MySQL 上又是错的（#177）；最后只能挪进 `db_migration`，那其实是在给边界问题打补丁。
- **PR 变大**：改一个领域要同时动三四个 crate。#165 就同时改了 `db`、`db_migration`、`audit`、`mail`。
- **facade-only 只靠约定**：entity 放在 `db` 里，"产品只能通过 facade 访问"就只能写进文档、靠 review 守住。

**不能直接把表搬过去，要先定好分层。** Cargo 遇到依赖环会直接报错，**哪怕环只经过一个 optional 依赖、而且对应的 feature 根本没开启**（已用最小 workspace 验证：`cyclic package dependency`）。现在 `db → metrics → config`，并且 `metrics` 以 optional 的方式依赖 `runtime`。如果直接让 `config` 拥有 system_config 表、让 `runtime` 拥有租约表，就会形成 `config → db → metrics → config` 和 `runtime → db → metrics → runtime` 两个环。必须先确定谁在下、谁在上。

## 分层规则

| 层 | 定位 |
| --- | --- |
| **L0 原语** | 不认识任何其他 Forge 基础设施。只能依赖 L0。`db`、`db_migration` 也在这一层：只提供机制，不认识任何表。 |
| **L1 基础设施** | 建在 L0 之上的运行时机制，可以拥有自己的表（通过 `store` / `migrations` feature）。 |
| **L2 领域** | 与产品无关的领域能力，可以拥有自己的表。 |
| **L3 组合** | 把多个领域组合起来的 kernel 和 adapter。 |
| 测试支持 | 不分层，只能作为 dev-dependency 使用（`aster_forge_test`）。 |

1. **依赖只能指向更低的层。**
2. **同层依赖必须登记**：L1 内部天然有依赖（例如 `tasks → runtime`），允许，但每一条都要写进本文和对应 crate 的元数据。没有登记的同层依赖一律报错。
3. **optional 依赖计入**，因为 Cargo 判断环时也把它们算在内；**dev-dependency 不计入**。
4. **机械强制**：每个 crate 在 `Cargo.toml` 中声明

   ```toml
   [package.metadata.aster-forge]
   layer = "L1"
   same-layer-deps = ["aster_forge_config", "aster_forge_runtime"]
   ```

   `scripts/ci/check-crate-layers.py` 读取 `cargo metadata`，以下任一情况报错：依赖指向更高的层；同层依赖没有登记；crate 没有声明层。脚本只比较元数据，不解析任何源码。

## 分层表

"现在的依赖"只列 workspace 内部的普通依赖（`?` 表示 optional），dev-dependency 不在其中。

### L0 原语

| Crate | 职责 | 现在的依赖 | 目标 |
| --- | --- | --- | --- |
| `aster_forge_utils` | 通用小工具 | — | 不变 |
| `aster_forge_api` | API 响应、分页类型 | — | 不变 |
| `aster_forge_api_docs_macros` | OpenAPI 属性宏 | — | 不变 |
| `aster_forge_macros` | 字符串协议枚举宏 | — | 不变 |
| `aster_forge_config_macros` | 配置 section 校验 derive | — | 不变 |
| `aster_forge_alloc` | 分配器统计 | — | 不变 |
| `aster_forge_crypto` | 密码哈希、摘要、密文信封 | — | 不变 |
| `aster_forge_validation` | 输入校验与规范化 | — | 不变 |
| `aster_forge_http` | 出站 HTTP 客户端机制 | — | 不变 |
| `aster_forge_xml` | 有界 XML 解析 | `utils` | 不变 |
| `aster_forge_process` | 有界子进程执行 | — | 不变 |
| `aster_forge_panic` | panic 报告 | — | 不变 |
| `aster_forge_storage_core` | 与驱动无关的存储工具 | — | 不变 |
| `aster_forge_file_classification` | 扩展名与文件分类 | — | 不变 |
| `aster_forge_cloud_files_core` | 云文件 portable 核心 | — | 不变 |
| `aster_forge_db` | 连接、重试、分页、搜索、排序、事务原语、行锁、`ForgeStore` 机制、pause point | `api`、`config?`、`mail?`、`metrics`、`runtime?`、`tasks?`、`utils` | 只依赖 `api`、`utils`；**不再有任何表** |
| `aster_forge_db_migration` | 迁移执行器、独立历史表、迁移锁、DDL 辅助、导入机制 | `db` | 只依赖 `db`；**不再有任何表或表级 feature** |

### L1 基础设施

| Crate | 职责 | 现在的依赖 | 拥有的表 | 已登记的同层依赖 |
| --- | --- | --- | --- | --- |
| `aster_forge_events` | 瞬时事件传输 | `utils` | — | — |
| `aster_forge_config` | 运行时配置机制 | `config_macros`、`events`、`utils` | `aster_forge_system_config` | `events` |
| `aster_forge_runtime` | 进程/运行时原语、组件、租约 | `utils` | `aster_forge_runtime_leases` | — |
| `aster_forge_tasks` | 后台任务机制 | `config?`、`runtime?`、`utils` | `aster_forge_scheduled_tasks` | `config`、`runtime` |
| `aster_forge_cache` | 缓存抽象与后端 | `config`、`runtime?`、`utils?` | — | `config`、`runtime` |
| `aster_forge_metrics` | 指标 recorder 与注册 | `alloc?`、`config`、`crypto?`、`http?`、`runtime?` | — | `config`、`runtime` |
| `aster_forge_observability` | HTTP 可观测端点 | `metrics?` | — | `metrics` |
| `aster_forge_logging` | tracing 初始化 | `config` | — | `config` |

### L2 领域

| Crate | 职责 | 现在的依赖 | 拥有的表 |
| --- | --- | --- | --- |
| `aster_forge_audit` | 审计写入、导出 | `db?`、`mail?`、`runtime` | `aster_forge_audit_logs` |
| `aster_forge_mail` | 邮件发送、outbox 派发 | `runtime?`、`tasks?`、`utils`、`validation` | `aster_forge_mail_outbox` |
| `aster_forge_auth` | 会话、JWT、密码、登录退避 | `cache?`、`crypto?`、`validation?` | auth 重做的表（verification、cooldown），归属在 P6 开工前确定 |
| `aster_forge_external_auth` | 外部认证 provider 驱动 | `crypto`、`http?`、`utils`、`validation` | external auth 的表，归属在 P11 开工前确定 |
| `aster_forge_webdav` | WebDAV 协议引擎 | `utils`、`xml` | — |
| `aster_forge_cloud_files_linux` / `_windows` / `_macos_bridge` | 云文件平台适配 | `cloud_files_core` | — |

### L3 组合

| Crate | 职责 | 现在的依赖 |
| --- | --- | --- |
| `aster_forge_middleware` | HTTP 中间件与 Actix/Axum 适配 | `auth?`、`metrics?`、`utils` |
| 账号流程 kernel（计划中） | 激活、重置、邮箱变更、外部登录流程 | 由 auth 重做决定 |

### 测试支持

| Crate | 职责 | 现在的依赖 |
| --- | --- | --- |
| `aster_forge_test` | 测试容器与 fixture，只能作为 dev-dependency | `http?`、`utils` |

## 现有违规与修法

| 违规 | 修法 |
| --- | --- |
| `db`（L0）依赖 `mail?`、`tasks?`、`config?`、`runtime?`（L1/L2） | 这些依赖只为 db 里的表 store 服务。表搬到拥有它的 crate 之后，这些依赖一并删除。 |
| `db`（L0）依赖 `metrics`（L1） | 依赖倒置：查询指标的 trait 和 `DbQueryKind` 移进 `db`，由 `metrics` 在 `db` feature 下实现，或者由产品在启动时接入。`metrics → db` 是 L1 依赖 L0，方向正确。 |
| `db_migration` 认识所有 Forge 表 | 迁移条目搬到拥有表的 crate；`db_migration` 只保留执行器、历史表、锁、DDL 辅助和导入机制。 |
| `audit`（L2）依赖 `mail`（L2），没有登记 | 它只用到一个组件名常量 `MAIL_OUTBOX_COMPONENT`，用来声明关机顺序。改成由产品显式传入组件依赖，删掉这条依赖。 |

除上表外，现有依赖都符合分层规则。上面 L1 表中登记的同层依赖都是机制之间的正常依赖，予以保留。

## 领域自有表

### 每个领域 crate 的结构

```text
aster_forge_audit/
  src/store/        entity（crate 私有）、store/facade、schema 名字   ← feature `store`（依赖 aster_forge_db）
  src/migrations/   冻结的迁移条目、旧表导入                         ← feature `migrations`（依赖 aster_forge_db_migration）
  tests/            容器测试：用本 crate 的迁移建表，用本 crate 的 store 测试
```

- **`store`**：entity、row、store/facade 和 `ForgeStore` 实现。entity 是 crate 私有的，facade-only 由编译器保证。
- **`migrations`**：本领域的冻结迁移条目和旧表导入。只跑运行时的消费方不开这个 feature，依赖树里就不会出现 `db_migration` 和 `sea-orm-migration`，延续 12-02 的决定，由 CI 隔离检查强制。
- **容器测试放在领域 crate 里**：它同时依赖 `db` 和 `db_migration`，可以用自己的迁移条目建表、用自己的 store 测试。不需要依赖环，也不需要把测试挪到 `db_migration`（#177 的方案 A 只是过渡）。
- **schema 一致性测试**（迁移结果等于 entity 推导结果）每个领域各有一份，共用 `db_migration` 提供的测试辅助。

### 显式的迁移入口

做法和以前一样："产品在最后把 Forge 的迁移 extend 进来"，只是现在 extend 的是各领域的条目：

```rust
let forge = ForgeMigrations::new()
    .extend(aster_forge_runtime::migrations())
    .extend(aster_forge_audit::migrations())
    .extend(aster_forge_mail::migrations());

run_product_migrations::<Migrator>(&db, forge, &options).await?;
```

- **语义沿用 #170**：Forge 条目写入独立的 `aster_forge_migrations` 历史表，在迁移锁内先于产品迁移执行，执行完再校验。上面的 extend 只是收集条目，**不是**把它们追加到产品自己的 `seaql_migrations` 列表里。#170 之前"追加到产品列表末尾"的做法，会和产品已发布的表冲突，并且全新安装时的执行顺序也有问题，所以已经被替换掉了。
- **条目名带领域前缀**，例如 `audit/m20261204_000001_audit_logs`，在共享的历史表中保持全局唯一。
- **不允许跨领域依赖**：迁移条目之间不能有跨领域的外键或 DDL 依赖，所以不同领域 extend 的先后顺序不影响结果。同一个领域被 extend 两次时报错。
- **fail-fast**：历史表中有本次构建不认识的条目时（例如去掉了某个领域），启动失败，沿用 #170 的 `UnknownHistory`。
- **store 的构造同样显式**：`ForgeStores::new(db).add::<AuditLogDbStore>(()).finish().await?`，所有缺失项汇总在一个错误里报出。

### 表的归属

| 表 | 现在 | 目标 |
| --- | --- | --- |
| `aster_forge_runtime_leases` | `db` + `db_migration` | `aster_forge_runtime`（L1） |
| `aster_forge_scheduled_tasks` | `db` + `db_migration` | `aster_forge_tasks`（L1） |
| `aster_forge_system_config` | `db` + `db_migration` | `aster_forge_config`（L1），与 #172 合并处理 |
| `aster_forge_mail_outbox` | `db` + `db_migration` | `aster_forge_mail`（L2） |
| `aster_forge_audit_logs` | `db` + `db_migration` | `aster_forge_audit`（L2） |
| verification、cooldown、external auth | 尚未合并（auth 重做） | 直接写在拥有它的 crate 中 |

## 实施步骤

**时间窗口**：#170 之后的迁移条目还没有发版（release PR #168 尚未合并），现在改名、改归属不需要任何兼容处理。全部阶段在下一次 Forge 发版之前完成。

0. **本 RFC 与分层表定稿**（#178）。
1. **机制，不搬表**：
   - 给每个 crate 加上层的元数据和 `check-crate-layers.py`。当前违规先作为带 `TODO(RFC-0001)` 的例外登记，后续阶段逐项删除；
   - `db` 解除对 `metrics` 的依赖（依赖倒置）；
   - `db_migration` 接收显式的、带领域前缀的条目集合（`ForgeMigrations`）；
   - `ForgeStore` 机制（来自 #165）。
2. **试点 audit**（在 #165 合并之后）：表、store、迁移条目、旧表导入和测试全部搬进 `aster_forge_audit`，`audit → mail` 改为显式传入。
3. **其余领域**：`mail`、`tasks`、`runtime`、`config`（合并 #172）。删除 `db` 和 `db_migration` 中的表级 feature 与相关依赖，删除对应的例外登记。
4. **auth 重做**从 P6 开始，表直接写在拥有它的 crate 中。#177 的容器测试直接落进各领域 crate。

每个阶段一个或几个可以独立 review 的 PR，表的搬迁按机械搬迁处理（不改行为），以便 review。

## 与在途工作的关系

- **#165（mail/audit）**：先在现有边界上完成，它改的主要是行为。搬目录是机械工作，放在后面成本更低。
- **#175 / #177**：#175 只做 CI 接线和"由构造保证覆盖"的脚本，测试暂时留在原位，两份 ALTER 补丁也暂时保留。#177 随第 3、4 阶段解决：测试直接落进领域 crate，此后禁止用 `create_table_from_entity` 建 Forge 表。
- **#172（store 统一）**：并入第 3 阶段，与 `config`、`tasks`、`runtime` 的搬迁一起做。
- **auth 重做**：P1（#176）和 P2 不受影响；P6、P11 等新增表的 PR 等第 1 阶段完成后，直接按新边界编写。

## 未决问题

1. **TLS backend 的选择**：领域 crate 的 `store` feature 不应自行选择 TLS。由产品通过 `aster_forge_db` 统一选择，领域 crate 使用 `default-features = false`。与 #166 一起确定。
2. **auth 相关表归属哪个 crate**：`aster_forge_auth`、`aster_forge_external_auth`，还是 L3 的账号流程 kernel，在 P6 开工前确定。
3. **`metrics` 实现 `db` 的指标 trait**，还是由产品接入：在第 1 阶段 PR 中决定。
