---
title: "RFC 0001：Crate 分层与领域自有表"
---

| 字段 | 值 |
| --- | --- |
| 编号 | RFC 0001 |
| 状态 | 已接受（2026-12-03） |
| 日期 | 2026-12-03 |
| 跟踪 issue | [#178](https://github.com/AsterCommunity/AsterForge/issues/178) |
| 相关 | #110、#165、#170、#172、#174、#175、#177、#180–#184 |
| 修订 | 2026-12-03：采纳越界审查结论（#180–#183）；确定启动 API（`ForgeReady`）；确定连接归属（原 #172 D2）；领域名使用反向域名（#184）；L0 补上同层依赖一列，`db → metrics` 已经由 #187 解决；确定 TLS 后端的选择方式（未决问题 1）；第 1 阶段完成（#185、#186）；未决问题 4 已解决（#197，排在 #172 之后）；第 3 阶段先搬 mail，这是 Cargo 的硬约束；#181 改到 mail 机械搬迁之后；补充迁移条目和 store 的命名规则；store 的领域错误用带类型的错误；登记 `metrics → cache` 同层依赖（#205）；未决问题 2 已解决：auth 的表归 `auth` 和 `external_auth`，不建拥有表的 L3 crate，登记 `external_auth → auth` 同层依赖；一个 crate 可以拥有多个领域（auth 的 MFA，#142）；middleware 依赖 `cache`（#209）；2026-12-04：补充改表结构时各情况用哪种迁移条目（`AddForgeColumns`，#207；发版快照，#169）；新增 L0 `aster_forge_redis`，Redis 的 TLS 只由它选择；TLS 规则扩展到 Redis、HTTP、SMTP：默认 rustls，native-tls 只能显式选择，同时编译两种时 db 和 redis 编译失败、http 和 mail 构造时必须显式选择（#166）；2026-12-05：第 3 阶段完成后的状态更新：所有 Forge 表都已在拥有它的 crate 中（#216、#222、#243、#251），所有 `_in` 方法都接收 `InTransaction`（#255），分层例外已清空；fence 检查放在哪里和 `current_holder` 移到 #280；第 4 阶段 auth 的表已合并（#226、#259、#260）；按 master 更新“现在的依赖”和表的归属；确定连接归属：读副本用单独的 store 实例，不提供显式传入连接的读变体；补充多领域 crate 的目录规则；背景中的表标明为接受时的状态；2026-12-06：`aster_forge_logging` 下移到 L0，成为日志门面，`config → logging`（feature `logging`）取代 `logging → config`（#295）；指向 `logging` 的 L0 同层依赖已规划，随依赖一起登记（#295 L2）；#295 L2：所有 Forge crate 都通过 `logging` 记日志，登记 `utils`、`alloc`、`db`、`db_migration → logging` 四条边，`config` 无条件依赖 `logging`（删除它的 `logging` feature）；2026-12-08：哈希、MAC 和常量时间比较的原语只经 `aster_forge_crypto` 使用，见「修订（2026-12-08）：哈希与 MAC 原语只经 aster_forge_crypto」一节（#440）；`ForgeReady` 带进程的 `Clock`，生成它时必须传入（#445）；2026-12-09：名称键（#474）登记两条 L0 同层依赖 `validation → crypto` 和 `db_migration → validation`，都在 feature `name-key` 之后；2026-12-10：账号流程（#230）登记两条 L2 同层依赖 `auth → mail` 和 `auth → audit`，都在 feature `flows` 之后；`ForgeStore` 只剩 `connect(&ready, config)`，删除 `connect_with`（#611）；2026-12-10：外部登录 kernel 和它的表移到 `aster_forge_auth`（feature `external`，#230）；`aster_forge_external_auth` 成为 L1 的 provider 驱动 crate，`external_auth → auth` 这条边去掉，`auth → external_auth` 向下；2026-12-22：分层表不再重复维护表名，表清单以各 crate 页和 `crates/<crate>/schema/` 快照为准；补记 auth 的 `accounts` 领域、`aster_forge_tasks` 的任务队列与事件表（#498、#683、#695）、`metrics → tasks` 同层依赖（#695、#760）；auth 的 `tokens`、`credentials`、`verification`、`flows` 已并入 `accounts`（#692），`auth → mail`、`auth → audit` 记在 `accounts` 下；`aster_forge_db` 不再有分页（#919） |

## 摘要

1. **分层**：每个 crate 属于 L0–L3 中的某一层。依赖只能指向更低的层。同层依赖必须逐条登记。optional 依赖照样计入，dev-dependency 不计入。CI 用 `cargo metadata` 强制检查。
2. **领域自有表**：`aster_forge_db` 和 `aster_forge_db_migration` 只提供机制，不认识任何具体的表。每张 Forge 表连同它的 entity、store/facade、迁移条目、旧表导入和容器测试，都放在拥有它的那个 crate 里，用显式的 `store` 和 `migrations` feature 开启。产品启动时显式传入各领域的迁移条目，迁移历史仍然沿用 #170 的独立 `aster_forge_migrations` 表。

## 修订（2026-12-08）：哈希与 MAC 原语只经 aster_forge_crypto

**哈希、MAC 和常量时间比较的原语只能经 `aster_forge_crypto` 使用**（#440）。只有 `aster_forge_crypto` 依赖实现它们的库，其他 Forge crate 一律调用 crypto 的 API。

- **原因。** crypto 是负责哈希和 MAC 的 L0 crate，但有四个 crate 绕过它，自己依赖 `sha2`、`sha1`、`hmac`，各写了一份同样的原语：

  | 重复的内容 | 位置 | 现在 |
  | --- | --- | --- |
  | 按长度分帧的 SHA-256（先写带版本的标签，每个字段再写成 `u64` 大端长度加字节） | `aster_forge_audit` 和 `aster_forge_mail` 的请求摘要（`write_str`，两份逐字相同），mail 的 `MailMessage::message_id`（内联了同样的分帧） | `Sha256Hasher`（`update`、`update_framed`） |
  | 用 master key 派生的密钥算 HMAC-SHA-256（HKDF 标签、key 零填充到分组、清零、不会失败） | auth 的 `CodeHashKey` 和 `CooldownKey`；crypto 的 `hmac_sha256_hex` 返回 `Result`、只收一个切片，所以 auth 自己写了一份 | `HmacSha256Key`（`derive(master, label)`、`new(secret)`、`mac_hex(parts)`） |
  | 手写 hex | mail 的 `HEX` 表，旁边就有 `bytes_to_hex` | `Sha256Hasher::finalize_hex` |
  | 直接调用 `Sha256::digest` | auth 的 `LinkSecret::hash`、external_auth 的 PKCE S256 challenge | `sha256_hex`、`Sha256Hasher` |
  | 直接用 HMAC-SHA-1，以及引入 `digest` trait | auth 的 TOTP 验证码（`hmac` + `sha1`）、恢复码摘要（引入 `sha1::Digest` 只为了调用 `new_sha256()` 返回值的方法） | `hmac_sign(HmacAlgorithm::Sha1, ..)`、`Sha256Hasher` |

  `new_sha256()` 返回 `sha2::Sha256`，调用方必须引入 `digest` 的 trait，也就是自己再依赖一个哈希库。没有任何机制阻止下一个 crate 这样做。
- **crypto 的 API。** 只加调用点需要的：`Sha256Hasher`（feature `sha256`）；`HmacSha256Key`（feature `hmac`，`derive` 还需要 `master-key`）；`HmacAlgorithm::Sha1`，只用于 TOTP 和 HOTP。它们取代 `new_sha256`、`sha256_digest_to_hex` 和 `hmac_sha256_hex`，后三者删除：一件事一个 API，crypto 也不再有需要另外依赖哈希库才能用的类型。PKCE 不需要新 API。
- **存储形式不变。** 请求摘要、验证码、冷却、链接和恢复码的摘要、TOTP 验证码、`Message-ID` 和 PKCE challenge 逐字节不变。每一项都有钉在固定值上的测试，固定值在 Rust 之外独立算出；原来没有这种测试的，先在改动前的代码上补齐。
- **强制检查。** 除 `aster_forge_crypto` 外，任何 crate 依赖 `PRIMITIVE_CRATES` 列表中的库（`sha1`、`sha2`、`sha3`、`md-5`、`md5`、`md4`、`blake2`、`blake3`、`ripemd`、`digest`、`hmac`、`hkdf`、`pbkdf2`、`argon2`、`scrypt`、`bcrypt`、`subtle`、`constant_time_eq`），`scripts/ci/check-crate-layers.py` 都报错，**不论依赖类型，dev-dependency 也算**：测试的期望值通过 crypto 的 API 计算，或者直接写成字面量。缺的功能加进 crypto，而不是直接依赖。
- **唯一有记录的例外：`aster_forge_utils → md-5`。** `gravatar_hash` 用规范化邮箱的 MD5 命名头像，这是 Gravatar 的 URL 规定：它是协议标识，不是安全哈希，URL 也不能变。MD5 不放进 crypto，免得有人把它当安全原语去用；utils（L0）也不必为此新增一条到 crypto 的同层依赖。检查脚本的 `PRIMITIVE_EXCEPTIONS` 只放行这一条边，这条边不再需要时检查失败。
- **对正文的补充。** 规则 4 的检查加上这条规则（这里 dev-dependency 也算，和分层规则不同）。分层表中 crypto 的职责写明 HMAC、常量时间比较，以及只有它依赖这些实现；`audit` 新增 `crypto?`（feature `store`），`mail` 新增 `crypto`。

## 修订（2026-12-08）：外键可以指向已声明依赖的领域

**迁移集合可以声明它依赖另一个领域，声明之后，它的条目可以有指向那个领域的表的外键**（#230）。这条取代「领域自有表」中的「不允许跨领域依赖」。

- **原因。** Forge 将拥有账号表。属于账号的行（第二因子、外部身份）在别的领域里；没有外键，就只能靠 code review 防止它们指向不存在的账号。
- **必须声明。** `ForgeMigrationSet::requires(domain)`。产品 extend 了这个集合却没有 extend 它依赖的领域时，启动被拒绝，不访问数据库，错误里写明两个领域。领域之间循环依赖也同样拒绝。
- **顺序。** 不管 `extend` 的先后，集合仍按领域名的顺序运行。只有被依赖的领域会移动，移到第一个需要它的集合之前；有多个时按领域名排序。已经运行过的条目不会重跑，也不会重排：加上依赖之后，已有部署只运行历史里缺少的条目。
- **一律 `ON DELETE RESTRICT`。** 外键用 `ForgeForeignKey` 构造，它没有别的动作：一个领域的删除不会悄悄带走另一个领域的行，那些行由拥有它们的领域通过自己的 store 删除。
- **只写在 `CREATE TABLE` 里。** 外键和索引一样，声明在建表的条目上（`CreateForgeTable::foreign_keys`）。SQLite 要给已有的列加外键只能重建表，而重建不是 expand 步骤，所以已发布的表不再新增外键。
- **外键会冻结什么。** 发布之后，父表的那一列和它的唯一键不再改变。引用它的列要有索引，因为删除父行时要查找引用它的行。
- **产品只能引用公开的键。** 领域可以公开一个键，允许产品的表引用。第一个、也是目前唯一一个是账号表的 `id`，这样产品的资料行不会早于或晚于它的账号存在。产品的外键用 `ON DELETE RESTRICT`。产品可以依赖这张表已经存在，因为产品的 migration 在 Forge 的之后运行，而且 Forge 永远不修改或删除公开的键。除此之外，Forge 自有的表对产品仍然关闭：不能有其他引用，不能做 DDL，不能写入。
- **不变的部分。** 外键是唯一允许的跨领域 DDL。
- **检查。** 声明的外键属于 `assert_schema_equals_entities`（`EntityTable::foreign_key`）和 schema 快照的检查范围。外键指向没有声明依赖的领域时，快照检查也会失败，不论两个领域叫什么名字。

## 背景：问题出在 crate 边界

最近反复遇到的结构性问题，最后都追到同一个原因：**一个领域的东西散在三个 crate 里，底层 crate 又反过来依赖领域 crate。**

以 audit 为例：

| 部分 | 接受时 |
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

"现在的依赖"只列 workspace 内部的普通依赖（`?` 表示 optional），dev-dependency 不在其中。"拥有的表"一列只标明哪些 crate 拥有表并链接到该 crate 页；具体的表名和数量以 crate 页和 `crates/<crate>/schema/` 下的 schema 快照为准，本文不重复维护。

### L0 原语

| Crate | 职责 | 现在的依赖 | 目标 | 已登记的同层依赖 |
| --- | --- | --- | --- | --- |
| `aster_forge_utils` | 通用小工具 | `logging` | 只通过 `logging` 记日志（#295） | `logging` |
| `aster_forge_api` | API 响应、分页类型 | — | 不变 | — |
| `aster_forge_api_docs_macros` | OpenAPI 属性宏 | — | 不变 | — |
| `aster_forge_macros` | 字符串枚举宏（开放与封闭集合） | — | 不变 | — |
| `aster_forge_alloc` | 分配器统计 | `logging?` | 只通过 `logging` 记日志，feature `jemalloc-stats`（#295） | `logging` |
| `aster_forge_crypto` | 密码哈希、摘要、HMAC、常量时间比较、密文信封；只有它依赖哈希、MAC 和常量时间比较的实现（2026-12-08 修订） | — | 不变 | — |
| `aster_forge_validation` | 输入校验与规范化；不区分大小写和 Unicode 形式的名称键（feature `name-key`，#474） | `crypto?` | 名称键通过 `crypto` 计算哈希（2026-12-08 修订） | `crypto` |
| `aster_forge_http` | 出站 HTTP 客户端机制；编译期选自己的 TLS 后端（RFC 0003） | `tls` | 不变 | `tls` |
| `aster_forge_xml` | 有界 XML 解析 | `utils` | 不变 | `utils` |
| `aster_forge_process` | 有界子进程执行 | — | 不变 | — |
| `aster_forge_panic` | panic 报告 | — | 不变 | — |
| `aster_forge_storage_core` | 与驱动无关的存储工具 | — | 不变 | — |
| `aster_forge_file_classification` | 扩展名与文件分类 | — | 不变 | — |
| `aster_forge_cloud_files_core` | 云文件 portable 核心 | — | 不变 | — |
| `aster_forge_db` | 连接、重试、搜索、排序、事务原语、行锁、`ForgeStore` 机制与 `ForgeReady`、pause point | `api`、`logging`、`tls`、`utils` | 只依赖 `api`、`logging`、`tls`、`utils`；**不再有任何表**；数据库句柄的运行时组件移入 `runtime`（#180）；编译期选自己的 TLS 后端（RFC 0003） | `api`、`logging`、`tls`、`utils` |
| `aster_forge_db_migration` | 迁移执行器、独立历史表、迁移锁、DDL 辅助、导入机制；名称键回填（feature `name-key`，#474） | `db`、`logging`、`utils`、`validation?` | 只依赖 `db`、`logging`、`utils` 和 `validation`；**不再有任何表或表级 feature** | `db`、`logging`、`utils`、`validation` |
| `aster_forge_tls` | 全产品唯一的 rustls 加密 provider（`aws-lc-rs`）和共享错误 `TlsNotCompiled`（RFC 0003） | — | 无内部依赖 | — |
| `aster_forge_redis` | Redis 客户端构造：URL 与凭证、连接管理、超时；**Redis 的 TLS 只在这里选择**（#166 后续） | `tls`、`utils` | 只依赖 `tls`、`utils`；`cache`、`events`、`config` 都通过它连接 Redis，自己不再选 TLS；编译期选自己的 TLS 后端（RFC 0003） | `tls`、`utils` |
| `aster_forge_logging` | 日志门面：事件和 span 宏、`Span`、`Sensitive`、共享字段名；`LoggingConfig` 及其校验；产品按 feature 选一次的输出（#295） | — | 不依赖任何 Forge crate；所有 Forge crate 都通过它记日志，不再直接依赖 `tracing` 或 `log`（#295 L2） | — |

已登记的 L0 同层依赖，全部指向 `logging`（#295 L2），每个记日志的 L0 crate 一条：`utils → logging`、`alloc → logging`（feature `jemalloc-stats`）、`db → logging`、`db_migration → logging`。每条都写在上表和该 crate 的 `same-layer-deps` 里。不记日志的 L0 crate（`api`、`tls`、`redis`、`http` 等）没有这条边；以后开始记日志的，连同依赖一起登记。没有反向依赖：`logging` 不依赖任何 Forge crate，不会成环。

### L1 基础设施

| Crate | 职责 | 现在的依赖 | 拥有的表 | 已登记的同层依赖 |
| --- | --- | --- | --- | --- |
| `aster_forge_events` | 瞬时事件传输 | `logging`、`redis?`、`utils` | — | — |
| `aster_forge_config_macros` | 配置 section 校验 derive。展开的代码要用到 `aster_forge_config`，所以属于 L1 | — | — | — |
| `aster_forge_config` | 运行时配置机制 | `api?`、`config_macros`、`db?`、`db_migration?`、`events`、`logging`、`redis?`、`utils` | 见 [`aster_forge_config`](/crates/aster_forge_config/) | `config_macros`、`events` |
| `aster_forge_runtime` | 进程/运行时原语、组件、租约 | `db?`、`db_migration?`、`logging`、`utils` | 见 [`aster_forge_runtime`](/crates/aster_forge_runtime/) | — |
| `aster_forge_tasks` | 后台任务机制 | `config?`、`db?`、`db_migration?`、`logging`、`runtime?`、`utils` | 见 [`aster_forge_tasks`](/crates/aster_forge_tasks/) | `config`、`runtime` |
| `aster_forge_cache` | 缓存抽象与后端 | `config`、`logging`、`redis?`、`runtime?` | — | `config`、`runtime` |
| `aster_forge_metrics` | 指标 recorder 与注册；`DbClientMetrics`（feature `db`）；缓存降级指标（feature `cache`，#205） | `alloc?`、`cache?`、`config`、`crypto?`、`db?`、`http?`、`logging`、`runtime?`、`tls`、`utils` | — | `cache`（#205）、`config`、`runtime`、`tasks`（#695） |
| `aster_forge_observability` | HTTP 可观测端点 | `metrics?` | — | `metrics` |
| `aster_forge_cloud_files_linux` / `_windows` / `_macos_bridge` | 云文件平台适配：只是 core 的平台适配，没有领域语义 | `cloud_files_core` | — | — |
| `aster_forge_external_auth` | 外部认证 provider 驱动：OIDC、OAuth2 协议，声明到 profile 的映射和它的担保程度（#230：只做协议） | `crypto?`、`http?`、`logging`、`tls`、`utils`、`validation?` | — | — |
| `aster_forge_captcha` | 验证码 provider 驱动：图片渲染与 Turnstile 校验（#1007：只做协议，内核在 `aster_forge_auth` 的 `captcha` feature） | `config`、`http?`、`logging`、`macros`、`tls?`、`utils` | — | `config` |

### L2 领域

| Crate | 职责 | 现在的依赖 | 拥有的表 |
| --- | --- | --- | --- |
| `aster_forge_audit` | 审计写入、导出 | `api?`、`crypto?`、`db?`、`db_migration?`、`runtime`、`utils?` | 见 [`aster_forge_audit`](/crates/aster_forge_audit/) |
| `aster_forge_mail` | 邮件发送、outbox 派发 | `crypto`、`db?`、`db_migration?`、`logging`、`runtime?`、`tasks?`、`tls`、`utils`、`validation` | 见 [`aster_forge_mail`](/crates/aster_forge_mail/) |
| `aster_forge_auth` | 会话、JWT、密码、登录退避、MFA；联系方式验证与账号找回的流程 kernel（#153）；外部登录 kernel（#148、#230，feature `external`）；账号内核与流程（feature `accounts`，#692）；验证码内核（feature `captcha`，#1007） | `audit?`（同层）、`cache?`、`captcha?`、`crypto?`、`db?`、`db_migration?`、`external_auth?`、`logging?`、`mail?`（同层）、`validation?` | 见 [`aster_forge_auth`](/crates/aster_forge_auth/)；领域：`com.astercosm.forge.auth.accounts`、`com.astercosm.forge.auth`、`com.astercosm.forge.auth.mfa`、`com.astercosm.forge.external_auth` |
| `aster_forge_webdav` | WebDAV 协议引擎 | `utils`、`xml` | — |

L2 已登记的同层依赖：`auth → mail`、`auth → audit`（feature `accounts`，只开 `store`，#230；`flows` 于 #692 并入 `accounts`）：账号流程在投递事务里用它们的 `create_in` 写发件箱行和审计行。`mail`、`audit` 不依赖任何 auth crate，不会成环。auth 通过 mail 只拿到 `aster_forge_tls` 这个 crate，从不经它选择 TLS 后端（RFC 0003）。

这两条边是**有意的例外**（47，2026-12-09），不是先例：

- `flows` 在一个事务里组合 auth、mail 和 audit，用的是 auth 私有的加锁顺序见证（`AuthTxn` 的各个阶段）。auth 不公开这个见证，L3 crate 就拿不到它。
- hook 是同步的值构造器：auth 向产品要邮件或审计的值，再经 `mail`、`audit` 的 `create_in` 写入。这两个 crate 都不回调 auth，所以边是单向的，不会成环。

**后续规则**：下次再有 L2 crate 想加指向 `mail` 或 `audit` 的同层依赖时，先重新评估把账号流程拆成一个 L3 crate，而不是继续加 L2 的边。

### L3 组合

| Crate | 职责 | 现在的依赖 |
| --- | --- | --- |
| `aster_forge_middleware` | HTTP 中间件与 Actix/Axum 适配 | `auth?`、`cache`（不开后端，只用 `GcraLimitConfig`，#209）、`logging`、`metrics?`、`utils` |
| ~~账号流程 kernel（计划中）~~ | 不再单独建 crate（未决问题 2）：流程 kernel 放在拥有表的 L2 crate 里，联系方式验证和账号找回在 `auth`（#153），外部登录也在 `auth`（#148；#230 从 `external_auth` 移来，feature `external`） | — |

### 测试支持

| Crate | 职责 | 现在的依赖 |
| --- | --- | --- |
| `aster_forge_test` | 测试容器与 fixture，只能作为 dev-dependency | `http?`、`utils` |

## 现有违规与修法

| 违规 | 修法 |
| --- | --- |
| ~~`db`（L0）依赖 `mail?`、`tasks?`、`config?`，以及 `runtime?` 的 `runtime-lease` 部分（L1/L2）~~ **已解决（#216、#222、#243、#172）** | 这些依赖只为 db 里的表 store 服务。表搬到拥有它的 crate 之后，这些依赖一并删除。做法：每张表连同 store 搬进拥有它的 crate；config 搬表删掉了最后一条 `db → config`，`db` 只依赖 L0 的 `api`、`tls` 和 `utils`。 |
| ~~`db`（L0）通过 `runtime-component` feature 依赖 `runtime`（L1）；总开关 feature `all` 会把 L1/L2 的 crate 一起拉进来~~ **已解决（#180）** | `runtime-component` 是数据库句柄的生命周期适配器，不是表的 store，搬表之后它仍然在。改为放到 `aster_forge_runtime` 中、由一个依赖 `db` 的 feature 开启；`all` 不再引入更高层的 crate（#180）。做法：数据库组件和健康检查放到 `aster_forge_runtime` 的 `db` feature 下，名字不变；`aster_forge_db` 删掉 `runtime-component` 和 `all`。 |
| ~~`db`（L0）依赖 `metrics`（L1）~~ **已解决（#187）** | 依赖倒置：查询指标的 trait 和 `DbQueryKind` 移进 `db`，由 `metrics` 在 `db` feature 下实现，或者由产品在启动时接入。`metrics → db` 是 L1 依赖 L0，方向正确。#187 的做法：db 自己定义 `DbMetricsRecorder`，`metrics` 在 `db` feature 下提供 `DbClientMetrics::new(&provider)`；supertrait 直接删掉；打开数据库的 API 统一为 `cfg.opener().metrics(..).open()`（#611 前是 `Database::connect(&cfg)`）。 |
| ~~`db_migration` 认识所有 Forge 表~~ **已解决（#172）** | 迁移条目搬到拥有表的 crate；`db_migration` 只保留执行器、历史表、锁、DDL 辅助和导入机制。做法：每张表的条目、schema 名字和旧 builder 随表搬走；`db_migration` 不再有表 feature 和逐表的集合函数。 |
| ~~`audit`（L2）依赖 `mail`（L2），没有登记~~ **已解决（#202）** | 它只用到一个组件名常量 `MAIL_OUTBOX_COMPONENT`，用来声明关机顺序。改成由产品显式传入组件依赖，删掉这条依赖：每个 audit 构造函数都接收 `shutdown_dependencies`。 |

依赖方向上，除上表外，现有依赖都符合分层规则。上面 L1 表中登记的同层依赖都是机制之间的正常依赖，予以保留。

### 其他越界问题

越界审查还发现了几处不涉及依赖方向、但同样违反边界的问题，分别跟踪：

| Issue | 问题 | 违反的规则 |
| --- | --- | --- |
| #181 | mail 的 `MailTemplateCode` 是写死的 8 个账号流程枚举，outbox 表的列类型直接用它 | 产品语义混进 Forge；改为由产品传入、经过校验的 newtype，在 mail 机械搬表之后于 `aster_forge_mail` 中处理 |
| #182 | `file_classification`（L0）的 sea-orm derive 只挂在会选择 TLS 后端的 feature 上 | TLS 只能由产品通过 `db` 选一次（未决问题 1） |
| #183 | utils 里有 Drive 专用的上传路径布局、任务临时目录布局；tasks、mail 里有纯转发函数；config 里有 Gravatar 配置的规范化 | 产品或领域语义下沉到 L0；不写转发函数 |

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
- **拥有多个领域的 crate**：每个领域一个模块，结构相同，即 `src/<domain>/store/` 和 `src/<domain>/migrations/`，例如 `aster_forge_auth` 的 `src/mfa/` 和 `src/verification/`。和另一个领域共用迁移集合的部分可以嵌套在那个领域下面：`src/verification/cooldown/` 放冷却 store，它用 `verification` 的 `DOMAIN`，表声明在 `verification` 的迁移集合里。

### 显式的迁移入口

做法和以前一样："产品在最后把 Forge 的迁移 extend 进来"，只是现在 extend 的是各领域的条目：

```rust
// 领域清单只写一次
let forge = ForgeMigrations::new()
    .extend(aster_forge_runtime::migrations())
    .extend(aster_forge_audit::migrations())
    .extend(aster_forge_mail::migrations());

// 迁移和校验一步完成，校验通过才返回 ForgeReady
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;

// store 只能拿 ready 构造；只在内存里核对，不查数据库
// audit store 的配置是产品的 `DbHandles`（`DbWriter::attach_reader` 的产物）
let audit = AuditLogStore::connect(&ready, db_handles.clone())?;
let mail = MailOutboxStore::connect(&ready, RuntimeId::generate())?;
```

`run_product_migrations` 按顺序执行：

1. 获取跨进程迁移锁；
2. 检查 `aster_forge_migrations` 历史表：空库全部执行，已有历史只执行未执行的条目，存在本次构建不认识的条目时报错并且不做任何修改（`UnknownHistory`）；
3. 执行 extend 进来的 Forge 条目；
4. 执行产品自己的 `Migrator`；
5. 核对 Forge 历史；
6. 对每个 extend 进来的领域，校验它声明的每张表、每一列在数据库中存在，所有缺失项汇总成一个错误；
7. 释放锁，返回 `ForgeReady`。

它不修表、不在迁移条目之外建表或改表、不碰产品自己的表和数据。每一步都通过 `aster_forge_logging` 记日志，错误信息标明失败的步骤。

- **语义沿用 #170**：Forge 条目写入独立的 `aster_forge_migrations` 历史表，在迁移锁内先于产品迁移执行，执行完再校验。上面的 extend 只是收集条目，**不是**把它们追加到产品自己的 `seaql_migrations` 列表里。#170 之前"追加到产品列表末尾"的做法，会和产品已发布的表冲突，并且全新安装时的执行顺序也有问题，所以已经被替换掉了。
- **条目名带领域前缀**：领域名是反向域名，类型为 `aster_forge_utils` 的 `ReverseDns`（#184）。Forge 自己的领域统一放在 `com.astercosm.forge.<领域>` 下，例如条目名 `com.astercosm.forge.audit/m20261204_000001_audit_logs`。这个名字只写进 `aster_forge_migrations` 的 `version` 列。用反向域名是为了以后调整产品策略时（例如允许其他 crate 贡献条目）不必改名。
- **跨领域依赖必须声明**：条目只能用外键引用另一个领域的表，而且它的集合要先声明依赖那个领域（2026-12-08 修订）。不同领域 extend 的先后顺序不影响结果。同一个领域被 extend 两次时报错。
- **fail-fast**：历史表中有本次构建不认识的条目时（例如去掉了某个领域），启动失败，沿用 #170 的 `UnknownHistory`。
- **`ForgeReady` 只有一个构造入口**：`aster_forge_db::schema` 中的校验函数，查完数据库、没有缺失项才返回它。它包含**校验时使用的连接**和**已校验的表清单**。store 从它取得默认连接，因此 store 使用的一定是被校验过的那个连接，不会出现"校验 A 库、使用 B 库"。
- **`S::connect(&ready, config)` 是同步的，不查数据库**：只核对 `S::tables()` 的每一张表、每一列是否都在 `ready` 的清单里。缺失时在启动时报错，写明 store、领域、表和列，并提示 extend 哪个领域的迁移，例如 `store AuditLogStore (domain \`com.astercosm.forge.audit\`) requires table aster_forge_audit_logs, which was not verified — extend \`com.astercosm.forge.audit\`'s migrations`。领域 crate 只需提供 `const DOMAIN: ReverseDns`、`type Config`、`tables()` 和 `assemble()`，`connect` 由 `ForgeStore` trait 统一实现一次。`config` 是 store 的 `type Config`：没有配置的 store 传 `()`，否则传它的必需输入（例如验证令牌 store 的 `CodeHashKey`、system config 的 registry）。必需输入属于构造本身，store 才不会以“配置了一半”的状态存在。领域 crate 只定义一次领域常量（`ReverseDns::new` 在编译期检查格式），store 和迁移集合都引用它，因此两边不会对不上。
- **连接归属（原 #172 D2）**：store 持有 `ForgeReady` 中的连接，作为默认连接。需要和产品数据在同一事务中提交的写入，提供接收 `txn: &impl aster_forge_db::transaction::InTransaction` 的 `_in` 变体（sealed：只有事务本身和只借出语句能力的 `TransactionRef`，连接池编译不过）。读写分离时（例如读副本），读连接用**单独的 store 实例**：产品为读连接拿到一个 `ForgeReady`（例如对 `DbHandles::reader()` 做 `SchemaPreflight`），再从它 connect 第二个 store，这个 store 的读都走读连接。store 不提供按方法显式传入连接的变体，每种需要只有一个 API：默认连接，或者事务用的 `_in`。
- **只跑运行时的消费方**（不开 `migrations` feature）用 `SchemaPreflight::new(&db, clock.clone()).require::<S>()…run().await?` 得到 `ForgeReady`，调用的是同一个校验函数。同一个 store 被 require 两次时报错。
- **不使用按元组长度生成 impl 的宏**：所有"收集多个"的 API 都用链式调用，builder 内部只保存普通数据（同 `aster_forge_runtime` 的 `register_bundle`）。
- 领域 crate 的 `migrations` feature 依赖 `store` feature，因为迁移集合要携带本领域的表信息。
- **一个 crate 可以拥有多个领域**：每个领域有自己的 `DOMAIN` 常量和 `migrations()` 集合，比如 `aster_forge_auth` 的 `com.astercosm.forge.auth.accounts`、`com.astercosm.forge.auth`、`com.astercosm.forge.auth.mfa` 和 `com.astercosm.forge.external_auth`。领域 crate 通常用 `store`、`migrations` 两个 crate 级 feature；`aster_forge_auth` 例外，它的 feature 按产品实际选择的组合划分（`password`、`accounts`、`mfa`、`external`、`invitations`、`migrations`，#692），没有单独的 `store`，其中 `accounts` 同时控制账号内核的 API 和迁移集合。可选的领域由能力 feature（如 `mfa`）同时控制它的 API 和迁移集合。产品只 extend 自己用到的领域，没 extend 的领域不建表；store 依赖的领域没 extend 时，`connect` 在启动时报错。
- **条目和 store 的命名**：条目名的本地部分是 `m<日期>_<序号>_<表名>`，序号在每个领域内从 `000001` 开始，各领域互不影响。store 默认叫 `<名称>Store`（如 `AuditLogStore`、`MailOutboxStore`）。如果同一个 crate 里已经有同名、不绑定后端的 trait（`aster_forge_tasks::ScheduledTaskStore`、`aster_forge_runtime::RuntimeLeaseStore`），数据库实现就叫 `<名称>DbStore`，意思是“这个契约的数据库实现”，trait 不改名。
- **改表结构用哪种条目**：

  | 情况 | 条目 | 说明 |
  | --- | --- | --- |
  | 新领域、新表（任何时候） | `CreateForgeTable` | 在本领域的集合里追加一个条目 |
  | 发版前改还没发布过的表 | 直接改原来的 `CreateForgeTable` 条目 | 发版前不做兼容处理 |
  | 发版后给已有的表加列、加索引 | `AddForgeColumns`（#207），追加 `m<日期>_<序号>_<内容>` | 只能往外扩：列只能是可为空，或带常量默认值；索引只能是非唯一的。唯一键、主键、删列、改名、改类型在类型上写不出来，所以滚动升级时旧版本程序照常读写 |
  | 发版后删列、改名、收紧约束 | 暂无对应条目 | 走“先扩后缩”两个版本，第一次需要时再设计“收缩”条目 |

  已发布的条目永远不改。发版快照（#169）在每个后端记录 schema，并把条目标成已发布；schema 变了而已发布条目的清单没变时 CI 失败。一个领域的集合因此会长成：

  ```rust
  ForgeMigrationSet::new(DOMAIN, MailOutboxStore::tables())
      .entry(m20261204_000001_mail_outbox::ENTRY)        // CreateForgeTable，首个版本
      .entry(m20270115_000002_origin_correlation::ENTRY) // AddForgeColumns，发版后追加
  ```
- **领域错误带类型**：store 的输入校验返回本领域带类型的错误（如 `ScheduledTaskStoreError::InvalidEntry { field, problem }`），不能用 `DbError::non_retryable(String)` 这种只有文字的错误；数据库错误包成单独的变体，`Display` 不带驱动报错的原文。

### 表的归属

每张 `aster_forge_*` 表的当前归属和表名以拥有它的 crate 页及 `crates/<crate>/schema/` 快照为准。所有迁移完成后：`aster_forge_runtime`（L1）拥有 runtime lease 表；`aster_forge_tasks`（L1）拥有 scheduled task、任务队列和任务事件表（#695）；`aster_forge_config`（L1）拥有 system config 表；`aster_forge_mail`（L2）拥有 mail outbox 表；`aster_forge_audit`（L2）拥有 audit log 表；`aster_forge_auth`（L2）拥有 `accounts`、`com.astercosm.forge.auth`（验证 token 与冷却）、MFA 和 `external_auth` 四个领域的表（external_auth 的表在 #230 移入，accounts 表在 #498 起落地，邀请表见 #683）。

## 实施步骤

**时间窗口**：#170 之后的迁移条目还没有发版（release PR #168 尚未合并），现在改名、改归属不需要任何兼容处理。全部阶段在下一次 Forge 发版之前完成。

0. ✅ **本 RFC 与分层表定稿**（#178）。
1. **机制，不搬表**：
   - ✅ 给每个 crate 加上层的元数据和 `check-crate-layers.py`。当前违规先作为带 `TODO(RFC-0001)` 的例外登记，后续阶段逐项删除（#179）；
   - ✅ `ReverseDns`（#184）；
   - ✅ `db` 解除对 `metrics` 的依赖（依赖倒置），统一打开数据库的 API（#187）；
   - ✅ `ForgeStore` 机制与 `ForgeReady`（#185）；
   - ✅ `db_migration` 接收显式的、带领域前缀的条目集合，`run_product_migrations` 返回 `ForgeReady`（#186）。
2. ✅ **试点 audit**（#202）：表、store、迁移条目、旧表导入和测试全部搬进 `aster_forge_audit`，`audit → mail` 改为显式传入。它定下其余领域照搬的结构：feature 只叫 `store` 和 `migrations`（后者依赖前者）；一个 `pub const DOMAIN`，store 和迁移集合共用；`pub fn migrations()` 用 `ForgeMigrationSet::new(DOMAIN, Store::tables())` 声明表；建表条目用 `db_migration` 的 `CreateForgeTable` 和冻结的 `ddl` helper，条目序号在领域内从 `000001` 起算；旧表导入用 `LegacyImport::new(..)`；schema 等于 entity 的检查用 `db_migration` 的 `test-support` 提供的 `test_support`。
3. ✅ **其余领域**：`mail`、`tasks`、`runtime`（同时处理 #180）、`config`（合并 #172），都是机械搬迁；#181 在 mail 搬完之后处理。**必须先搬 `mail`，这是 Cargo 的硬约束**：只要 `runtime` 或 `tasks` 拥有自己的表，就会依赖 `db`，而 `db → mail → runtime/tasks` 还在，就成了环（Cargo 判环时 optional 依赖也算），所以 `db → mail` 必须先删掉。删除 `db` 和 `db_migration` 中的表级 feature 与相关依赖，删除对应的例外登记。#182、#183 可以在任意阶段独立完成。
   - ✅ `mail` 拥有 outbox 表（#216）；#181 已完成；
   - ✅ `tasks` 拥有 scheduled task 表（#222）；
   - ✅ `runtime` 拥有租约表和数据库组件（#243，#180）；
   - ✅ `config` 拥有 system config 表（#251，#172）；
   - ✅ 所有 `_in` 方法都接收 `&impl InTransaction`，SQLite 写事务以 `IMMEDIATE` 开始（#255）；
   - ✅ 分层例外已清空：`scripts/ci/check-crate-layers.py` 中 `EXCEPTIONS = {}`；
   - 移出第 3 阶段：租约 fence 检查放在哪里（#172 D10b）和 `current_holder` 改由 #280 跟踪；fence 检查改为 store 方法 `check_fence_in`；
   - #182、#183 已完成。
4. **auth 重做**从 P6 开始，表直接写在拥有它的 crate 中。#177 的容器测试直接落进各领域 crate。
   - ✅ `aster_forge_auth`：TOTP 因子和恢复码（#226）、验证 token（#259）、验证冷却（#260）；
   - ✅ `aster_forge_external_auth`：外部身份、登录流程、待关联流程（#258）；
   - #177 进行中。

每个阶段一个或几个可以独立 review 的 PR，表的搬迁按机械搬迁处理（不改行为），以便 review。

## 与在途工作的关系

- **#165（mail/audit）**：已关闭并按 issue 拆分。#163、#100 在 RFC 完成后单独提交；#158、#149、#143 等 mail/audit 表搬迁完成后，直接在领域 crate 中编写。`ForgeStore` 机制已拆出，作为第 1 阶段的一部分。
- **#175 / #171 / #177**：#175 已关闭，RFC 完成后按 #171 中"由构造保证覆盖"的设计重做，容器测试直接落进各领域 crate。#177 随第 3、4 阶段解决，此后禁止用 `create_table_from_entity` 建 Forge 表。
- **#172（store 统一）**：并入第 3 阶段，与 `config`、`tasks`、`runtime` 的搬迁一起做。已由 #222、#243、#251 完成，runtime 剩下的两点移到 #280。
- **auth 重做**：P1（#176）和 P2 不受影响；P6、P11 等新增表的 PR 等第 1 阶段完成后，直接按新边界编写。

## 未决问题

1. ~~**TLS backend 的选择**~~ **已解决（2026-12-03）**：领域 crate 不需要知道底层数据库用哪种 TLS。
   - **只由产品选一次**：产品写 `aster_forge_db = { features = ["rustls"] }`（或 `native-tls`），Cargo 的 feature 合并会让整棵依赖树里的 sqlx 都用上这个选择。
   - **领域 crate 永远不提 TLS**：依赖 `aster_forge_db`、`aster_forge_db_migration` 时一律 `default-features = false`；`store`、`migrations` 各只有一个 feature，没有 `-native-tls` 变体。现有的 `db-writer-native-tls`、`mail-outbox-native-tls` 这类变体随搬表删除。
   - **两种都选就编译失败**：`aster_forge_db` 中的 `compile_error!`（#166）。
   - **一种都不选是允许的**（只用 SQLite 或本地明文连接的产品）。但配置要求 TLS（例如 `sslmode=require`）而编译时没有选择时，`DatabaseConfig::opener().open()` 在启动时直接报错，并写明要开启哪个 feature。
   - **机械强制**：除 `aster_forge_db`、`aster_forge_db_migration` 外，任何 crate 都不能开启 sqlx 或 sea-orm 的 TLS feature，也不能开启 `aster_forge_db/rustls` 这类 feature。由一个读取 `cargo metadata` 的守卫检查。
   - **其他 TLS 后端（2026-12-03，#166）**：同一套原则扩展到 Redis、出站 HTTP 和 SMTP。
     - **默认一律 rustls**：任何 crate 的默认 feature 要么选 rustls，要么不选 TLS，不能有任何路径默认走到 native-tls；native-tls 只能由产品显式选择。守卫检查每个 crate 的默认 feature 解析后不含 native-tls。
     - **Redis 由 `aster_forge_redis` 唯一负责**，和数据库由 `aster_forge_db` 负责一样。`cache`、`events`、`config` 依赖它时一律 `default-features = false`。原因：Cargo 会把各 crate 的 feature 合并到同一个 `redis` crate 上，每个 crate 只检查自己的 feature，拦不住跨 crate 的混用。
     - **同时编译两种后端时**：底层库在一个进程里只能用一种的（sqlx、redis），`aster_forge_db`、`aster_forge_redis` 直接编译失败；底层库能按 client 选择的（reqwest、lettre），`aster_forge_http`、`aster_forge_mail` 允许同时编译，但构造 client 或 transport 时必须显式选择，不选就返回带类型的错误。（已被 RFC 0003 取代：包括 http、mail 在内，每个驱动 crate 都在编译期只选一个后端，rustls 的 provider 全产品唯一。）实测两种都开时这些库会各自悄悄选不同的后端：sqlx 选 native-tls，redis 选 rustls，reqwest 默认 native-tls。
     - **一种都不选**：允许。配置要求 TLS（`sslmode=require`、`rediss://`、STARTTLS）时在构造时报错，并写明要开启哪个 feature。
2. ~~**auth 相关表归属哪个 crate**~~ **已解决（2026-12-03）**：分给两个现有的 L2 crate。`aster_forge_auth` 拥有验证 token、冷却和 MFA，并提供 `AccountId` 和按类型强制加锁顺序的 `AuthTxn<Stage>`（账号 → 流程 → MFA → 冷却 → token → 身份）；`aster_forge_external_auth` 拥有外部身份和流程，新增同层依赖 `external_auth → auth`。不建拥有表的 L3 crate，因为 L3 只做组合。决定和理由见 #150、#148、#142。
3. ~~**`metrics` 实现 `db` 的指标 trait**，还是由产品接入~~ **已解决（#187）**：`metrics` 在 `db` feature 下提供 `DbClientMetrics::new(&provider)`，实现 db 的 `DbMetricsRecorder`；产品也可以自己实现这个 trait。`MetricsRecorder` 不再要求实现数据库 trait。
4. ~~**`ValidatableConfig` 是否下沉到 L0**~~ **已解决（2026-12-03）**：不下沉。`aster_forge_config` 增加 `db` feature，依赖 `aster_forge_db`（L1 → L0，方向正确），为 `aster_forge_db::DatabaseConfig` 实现 `ValidatableConfig`；校验规则只保留在 `db` 中，做法与 #187 相同（#197）。前提是 `db → config` 这条依赖先消失，否则会成环，所以 #197 排在第 3 阶段 `config` 搬表（#172）之后。之后产品删掉自己复制的 `DatabaseConfig` 和转换函数。
