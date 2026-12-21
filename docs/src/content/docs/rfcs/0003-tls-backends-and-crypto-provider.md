---
title: "RFC 0003：TLS 后端与 rustls 加密实现"
---

| 字段 | 值 |
| --- | --- |
| 编号 | RFC 0003 |
| 状态 | 已接受（2026-12-03） |
| 日期 | 2026-12-03 |
| 跟踪 issue | [#248](https://github.com/AsterCommunity/AsterForge/issues/248) |
| 相关 | RFC 0001（#178）、RFC 0002（#195）、#166、#163、#215、#218、#293 |
| 修订 | 2026-12-03：规则 5 更正，依赖进程默认值的不只 redis，还有 `rustls-ring` 下的 reqwest；改为由 `aster_forge_tls::install_default_provider()` 统一安装；同日：规则 5 改为只由 feature 决定，Forge 在编译期检查 rustls中只编进一个加密实现，运行时不安装任何东西；2026-12-04：#269 将 JWT 迁移到 Forge HMAC；2026-12-06：新增「数据库后端」一节（#293）：`sqlite`、`postgres`、`mysql` 和 TLS 后端一样只选一次，选在 `aster_forge_db_migration` 或 `aster_forge_db` 上；2026-12-08：移除 ring 支持，见「修订（2026-12-08）：移除 ring」一节；同日：Redis 使用方默认选 rustls，见「修订（2026-12-08）：Redis 默认开 TLS」一节（#386） |

## 摘要

Forge 中凡是包装了 TLS 库的 crate，我们称为**驱动 crate**，包括 `aster_forge_http`（reqwest）、`aster_forge_mail`（lettre）、`aster_forge_db`（sqlx，经 sea-orm）和 `aster_forge_redis`（redis-rs）。每个驱动 crate **在编译期自己选择** TLS 后端，至多选一个：`rustls-aws-lc-rs`（默认）或 `native-tls`。同一个 crate 开了两个就报 `compile_error!`；不同的 crate 可以选不同的后端。运行时没有任何选择。`rustls-ring` 曾是第三个选项，rustls 弃用该 provider 后，2026-12-08 的「修订（2026-12-08）：移除 ring」将其删除。

rustls 的**加密实现**是 aws-lc-rs，并在整个产品内保持统一；L0 crate `aster_forge_tls` 在编译期检查，任何依赖直接给 rustls 打开第二个 provider 都会让构建失败。该探针只在构建里选中了 rustls 后端时才编译（任何驱动选 `rustls-aws-lc-rs` 都会转发打开 `aster_forge_tls` 的 `aws-lc-rs` feature，由它编译探针），构建里没有 rustls 后端时探针不生效。**默认、也是 AsterCommunity 产品使用的加密实现是 aws-lc-rs**；曾经的 ring 选项已随上述修订删除，Forge 中不再可选。

中间 crate（external_auth、metrics、cache、events、config、audit 等）一律不替产品选 TLS，只有产品能选。

## 修订（2026-12-08）：移除 ring

Forge 不再支持 rustls 的 ring 加密实现。**aws-lc-rs 是唯一的 rustls 加密实现**，每个驱动 crate 在 `rustls-aws-lc-rs`（默认）和 `native-tls` 中最多选一个。

- **原因。** rustls 0.23.48 因 ring 不支持后量子密钥交换弃用了它的 ring provider（[rustls#3487](https://github.com/rustls/rustls/pull/3487)，2026-12-03 合并：`crypto::ring::default_provider` 标为 `#[deprecated]`，"no support for post-quantum algorithms"），rustls main（0.24 线）已删除它（[rustls#3499](https://github.com/rustls/rustls/pull/3499)，2026-12-07 合并），维护者表示不再维护。Forge 的 ring 测试集用 `-D warnings` 跑 Clippy，因这个弃用而失败。
- **移除的 feature。** `aster_forge_http`、`aster_forge_mail`、`aster_forge_db`、`aster_forge_db_migration`、`aster_forge_redis` 的 `rustls-ring`；`aster_forge_tls` 的 `ring`。不保留别名（1.0 之前）。迁移：改用默认的 `rustls-aws-lc-rs`；构建环境编不了 aws-lc-rs 时用 `native-tls`。
- **正文中被取代的部分。** 规则 1 的 feature 从三个变为两个。规则 2 的 `aster_forge_tls` 只剩 `aws-lc-rs`，两个加密实现同时打开的 `compile_error!` 随之删除；「ring 作为兼容选项保留」以及不采用方案中的「只支持 aws-lc-rs」不再成立。规则 5 的编译期检查保留，现在只检查没有依赖给 rustls 打开 ring；reqwest `rustls-no-provider` 的说明和 `aster_forge_http` 里调用 `ClientConfig::builder()` 的做法随 `rustls-ring` 一起删除，检查所依赖的模块名改由 `mixed-provider-consumers` 测试集钉住。ring 的测试集（`tls-rustls-ring`、`provider-ring`、`providers-both-rejected`）已删除。
- **测试构建。** dev-dependency `testcontainers` 和 `rcgen` 改用各自的 aws-lc-rs feature，Forge 的任何构建都不再带进 ring：`cargo tree --workspace --all-features -e normal,build,dev --target all -i ring` 为空。
- **后续。** rustls 0.24 构造 `ClientConfig`、`ServerConfig` 时必须显式传入 `CryptoProvider`，所以 Forge 升级到 rustls 0.24 时，需要重新审视规则 5 中按 feature 推出进程默认值的做法。这不在本次修订范围内。

## 修订（2026-12-08）：Redis 默认开 TLS

产品使用 Redis 所经过的 `aster_forge_cache`、`aster_forge_events`、`aster_forge_config` 各增加一个**默认** feature：`redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]`（#386）。

- **原因。** 按规则 3，产品要用 `rediss://`，还得另外依赖 `aster_forge_redis` 并在上面选后端。AsterYggdrasil 接入 beta.1 时没有这一行，`rediss://` 因此失效（构造时报 `TlsNotCompiled`）；AsterDrive 多写这一行也只是为了它。产品需要的是 rustls，所以在产品本来就依赖的这几个 crate 上把它设为默认。
- **做法。** 这是弱依赖 feature（`?/`），只在 crate 的 Redis feature（`redis`、`redis-pubsub`）开启时生效，不开 Redis 就不编译 TLS。Cargo 把它合并到同一个 `aster_forge_redis` 上，三个 crate 里有一个保留默认 feature 并开启 Redis feature 就够了。
- **退出路径仍是显式的。** 要 `native-tls` 或不要 TLS 的产品，在用到的这几个 crate 上都写 `default-features = false`，再照旧在 `aster_forge_redis` 上选。保留默认又选 `native-tls`，会触发 `aster_forge_redis` 两个后端同开的 `compile_error!`，错误里写明两个 feature；驱动 crate 上「二选一或都不选」的规则不变。
- **正文中被取代的部分。** 规则 3 多一个例外：这三个 crate 可以经默认 feature 做这一个 forward。规则 3 的其余内容不变并有扩展：其他 Forge crate，以及这三个 crate 之间（config 依赖 events），依赖它们时一律 `default-features = false`，也不开 `redis-rustls`，这样产品关掉的默认不会被 Forge 内部的依赖边重新打开。两条都由 `check-db-tls-selection.py` 检查。`aster_forge_config` 和 `aster_forge_events` 的 workspace 依赖项和 cache 一样改为 `default-features = false`。
- **测试。** 每个 crate 有 `redis-tls-default` 测试集（开 Redis feature 且保留默认：`rediss://` 能通过客户端构造）和 `redis-tls-none` 测试集（`default-features = false`：`TlsNotCompiled`）；`aster_forge_redis` 的 `tls-selection` 测试集构建隔离的消费者，验证保留默认且没有 `aster_forge_redis` 依赖时只有 rustls + aws-lc-rs，再加 `native-tls` 时报编译错误。

## 背景

### 原来的问题（#166）

Forge 的很多 crate 各自都提供一对 TLS feature（db 的 `rustls`/`native-tls`、cache 和 events 的 `redis`/`redis-native-tls`、config 的 `redis-pubsub`/`redis-pubsub-native-tls` 等），但没有任何一个会拒绝两个同时打开的构建。Cargo 会合并 feature，产品可能在毫不知情的情况下同时编进两套 TLS。这时到底用哪一套，由底层库自己的优先规则决定（#215 在锁定版本上实测）：

| 库 | 两套都编进来时谁生效 | 能否按连接选 |
| --- | --- | --- |
| sqlx 0.9.1 | native-tls，rustls 被忽略 | 不能 |
| redis 1.8.3 | rustls | 不能 |
| reqwest 0.13.5 | 默认 native-tls | 能 |
| lettre 0.11.24 | rustls | 能 |

于是产品选了 rustls，二进制里却仍然带着 OpenSSL，musl 和静态构建都会失败。另外 `redis-native-tls` 在转发 feature 时顺带打开了同名的 `redis` feature，选 native 时实际用的还是 rustls（已在 #215 修复）。`aster_forge_mail` 不开任何 TLS feature 时则无法编译（#163）。

### 中间走过的弯路

#215 规定默认用 rustls，sqlx 和 redis 两套同开时 `compile_error!`；但 reqwest 和 lettre 能按连接选，于是 http 和 mail 改成了**运行时显式选择**（`.tls_backend(…)`，不选就返回 `TlsBackendNotChosen`）。随后为了让多个 crate 共用同一个选择枚举，枚举变体不能再受 feature 控制，“选了一个没编进来的后端”只能变成运行时的 `NotCompiled`；http、mail、metrics、redis 又各自声明了一套相同的错误变体。

根本原因有两个：Cargo 的 feature 只能由依赖方传给被依赖方，并且会合并，一个 crate 的 `cfg` 只能看见它自己的 feature；另一个是把“库能按连接选”误当成了“我们需要按连接选”，而实际上没有任何产品需要同一个驱动 crate 在运行时切换后端。

### 加密实现的问题

依赖图里只有一个 `rustls` crate。只有在恰好编进一个加密实现时，rustls 才能推出进程级的默认加密实现。sqlx 构造配置时显式传入加密实现（`builder_with_provider`）。redis-rs 1.8.3 用的是 `rustls::ClientConfig::builder()`（`connection.rs:1227`），依赖进程默认值。reqwest 0.13.5 的 `rustls` feature 就是 aws-lc-rs；要用 ring 只能开 `rustls-no-provider`，这时它读取进程默认值，读不到就 panic（`src/async_impl/client.rs:2499-2507`）。lettre 优先使用已安装的默认值，没有时才用自己编进来的那个（`src/rustls_crypto.rs`）。

目前的默认构建中，lettre 的 `tokio1-rustls-tls` 和 sea-orm 的 `runtime-tokio-rustls`（映射到 sqlx 的 `tls-rustls` → `tls-rustls-ring`）会带进 ring，http 默认用 aws-lc-rs。AsterDrive 和 AsterYggdrasil 的构建里两者都有。因此只要把 Redis 地址配置成 `rediss://`，构造 Redis 客户端时就会 panic。现有部署都没有使用 `rediss://`，所以至今没有暴露。

## 规则

### 1. 驱动 crate 在编译期自己选后端

| 驱动 crate | 底层库 | feature（三选一） | 默认 |
| --- | --- | --- | --- |
| `aster_forge_http` | reqwest | `rustls-aws-lc-rs` \| `rustls-ring` \| `native-tls` | `rustls-aws-lc-rs` |
| `aster_forge_mail` | lettre | 同上 | `rustls-aws-lc-rs` |
| `aster_forge_db` | sqlx（经 sea-orm） | 同上 | `rustls-aws-lc-rs` |
| `aster_forge_redis` | redis-rs | 同上 | `rustls-aws-lc-rs` |

- 同一个 crate 开了两个，由该 crate 报 `compile_error!`，错误信息指出冲突的 feature，并提示对默认开启了另一个 feature 的依赖设置 `default-features = false`。
- 不同的驱动 crate 可以选不同的后端。例如 db 和 http 用 rustls、mail 用 native-tls，是合法的。
- 运行时没有任何选择：没有 `.tls_backend(…)`，没有 `TlsBackendNotChosen` / `TlsBackendNotCompiled`。每个驱动 crate 按自己编进来的后端，调用底层库对应的显式接口（reqwest 按客户端选择，lettre 用 `build_rustls` / `build_native`，sqlx 和 redis 由 feature 决定）。
- 在 `rustls-aws-lc-rs` 下，依赖树里不能出现 ring：db 必须直接使用 sqlx 的 `tls-rustls-aws-lc-rs`，不能用 sea-orm 的 `runtime-tokio-rustls`；lettre 必须走它的 aws-lc-rs 路径。CI 守卫检查每个驱动 crate 在默认构建下 `cargo tree -e normal -i ring` 为空。

### 2. 加密实现在整个产品内统一

新的 L0 crate `aster_forge_tls` 只负责加密实现：feature `aws-lc-rs` \| `ring`，两者同时打开时报 `compile_error!`。每个驱动 crate 的 `rustls-aws-lc-rs` 会同时打开 `aster_forge_tls/aws-lc-rs`，`rustls-ring` 会同时打开 `aster_forge_tls/ring`，`native-tls` 不涉及它。不管 feature 经过哪条依赖路径打开，最后都会在这里汇合；只要两个驱动 crate 选了不同的加密实现，就编译失败。

**默认、并且推荐使用 aws-lc-rs。** 理由：
- ring 有过供应链断档：RUSTSEC-2025-0007（2025-02-20，“ring is unmaintained”）在维护权转移后撤回；RUSTSEC-2025-0010 宣布 0.17 之前的版本不再维护。aws-lc-rs 由 AWS 维护。
- aws-lc-rs 提供 FIPS 构建，russh 和 reqwest 默认已经使用它，整个组织统一用一种加密实现，可以减少审计范围。

ring 作为兼容选项保留，给不能使用 aws-lc-rs 的其他 Forge 使用者（例如缺少 C 工具链的构建环境）。AsterCommunity 自己的产品和 Forge 内部代码一律使用 aws-lc-rs。

### 3. 中间 crate 不选

除驱动 crate 以外，任何 crate（external_auth、metrics、cache、events、config、audit 等）都不能打开驱动 crate 的 TLS feature，默认 feature 中也不能。依赖驱动 crate 时必须写 `default-features = false`，否则驱动 crate 的默认 feature（`rustls-aws-lc-rs`）会经由中间 crate 被打开。这和 RFC 0001 中“领域 crate 不选 db 的 TLS”是同一条规则。只有产品能选，而且对每个驱动 crate 只选一次。中间 crate 的测试在 dev-dependencies 或测试集中像产品那样选一个后端。CI 守卫检查这一点。

### 4. 不编任何后端

一个后端都不编是允许的（#163），这时驱动 crate 只能进行明文连接。如果配置要求 TLS（`https://`、`rediss://`、SMTP 的 TLS 模式等），构造阶段返回 `aster_forge_tls` 中定义的唯一一个共享错误 `TlsNotCompiled`，错误信息里写明应该开启哪个 feature。每个 crate 只用一个变体包装它：`Tls(#[source] TlsNotCompiled)`，显示文本固定。

### 5. 进程默认值：只由 feature 决定，运行时不安装任何东西

rustls 在**恰好编进一个**加密实现时，根据 crate feature 自动确定进程默认值（`crypto/mod.rs:245-267`）。依赖进程默认值的路径（redis-rs，以及 `rustls-ring` 下的 reqwest）因此不需要任何人在运行时安装。唯一的风险是产品或第三方依赖给 rustls 开了另一个加密实现，使自动选择失效（redis-rs 随后 panic）。Forge 在**编译期**排除这种情况：

```rust
// aster_forge_tls，选定 aws-lc-rs 时（ring 时对称）
mod fallback { pub mod ring {} }
use fallback::*;
use rustls::crypto::*;      // 只有当 rustls 也编进了 ring，才会导入 rustls::crypto::ring
use ring as _;              // 两个 `ring` 同时存在 → E0659（名称歧义），编译失败
```

- rustls 的 `crypto::ring` 和 `crypto::aws_lc_rs` 模块只在对应 feature 打开时存在，而 feature 来自整个依赖图，所以这个检查能发现任何依赖带进来的第二个加密实现。能编译通过，就说明 rustls 中只有一个加密实现，自动选择一定成功。
- 报错位置的注释说明原因，并给出排查命令：`cargo tree -e features -i rustls`。
- **运行时不需要调用任何函数**，也没有凭证类型：没有 `install_default_provider`、`TlsProvider` 或 `TlsProviderConflict`。Forge 从不选择加密实现。
- 一处说明：reqwest 0.13.5 在 `rustls-ring`（`rustls-no-provider`）下只读取**已安装**的默认值（`client.rs:721`），不会按 feature 自动推断，读不到就 panic（`:2499`）。因此 `aster_forge_http` 在 `rustls-ring` 下构建客户端前，会先调用一次 `rustls::ClientConfig::builder()`，触发 rustls 自己按 feature 推断并安装默认值，和 redis-rs 走的是同一条路径。结果完全由 feature 决定，Forge 并不做选择。
- rustls 的 `custom-provider` feature 会关闭自动选择，不支持。
- 依赖 rustls 公开的模块名；有测试固定住这一点，升级 rustls 时如果模块名变化，测试会失败。

`aster_forge_auth` 的 JWT 签名和验签由 `aster_forge_crypto` 的 HMAC 提供。这里的规则只约束 rustls。

2026-12-22（#465）补充非对称验签边界：OAuth/OIDC ID Token 的 RS256、PS256、ES256、ES384 与 EdDSA（仅 Ed25519）统一由 `aster_forge_crypto` 的受控 facade 调用 aws-lc-rs；`aster_forge_oauth` 及其他 crate 不直接依赖 aws-lc-rs、RSA、ECDSA 或 Ed25519 实现。这条密码学依赖与 rustls 的 TLS provider 选择相互独立：即使 HTTP 驱动选 native-tls，OIDC 验签仍使用 aws-lc-rs。它不会启用 rustls、ring 或新的 TLS 后端。

等 redis-rs 可以接收调用方构造的 rustls 配置以后（redis-rs#2601，跟踪 #249），再评估是否还需要依赖进程默认值。

## 数据库后端（#293）

一个构建编进哪些数据库驱动，和 TLS 后端走同一套规则：由拥有它的 crate 选，只选一次，其他 crate 一律不管。只用 SQLite 的程序从此不再编译 PostgreSQL、MySQL 驱动和数据库 TLS（实测一个只跑一条查询的程序：三种后端 7.36 MB，只开 SQLite 3.16 MB）。

### 1. 每种后端一个 feature，只在拥有者上

| Feature | `aster_forge_db` 开启 | `aster_forge_db_migration` 开启 |
| --- | --- | --- |
| `sqlite` | sea-orm 的 `sqlx-sqlite` 和 `sqlite-use-returning-for-3_35` | `aster_forge_db/sqlite`、sea-orm-migration 的 `sqlx-sqlite` |
| `postgres` | sea-orm 的 `sqlx-postgres`、sqlx | `aster_forge_db/postgres`、sea-orm-migration 的 `sqlx-postgres` |
| `mysql` | sea-orm 的 `sqlx-mysql`、sqlx | `aster_forge_db/mysql`、sea-orm-migration 的 `sqlx-mysql` |

- 名字用 Forge 自己的词（URL scheme、`DbMetricBackend`、RFC 0002 的 `services`）；sqlx 和 sea-orm 的 `sqlx-*` 名字是实现细节。
- 后端可以叠加：任意组合都能构建，没有 `exclusive-features` 分组。
- `default` 开启全部三种和 `rustls-aws-lc-rs`，按默认 feature 依赖拥有者的产品保留所有后端。
- `mysql` 只表示 MySQL。MariaDB 不受支持（#174）：`mariadb://` 仍是不支持的 scheme，也不开启 sea-orm 的 `mariadb-use-returning`。
- 数据库 TLS feature 只经网络后端作用到 sqlx（`sqlx?/tls-…`，`postgres` 和 `mysql` 开启 sqlx）：只开 SQLite 的构建不编数据库 TLS。rustls feature 仍然选定产品范围内的 `aster_forge_tls` 加密实现（规则 2）。
- `sqlite` 同时开启 sea-orm 的 `sqlite-use-returning-for-3_35`，所以不论是否链接 migration，SQLite 的插入和更新都走 `RETURNING` 路径（见 5）。

### 2. 只选一次：依赖 `aster_forge_db_migration` 的产品选在它上面，否则选在 `aster_forge_db` 上

`aster_forge_db_migration` 把每个后端转发给 `aster_forge_db`，所以迁移 crate 的后端不会比连接 crate 少。反过来，`aster_forge_db` 有而 `aster_forge_db_migration` 没有的后端会让构建失败：sea-orm-migration 按后端编译它的表探测，那个后端上的迁移会失败（sea-orm-migration 的 `get_current_schema` 甚至会 panic）。检查在编译期进行（按执行层级排序），借助 Cargo 的 `links` 元数据：

- `aster_forge_db` 声明 `links = "aster_forge_db"`（不是 native 库），build script 输出 `cargo::metadata=backends=<编进的后端>`；
- `aster_forge_db_migration` 的 build script 读 `DEP_ASTER_FORGE_DB_BACKENDS`，自己缺的每个后端都输出一条 `cargo::error`，写明要在 `aster_forge_db_migration` 上开哪个 feature。

### 3. 中间 crate 不选

和规则 3 一样，其他 Forge crate 依赖 `aster_forge_db` 和 `aster_forge_db_migration` 时一律 `default-features = false`、不开后端 feature，也不开 sea-orm、sea-orm-migration 的 `sqlx-*` 或 sqlx 的数据库 feature。workspace 里的 `sea-orm`、`sea-orm-migration`、`sqlx` 不带驱动 feature，继承它们不会选中任何后端。dev-dependencies 和测试集像产品一样选后端。`scripts/ci/check-db-tls-selection.py` 在 `cargo metadata` 和根 manifest 上检查这一点，`scripts/ci/check-db-runtime-isolation.py` 检查领域 crate 的 `store` 依赖树里没有数据库驱动。

产品自己也不应该开 sea-orm 的 `sqlx-*`。Forge 的错误分类按 Forge 的 feature 编译，产品打开一个 Forge 没编进的后端的连接时，这个后端的锁超时和死锁分类就不存在。

### 4. 不编任何后端：能构建，所有 URL 在启动时失败

一个后端都不开也能编译：中间 crate、docs.rs 和 `cargo publish` 的校验构建都不带后端编译 `aster_forge_db`，所以没有 `compile_error!`。URL 写的后端没编进来时，`DatabaseConfig::validate()` 返回 `DbConfigProblem::BackendNotCompiled { backend, feature }`（#611 前是 `DbError::BackendNotCompiled`），写明要开启的 feature。它在配置加载时执行（`aster_forge_config` 也会调用），`DatabaseOpen::open` 在连接前还会再执行一次。这是规则 4 在后端上的同一形态。

### 5. 已知上游限制：sea-orm-migration 的默认 feature

sea-orm-migration 2.0.4 依赖 sea-orm 时没有写 `default-features = false`。所以任何带 `aster_forge_db_migration` 的构建都会带上 sea-orm 的默认 feature（`with-json`、`with-uuid`、`with-time`、`with-rust_decimal`、`stream`、`sqlite-use-returning-for-3_35`）和 `schema-sync`（sea-schema）。实测代价是多 14 个 crate、每个二进制大 0.18 到 0.39 MB。Forge 不打补丁：`[patch]` 只对根 workspace 生效，Forge 的测试会和产品构建不一致。会改变行为的部分是 SQLite 的 `RETURNING`，已经由 `aster_forge_db` 的 `sqlite` feature 显式开启，不再取决于是否链接 migration。

### 测试集

`aster_forge_db` 和 `aster_forge_db_migration` 为每种后端单独、以及不带后端各声明一个测试集（RFC 0002）。每个都有一个隔离 consumer 构建，workspace 内的 feature 合并因此掩盖不了缺失的 feature；另外在 workspace 内跑测试和 Clippy。一个 fixture 构建固定 `links` 检查的两个方向。领域 crate 在 dev-dependencies 里选后端，它们的测试集不变。

### 产品接入

| 产品 | 需要改的地方 |
| --- | --- |
| AsterDrive | 在 `aster_forge_db_migration` 上选一次后端（用默认 feature，或 `features = ["sqlite", "postgres", "mysql"]`），`aster_forge_db` 上不另选后端。从自己的 sea-orm 和迁移 crate 的 sea-orm-migration 中删掉 `sqlx-mysql`、`sqlx-postgres`、`sqlx-sqlite`。Drive 发布三种后端期间，它依赖驱动的代码（只针对 SQLite 的 CLI 和 migration）照常编译 |
| AsterYggdrasil | 同上：从 workspace 的 sea-orm 和 `aster_yggdrasil_migration` 的 sea-orm-migration 中删掉 `sqlx-*`，在 `aster_forge_db_migration` 上选后端 |
| AsterACME | 不用改：它不依赖 `aster_forge_db`。将来如果要用数据库存状态，只选用到的后端，例如 `default-features = false, features = ["sqlite"]` |

产品是否发布单一后端的构建，由各产品自己决定，不在本 RFC 范围内。

### 不采用的方案

| 方案 | 不采用的原因 |
| --- | --- |
| 沿用 sea-orm 的名字（`sqlx-sqlite`、`sqlx-postgres`、`sqlx-mysql`） | 它们指向 sqlx 这个实现细节，还暗示提供 sqlx 的整套 feature |
| 默认不带任何后端 | 现有产品升级就会坏；默认三种全开最安全，小程序自己关掉 |
| 不带后端时 `compile_error!` | 每个中间 crate、docs.rs 和 `cargo publish` 的校验构建都得替产品选一个后端 |
| db 和 db_migration 不一致时在运行时检查 | 编译错误更强（按执行层级排序），代价只是一个 `links` 键和一个 build script |
| 用 `[patch]` 去掉 sea-orm-migration 的默认 feature | 只对 Forge 的 workspace 生效，测试会和产品构建不一致 |

## 产品接入

| 产品 | 需要改的地方 |
| --- | --- |
| AsterDrive | 在 Cargo.toml 中为 http、mail、db、redis 各选一个后端（推荐全部使用 `rustls-aws-lc-rs`）；中间 crate 的 TLS feature 删除；删除启动时的 `initialize_jwt_crypto_provider()` 调用；修复后 `rediss://` 不再 panic |
| AsterYggdrasil | 同上 |
| AsterACME | 删除两处 `.tls_backend(TlsBackend::Rustls)`（`crates/aster_acme/src/http_client.rs:21`、`crates/aster_acme_dns_http/src/lib.rs:81`），并改用新的 feature 名称 |

已知风险：在产品接入之前，AsterDrive 和 AsterYggdrasil 只要配置了 `rediss://` 就会 panic。现有部署没有使用 `rediss://`，因此不单独为产品打补丁，在接入时一并修复。

## 实施

| PR | 内容 | 关闭 |
| --- | --- | --- |
| (a) | `aster_forge_tls` + http + external_auth + metrics，取代 #238 | — |
| (b) | mail，取代 #241 | #163 |
| (c) | db + redis + 其余中间 crate | #166 |

各驱动 crate 的测试计划声明 `exclusive-features`。隔离构建覆盖以下情况：只开 aws-lc-rs、只开 ring、只开 native-tls、都不开、混用后端（http 用 rustls、mail 用 native-tls，必须能构建）、混用加密实现（必须编译失败），以及同时编进两种加密实现时 `rediss://` 客户端不 panic。

## 不采用的方案

| 方案 | 不采用的原因 |
| --- | --- |
| 运行时显式选择（#215 中的 http 和 mail） | 共享的枚举无法反映每个 crate 实际编进了什么，只能产生运行时的 `NotCompiled` 错误，而且每个 crate 都要重复声明错误变体；也没有产品需要在运行时切换 |
| 整个产品只能用一个后端 | 不允许 db 用 rustls、mail 用 native-tls 这类合理的组合；真正需要全产品统一的只有加密实现 |
| 每个 crate 各自选择加密实现 | 二进制里会同时编进两套密码库，进程默认值取决于初始化顺序，也没有实际需求 |
| 只支持 aws-lc-rs | 会断掉不能使用 aws-lc-rs 的其他 Forge 使用者；改为默认 aws-lc-rs、保留 ring 作为兼容选项 |
