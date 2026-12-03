---
title: "RFC 0003：TLS 后端与 rustls 加密实现"
---

| 字段 | 值 |
| --- | --- |
| 编号 | RFC 0003 |
| 状态 | 已接受（2026-12-03） |
| 日期 | 2026-12-03 |
| 跟踪 issue | [#248](https://github.com/AsterCommunity/AsterForge/issues/248) |
| 相关 | RFC 0001（#178）、RFC 0002（#195）、#166、#163、#215、#218 |
| 修订 | 2026-12-03：规则 5 更正，依赖进程默认值的不只 redis，还有 `rustls-ring` 下的 reqwest；改为由 `aster_forge_tls::install_default_provider()` 统一安装 |

## 摘要

Forge 中凡是包装了 TLS 库的 crate，我们称为**驱动 crate**，包括 `aster_forge_http`（reqwest）、`aster_forge_mail`（lettre）、`aster_forge_db`（sqlx，经 sea-orm）和 `aster_forge_redis`（redis-rs）。每个驱动 crate **在编译期自己选择** TLS 后端，三选一：`rustls-aws-lc-rs`、`rustls-ring`、`native-tls`。同一个 crate 开了两个就报 `compile_error!`；不同的 crate 可以选不同的后端。运行时没有任何选择。

rustls 的**加密实现**（aws-lc-rs 或 ring）在整个产品内必须统一，由一个新的 L0 crate `aster_forge_tls` 在编译期保证互斥。**默认、也是 AsterCommunity 产品使用的加密实现是 aws-lc-rs**；ring 只作为兼容选项保留，留给其他依赖 Forge 的项目。

中间 crate（external_auth、metrics、cache、events、config、audit 等）一律不替产品选 TLS，只有产品能选。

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
- aws-lc-rs 提供 FIPS 构建，jsonwebtoken、russh 和 reqwest 默认已经使用它，整个组织统一用一种加密实现，可以减少审计范围。

ring 作为兼容选项保留，给不能使用 aws-lc-rs 的其他 Forge 使用者（例如缺少 C 工具链的构建环境）。AsterCommunity 自己的产品和 Forge 内部代码一律使用 aws-lc-rs。

### 3. 中间 crate 不选

除驱动 crate 以外，任何 crate（external_auth、metrics、cache、events、config、audit 等）都不能打开驱动 crate 的 TLS feature，默认 feature 中也不能。依赖驱动 crate 时必须写 `default-features = false`，否则驱动 crate 的默认 feature（`rustls-aws-lc-rs`）会经由中间 crate 被打开。这和 RFC 0001 中“领域 crate 不选 db 的 TLS”是同一条规则。只有产品能选，而且对每个驱动 crate 只选一次。中间 crate 的测试在 dev-dependencies 或测试集中像产品那样选一个后端。CI 守卫检查这一点。

### 4. 不编任何后端

一个后端都不编是允许的（#163），这时驱动 crate 只能进行明文连接。如果配置要求 TLS（`https://`、`rediss://`、SMTP 的 TLS 模式等），构造阶段返回 `aster_forge_tls` 中定义的唯一一个共享错误 `TlsNotCompiled`，错误信息里写明应该开启哪个 feature。每个 crate 只用一个变体包装它：`Tls(#[source] TlsNotCompiled)`，显示文本固定。

### 5. 进程默认值：只由 `aster_forge_tls` 安装

`aster_forge_tls` 只能看到 Forge 自己的 feature。产品本身或者某个第三方依赖仍然可能直接给 rustls 打开另一个加密实现，这时进程默认值又会变得不确定。依赖进程默认值的驱动路径有两条：redis-rs，以及 `rustls-ring` 下的 reqwest（`rustls-aws-lc-rs` 下 reqwest 会自己回退到 aws-lc-rs）。`aster_forge_tls::install_default_provider()` 安装编译时选定的那个加密实现：先到先得，已经有人安装过就不再改动，绝不会安装产品没有选的加密实现，并用 debug 日志记下实际生效的是哪一个。这两条路径在构造客户端时（启动阶段）调用它：`rustls-ring` 下的 `aster_forge_http`，以及 `aster_forge_redis`。Forge 中只有这一个函数会写 rustls 的进程默认值。

（`aster_forge_auth::initialize_jwt_crypto_provider` 安装的是 jsonwebtoken 自己的加密实现注册表，和 rustls 的进程默认值无关。）

## 产品接入

| 产品 | 需要改的地方 |
| --- | --- |
| AsterDrive | 在 Cargo.toml 中为 http、mail、db、redis 各选一个后端（推荐全部使用 `rustls-aws-lc-rs`）；中间 crate 的 TLS feature 删除；修复后 `rediss://` 不再 panic |
| AsterYggdrasil | 同上 |
| AsterACME | 删除两处 `.tls_backend(TlsBackend::Rustls)`（`crates/aster_acme/src/http_client.rs:21`、`crates/aster_acme_dns_http/src/lib.rs:81`），并改用新的 feature 名称 |

已知风险：在产品接入之前，AsterDrive 和 AsterYggdrasil 只要配置了 `rediss://` 就会 panic。现有部署没有使用 `rediss://`，因此不单独为产品打补丁，在接入时一并修复。

## 实施

| PR | 内容 | 关闭 |
| --- | --- | --- |
| (a) | `aster_forge_tls` + http + external_auth + metrics，取代 #238 | — |
| (b) | mail，取代 #241 | #163 |
| (c) | db + redis（包括 redis 的兜底）+ 其余中间 crate | #166 |

各驱动 crate 的测试计划声明 `exclusive-features`。隔离构建覆盖以下情况：只开 aws-lc-rs、只开 ring、只开 native-tls、都不开、混用后端（http 用 rustls、mail 用 native-tls，必须能构建）、混用加密实现（必须编译失败），以及同时编进两种加密实现时 `rediss://` 客户端不 panic。

## 不采用的方案

| 方案 | 不采用的原因 |
| --- | --- |
| 运行时显式选择（#215 中的 http 和 mail） | 共享的枚举无法反映每个 crate 实际编进了什么，只能产生运行时的 `NotCompiled` 错误，而且每个 crate 都要重复声明错误变体；也没有产品需要在运行时切换 |
| 整个产品只能用一个后端 | 不允许 db 用 rustls、mail 用 native-tls 这类合理的组合；真正需要全产品统一的只有加密实现 |
| 每个 crate 各自选择加密实现 | 二进制里会同时编进两套密码库，进程默认值取决于初始化顺序，也没有实际需求 |
| 只支持 aws-lc-rs | 会断掉不能使用 aws-lc-rs 的其他 Forge 使用者；改为默认 aws-lc-rs、保留 ring 作为兼容选项 |
