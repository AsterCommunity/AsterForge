---
title: "RFC 0004：每个公开项只有一条公开路径，模块文件与模块树一致"
---

| 字段 | 值 |
| --- | --- |
| 编号 | RFC 0004 |
| 状态 | 已实施（2026-12-10） |
| 日期 | 2026-12-10 |
| 跟踪 issue | [#561](https://github.com/AsterCommunity/AsterForge/issues/561) |
| 相关 | RFC 0001（#178）、epic #558（#548–#557） |
| 修订 | 2026-12-22：`aster_forge_auth` 的 feature 按产品选择的组合划分（#692），规则 6 的示例更新，见「修订（2026-12-22）：aster_forge_auth 的 feature 按产品选择的组合划分」 |

## 概要

Forge crate 的每个公开项**只有一条公开路径**。crate 要么通过公开模块暴露一个项，要么从私有模块 re-export 它，两者不能同时存在。具体用哪一种，看 crate 的形态：

- 只有一个领域的 crate，从私有模块把项暴露在根上。
- 有多个领域的 crate，每个领域是一个公开模块，根上不 re-export 这些模块里的东西。

模块文件与模块树一致：`src/` 里不用 `#[path]`，也不用 `mod.rs`。feature 名和模块名都跟着领域走。CI 里的守卫 `scripts/ci/check-public-paths.py` 负责检查路径和文件这两条规则。

## 修订（2026-12-22）：aster_forge_auth 的 feature 按产品选择的组合划分

#692（2026-12-12）把 `aster_forge_auth` 的 feature 改成产品实际会选择的组合：`tokens`、`credentials`、`verification` 和 `flows` 并入 `accounts`，并新增 `invitations`。当前 feature 为 `password`、`accounts`、`mfa`、`external`、`invitations`、`migrations`（另有测试专用 feature）。规则 6 原先拿 `tokens`、`flows`、`verification` 当 auth 领域 feature 示例的写法因此不再成立。

- **原因。** 没有哪个产品只开这四个 feature 中的一个，单独开启也找不到调用方；把账号内核相关的模块合在一个 feature 里，产品只需选择自己真正要用的能力。
- **正文中被取代的部分。** 规则 6 的示例改为当前 feature：`accounts` 同时控制账号内核的公开模块（`accounts`、`browser`、`cookies`、`sessions`、`sign_in`、`tokens`、`verification`、`flows`，并带上 `password` 以构建 `credentials`）；`mfa`、`external` 各自控制同名模块；`password` 只构建 `credentials::PasswordHashRuntime`。模块名不变，但领域模块和 feature 不再一一对应。

## 背景

对所有 crate 的一次布局调查（epic #558）发现了三个相关的问题。

- **一个项有两条路径。** `aster_forge_webdav` 声明了 25 个 `pub mod`，又在根上 re-export 了它们的项，所以 `aster_forge_webdav::lock::DavLockPlan` 和 `aster_forge_webdav::DavLockPlan` 都能编译。`aster_forge_crypto` 的 `hash::sha256_hex` 和 `sha256_hex` 也是这样（已在 #559 修掉）。在 master 50f9305a 上，守卫在 9 个 crate 里数出 746 处这样的 re-export，另有 30 个 `mod.rs` 文件和 3 处 `#[path]`。有两条路径时，调用方会混着用，文档随便挑一条，之后每次挪动都得把两条都留着。
- **只差一个后缀、意思却不同的名字。** 下面这几对相邻模块会误导每个读者：
  - `aster_forge_auth::account`（事务见证）和 `accounts`（账号存储）；
  - `aster_forge_db::lock`（生产代码的行锁）和 `lock_wait`（测试探针）；
  - `aster_forge_config::config_migrations`（`config.toml` 里的键改名）和 `migrations`（数据库迁移）。
- **文件不在模块所在的位置。** `aster_forge_crypto` 用 `#[path]` 把 `password.rs` 挂成 `hash::password`。好几个 crate 用 `mod.rs`，旁边的 crate 却用 `x.rs` 加 `x/`。

1.0 之前改公开路径的代价很小：CHANGELOG 写明这是 break，不留 shim。1.0 之后每条路径都是兼容承诺，所以这套规则必须在第一个稳定版之前落实。

## 规则

### 1. 每个项只有一条公开路径

一个项只通过一条路径公开。

- `pub mod` 本身就是公开路径，它的父模块不再 `pub use` 它里面的东西。
- 私有 `mod`（或 `pub(crate)`）只是放源码的地方。父模块可以 `pub use` 它的项，这条 re-export 就是这个项唯一的公开路径。
- 每一层都适用这条规则。`sessions` 可以 re-export 它的私有文件 `sessions/refresh.rs` 里的项，但不能 re-export 公开的 `sessions::admin` 里的项。
- `pub use` 别的 crate 的项（`pub use sea_orm::DatabaseConnection`）是另一个项的路径，不在这条规则的管辖范围内。Forge crate 不 re-export 其他 Forge crate 的项，调用方直接依赖拥有它的那个 crate。

例外：
- 为宏展开而存在的 `#[doc(hidden)] pub mod` 不属于 API，只要没有东西从它 re-export，就不受此规则约束。从它 re-export 会让它的项多出一条有文档的路径，和别的情况一样被拒绝（2026-12-10 修订，#616）。
- 没有 `prelude` 模块。以后如果有人提议加，需要单独写一份 RFC。

### 2. 由 crate 的形态决定用哪条路径

| 形态 | 例子 | 公开路径 | 模块 |
| --- | --- | --- | --- |
| 一个领域，项不多 | `aster_forge_crypto`、`aster_forge_tls`、`aster_forge_process`、`aster_forge_panic` | 根路径：`aster_forge_crypto::sha256_hex` | 私有，按职责分组（`digest/`、`envelope/`） |
| 多个领域 | `aster_forge_auth`（`accounts`、`sessions`、`sign_in`、`mfa`、`verification`、`flows`、`credentials`、`tokens`）、`aster_forge_webdav`（`transport`、`wire`、`methods`、`discovery`、`ports`）、`aster_forge_config`（`file`、`system`）、`aster_forge_external_auth`、`aster_forge_middleware` | 领域模块：`aster_forge_auth::sessions::Sessions` | 每个领域一个公开模块；领域内部是私有文件，由领域模块 re-export |

在多领域的 crate 里，根上只放不属于任何单一领域的东西：全 crate 共用的错误和标识类型，以及每个领域都要用的连接或见证类型。它们从私有的 `shared` 模块 re-export，或者直接声明在根上。

模块之间互不相关的工具箱式 crate（`aster_forge_utils`）属于第二种形态：每个工具是一个公开模块，根上什么都不 re-export。

形态不明显的 crate，在它的 AGENTS.md 里写明属于哪一种。

### 3. 先按领域分，再按框架和后端分

模块以它服务的领域命名，框架或后端的变体放在领域模块里面：写成 `cors/{actix, axum}`，而不是 `actix/cors` 和 `axum/cors`。由 feature 控制的变体，是所属领域下带 `#[cfg(feature = "...")]` 的子模块。

### 4. 相邻模块不用几乎一样的名字

意思不同的相邻模块，名字不能只差一个后缀、前缀或单复数（`account`/`accounts`、`lock`/`lock_wait`、`config_migrations`/`migrations`、`recovery`/`recovery_file`）。要么把其中一个改成能说明它是什么的名字，要么把两个分别放到能说明用途的父模块下。

测试支撑统一放在 `testing` 模块里，由 `test-support` feature 控制（`aster_forge_db::testing::{interleave, lock_wait, statement_log}`），不和生产模块一起平铺在根下。

### 5. 模块文件与模块树一致

- 有子模块的模块写成 `x.rs` 加目录 `x/`，不用 `mod.rs`。
- `src/` 里不用 `#[path]`。`tests/` 下的集成测试保留 `#[path]`（测试 target 的根会在自身旁边解析 `mod x;`，见 #303）。
- 200 行及以上的内联模块拆成单独的文件：测试拆到 `x/tests.rs`，代码拆成子模块。1000 行的文件上限（#303）不变。

### 6. feature 名跟着领域走

控制某个领域模块的 feature，用这个模块的名字（`aster_forge_auth` 的 `mfa`、`external`；`accounts` 是账号内核的 feature，覆盖 `accounts`、`sessions`、`sign_in`、`tokens`、`verification`、`flows` 等模块，见「修订（2026-12-22）」）。只为被另一个 feature 带上而存在、从没有人单独开启的 feature，并入那个 feature。只用于测试的 feature 以 `-tests` 结尾，或者就叫 `test-support`。crate 的 `default` feature 为空，除非有 RFC 另行规定（RFC 0003 的 `redis-rustls` 就是这种情况）。

## 落实

守卫 `scripts/ci/check-public-paths.py` 在 `rust.yml` 的 policies job 里运行。它用 tree-sitter 读取每个 `src/`，遇到以下情况就失败：
- `pub use` 了同一位置声明的 `pub mod` 里的项，包括 `#[doc(hidden)] pub mod`；以及同一模块既整体 re-export 一个 crate、又 re-export 它的某个项（`pub use redis;` 加 `pub use redis::aio::ConnectionManager;`）（规则 1）；
- `pub use` 了别的 `aster_forge_*` crate 的项（规则 1 最后一点）。crate 自己的过程宏伴生 crate（`aster_forge_config` re-export `aster_forge_config_macros::ValidateConfig`）算它自己的一部分。rustc 和 clippy 都表达不了这条：`clippy::pub_use` 拒绝所有 `pub use`，也没有 lint 知道哪些 crate 是 Forge 的（#616）；
- 并列声明的两个模块，名字只差一个 `s`，或者一个是另一个加前缀（`<other>_`）或加后缀（`_<other>`）（规则 4）。判断依据是模块树（同一个文件或同一个内联模块里的 `mod` 声明），不是文件名。测试模块（`#[cfg(test)]`、`tests`、`*_tests`，以及测试文件里声明的模块）不受此限。按设计就相关的一对模块列在守卫的 `ALLOWED_PAIRS` 表里，并写明理由，例如 middleware 的 `metrics` / `metrics_auth`。表里某一对如果已经不存在，CI 会失败，所以这张表只记现存的组合；
- `src/` 里的模块用了 `#[path]`（规则 5）；
- 存在 `mod.rs` 文件（规则 5）。

规则 2、3、6 要靠判断，由 review 负责；名字检查看不出来的规则 4 情况（两个意思几乎相同的名字）也一样。守卫分不清什么是领域、什么是工具。

还违反守卫规则的 crate 列在守卫的 `PENDING` 表里，每个都附上它的布局 issue。这些 crate 的问题只打印、不让 CI 失败；如果表里某个 crate 已经没有问题了，CI 会失败，直到把这一项删掉。这张表只减不增：修好某个 crate 的 PR 同时删掉它那一项，不许新增条目。#616 新增的两项检查发现的 re-export 另有一张表 `PENDING_REEXPORTS`，每个 `(文件, 名字)` 一项，附上去掉它的 issue（#611、#615），规则相同。

## 迁移

epic #558 下面每个 issue 对应一个 PR，逐个 crate 迁移。迁移都是纯挪动：用 `git mv`，不改逻辑，不留 shim，也不加 `#[deprecated]` 别名。其他 crate 里调用方的改动、文档（中英文）、AGENTS.md 和 CHANGELOG 都放在同一个 PR 里。全部随 0.1.0-beta.1 发布。

AsterDrive 和 AsterYggdrasil 直接按新路径接入 beta.1，import 只需要改一次。

## 被否决的方案

- **全部 re-export 到根上，模块也保持公开。** 这正是本 RFC 要去掉的现状：每个项两条路径，调用方无从得知哪一条是正式的。
- **所有 crate 都用根路径。** 像 `aster_forge_auth` 这样的 crate 有 8 个领域。平铺在根上会看不出一个项属于哪个领域；名字一撞就得加前缀（`AccountStoreError`、`SessionStoreError`），而模块路径本身就能说明这一点。
- **所有 crate 都用模块路径。** 对只有一个领域的 crate 来说，`aster_forge_crypto::digest::sha256_hex` 多出来的那一段不携带任何信息。
- **用 lint 代替守卫。** rustc 和 clippy 都没有检查"一个项能通过两条公开路径访问"的 lint（`clippy::module_name_repetitions` 管的是名字，不是路径）。在语法树上写一个守卫是最省事的落实办法。
