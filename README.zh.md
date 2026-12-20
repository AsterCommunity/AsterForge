<p align="center">
  <img src="docs/public/favicon.svg" alt="AsterForge" width="112" />
</p>

<h1 align="center">AsterForge</h1>

<p align="center">
  AsterCommunity 共享的 Rust 服务内核。
  <br />
  为 AsterDrive、AsterYggdrasil 及其他 Aster 服务提供存储、认证、邮件、后台任务、运行时生命周期与传输层的产品无关机制。
</p>

<p align="center">
  <a href="https://forge.docs.astercosm.com/"><img alt="文档站点" src="https://img.shields.io/badge/docs-Starlight-0F766E?logo=astro&logoColor=white"></a>
  <a href="https://codecov.io/github/AsterCommunity/AsterForge"><img alt="Coverage" src="https://codecov.io/github/AsterCommunity/AsterForge/graph/badge.svg?token=IefDQVj2y6"></a>
  <a href="https://forge.docs.astercosm.com/en/"><img alt="English Overview" src="https://img.shields.io/badge/overview-English-2563EB"></a>
  <a href="https://forge.docs.astercosm.com/guide/"><img alt="中文指南" src="https://img.shields.io/badge/guide-中文-E11D48"></a>
  <a href="https://forge.docs.astercosm.com/crates/"><img alt="Crate 文档" src="https://img.shields.io/badge/crates-reference-059669"></a>
  <img alt="Status pre-1.0" src="https://img.shields.io/badge/status-pre--1.0-F59E0B">
  <img alt="MSRV 1.95" src="https://img.shields.io/badge/MSRV-1.95-B7410E?logo=rust&logoColor=white">
  <img alt="License MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0F172A">
</p>

<p align="center">
  <a href="README.md">English</a> | 中文
</p>

## AsterForge 是什么？

AsterForge 是一个 Rust crate workspace，存放每个 Aster 服务都需要、又容易在细节上写错的基础设施：数据库正确性、认证原语、邮件 outbox、后台任务与租约，以及按顺序启动和停止它们的运行时生命周期。AsterDrive、AsterYggdrasil 等产品基于它构建，不再各自维护一份副本。

Forge 只放机制，不放产品语义。权限、面向用户的 API 行为、产品实体、任务 payload、审计 action 枚举和业务 repository 都留在产品仓库。Forge 提供多个产品以同一形态需要的部分：共享表及其 store、重试/认领/租约规则，以及跨进程协调。

## 提供什么

- **存储正确性。** 写事务锁住它读过的行（`SELECT ... FOR UPDATE`，SQLite 上 `BEGIN IMMEDIATE`）；store 时钟读时间前必须先拿到锁见证；事务性的 `_in` 方法只接受事务，不接受连接池。
- **领域自有表的迁移。** 每张 Forge 表归它所属领域的 crate，连同 entity、store 和迁移条目。产品 extend 自己用到的领域；Forge 的条目记录在独立的历史表里，先于产品自己的迁移执行，schema 校验通过之后才能构造任何 store。
- **认证原语。** 带 refresh 轮换的 JWT 会话、密码哈希、登录退避、MFA（TOTP 与恢复码）、带发送冷却的一次性验证 token，以及 OIDC/OAuth2 provider 驱动和外部登录流程。
- **邮件 outbox。** 模板、与业务写入一起提交的幂等事务性 outbox、带重试的分发，以及 SMTP。
- **审计日志。** 缓冲的尽力写入、在业务事务内的原子写入、查询和保留期清理。
- **后台任务与租约。** 任务步骤、重试分类、带心跳的 worker、按到期认领运行的定时任务，以及带 fencing 的运行时租约。
- **运行时生命周期。** `AsterRuntime` 及其组件图：启动阶段、健康上报、信号处理和按依赖排序的关闭。
- **配置、日志与可观测性。** 支持重载和跨进程通知的类型化运行时配置、可配置输出的日志门面、指标（Prometheus 拉取与 OTLP 推送）和 panic 报告。
- **缓存与限流。** 内存与 Redis 缓存后端、GCRA 限流，以及 CORS、CSRF、安全响应头和限流的 HTTP 中间件，带 Actix 与 Axum 适配。
- **HTTP 与 TLS。** 出站 HTTP 客户端、Redis 客户端构造，以及编译期选择 TLS 后端，整个产品只用一个 rustls 加密实现。
- **文件协议。** WebDAV 协议引擎，以及 cloud-files 核心和 Windows Cloud Files、Linux FUSE、Apple File Provider 三个平台层。

## Crates

crate 名统一使用 `aster_forge_` 前缀，与 crates.io 上的名字一致。它们按 [RFC 0001](https://forge.docs.astercosm.com/rfcs/0001-crate-layers-and-domain-owned-tables/) 分层：crate 只依赖更低的层（以及登记过的同层依赖），CI 从 `cargo metadata` 检查这一点。“表”一列列出 crate 拥有的表；L0 crate 不拥有表。

### L0：原语

| Crate | 职责 |
| --- | --- |
| [`aster_forge_db`](https://forge.docs.astercosm.com/crates/aster_forge_db/) | 连接、事务、行锁与锁见证、store 时钟、分页、`ForgeStore` 与 `ForgeReady`；不拥有表 |
| [`aster_forge_db_migration`](https://forge.docs.astercosm.com/crates/aster_forge_db_migration/) | 带独立历史表的迁移执行器、迁移锁、DDL 与导入 helper；不拥有表 |
| [`aster_forge_logging`](https://forge.docs.astercosm.com/crates/aster_forge_logging/) | 日志门面、`LoggingConfig` 与输出；所有 Forge crate 都通过它记日志 |
| [`aster_forge_tls`](https://forge.docs.astercosm.com/crates/aster_forge_tls/) | 产品级唯一的 rustls 加密实现（aws-lc-rs）与共享的 `TlsNotCompiled` 错误 |
| [`aster_forge_http`](https://forge.docs.astercosm.com/crates/aster_forge_http/) | 出站 HTTP 客户端机制 |
| [`aster_forge_redis`](https://forge.docs.astercosm.com/crates/aster_forge_redis/) | Redis 客户端构造；唯一选择 Redis TLS 的 crate |
| [`aster_forge_crypto`](https://forge.docs.astercosm.com/crates/aster_forge_crypto/) | 密码哈希、摘要、HMAC 与密钥信封 |
| [`aster_forge_utils`](https://forge.docs.astercosm.com/crates/aster_forge_utils/) | 小型共享 helper，包括时钟和反向域名标识 |
| [`aster_forge_api`](https://forge.docs.astercosm.com/crates/aster_forge_api/) | API 响应与分页类型 |
| [`aster_forge_api_docs_macros`](https://forge.docs.astercosm.com/crates/aster_forge_api_docs_macros/) | OpenAPI 属性宏 |
| [`aster_forge_macros`](https://forge.docs.astercosm.com/crates/aster_forge_macros/) | 无损字符串协议枚举的宏 |
| [`aster_forge_validation`](https://forge.docs.astercosm.com/crates/aster_forge_validation/) | 输入校验与规范化 |
| [`aster_forge_xml`](https://forge.docs.astercosm.com/crates/aster_forge_xml/) | 有界 XML 解析 |
| [`aster_forge_process`](https://forge.docs.astercosm.com/crates/aster_forge_process/) | 有界子进程 |
| [`aster_forge_panic`](https://forge.docs.astercosm.com/crates/aster_forge_panic/) | panic hook 与私有崩溃报告 |
| [`aster_forge_alloc`](https://forge.docs.astercosm.com/crates/aster_forge_alloc/) | 分配器统计 |
| [`aster_forge_storage_core`](https://forge.docs.astercosm.com/crates/aster_forge_storage_core/) | 与驱动无关的存储 helper |
| [`aster_forge_file_classification`](https://forge.docs.astercosm.com/crates/aster_forge_file_classification/) | 文件扩展名与分类 |
| [`aster_forge_cloud_files_core`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_core/) | 各平台层共享的可移植 cloud-files 契约 |

### L1：基础设施

| Crate | 职责 | 表 |
| --- | --- | --- |
| [`aster_forge_runtime`](https://forge.docs.astercosm.com/crates/aster_forge_runtime/) | `AsterRuntime`、组件、健康、启动与关闭阶段、运行时租约 | `aster_forge_runtime_leases` |
| [`aster_forge_tasks`](https://forge.docs.astercosm.com/crates/aster_forge_tasks/) | 后台任务机制、worker 与定时任务 | `aster_forge_scheduled_tasks` |
| [`aster_forge_config`](https://forge.docs.astercosm.com/crates/aster_forge_config/) | 类型化运行时配置、快照与重载通知 | `aster_forge_system_config` |
| [`aster_forge_config_macros`](https://docs.rs/aster_forge_config_macros) | 配置校验 derive | — |
| [`aster_forge_cache`](https://forge.docs.astercosm.com/crates/aster_forge_cache/) | 内存与 Redis 缓存后端、GCRA 限流 | — |
| [`aster_forge_events`](https://forge.docs.astercosm.com/crates/aster_forge_events/) | 瞬时的跨进程事件传输 | — |
| [`aster_forge_metrics`](https://forge.docs.astercosm.com/crates/aster_forge_metrics/) | 指标 recorder 与注册；Prometheus 与 OTLP | — |
| [`aster_forge_observability`](https://forge.docs.astercosm.com/crates/aster_forge_observability/) | HTTP 可观测性端点 | — |
| [`aster_forge_cloud_files_windows`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_windows/) | Windows Cloud Files 层 | — |
| [`aster_forge_cloud_files_linux`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_linux/) | Linux FUSE 层 | — |
| [`aster_forge_cloud_files_macos_bridge`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_macos_bridge/) | Apple File Provider 扩展的桥接契约 | — |
| [`aster_forge_external_auth`](https://forge.docs.astercosm.com/crates/aster_forge_external_auth/) | 外部认证 provider 驱动：OIDC 与 OAuth2 协议、claims 到 profile 的映射及其证据；只做协议 | — |

### L2：领域

| Crate | 职责 | 表 |
| --- | --- | --- |
| [`aster_forge_auth`](https://forge.docs.astercosm.com/crates/aster_forge_auth/) | 会话与 JWT、密码、登录退避、账号、MFA、一次性验证 token 与发送冷却 | `aster_forge_auth_accounts`、`aster_forge_auth_totp_factors`、`aster_forge_auth_recovery_codes`、`aster_forge_auth_verification_tokens`、`aster_forge_auth_verification_cooldowns` |
| [`aster_forge_mail`](https://forge.docs.astercosm.com/crates/aster_forge_mail/) | 模板、SMTP、事务性 outbox 及其分发 | `aster_forge_mail_outbox` |
| [`aster_forge_audit`](https://forge.docs.astercosm.com/crates/aster_forge_audit/) | 缓冲写入与事务内写入、条件查询和保留期清理 | `aster_forge_audit_logs` |
| [`aster_forge_webdav`](https://forge.docs.astercosm.com/crates/aster_forge_webdav/) | WebDAV 协议引擎，带 Actix 与 Axum 适配 | — |

### L3：组合层，以及测试支持

| Crate | 职责 |
| --- | --- |
| [`aster_forge_middleware`](https://forge.docs.astercosm.com/crates/aster_forge_middleware/) | Actix 与 Axum 的 HTTP 中间件（CORS、CSRF、安全响应头、限流） |
| [`aster_forge_test`](https://forge.docs.astercosm.com/crates/aster_forge_test/) | 测试容器与 fixture；不属于任何层，只作为 dev-dependency 使用 |

## 快速开始

### 添加依赖

从本 Git 仓库依赖你用到的 crate，和服务模板一样；有版本发布到 crates.io 后再改成 `version = "..."`。有两项选择**由产品做一次**，做在拥有它们的 crate 上（[RFC 0003](https://forge.docs.astercosm.com/rfcs/0003-tls-backends-and-crypto-provider/)）：

- **数据库后端**（`sqlite`、`postgres`、`mysql`）和**数据库 TLS 后端**是 `aster_forge_db_migration` 的 feature，由它转发给 `aster_forge_db`。不跑迁移的产品在 `aster_forge_db` 上选。两个 crate 默认都启用全部三个后端和 `rustls-aws-lc-rs`。
- **HTTP、邮件和 Redis 的 TLS** 是 `aster_forge_http`、`aster_forge_mail`、`aster_forge_redis` 各自的 feature：`rustls-aws-lc-rs`（默认）、`native-tls` 二选一。整个产品的 rustls 加密实现都是 aws-lc-rs，任何依赖给 rustls 打开第二个都会编译失败。不支持 ring（rustls 0.23.48 已弃用它的 ring provider）。

其他 Forge crate 从不选择后端。领域 crate 的表随 `store` feature 提供，`migrations` 再加上它的迁移条目。

```toml
[dependencies]
# 数据库后端和数据库 TLS，在迁移 crate 上选一次。
aster_forge_db_migration = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_db_migration", default-features = false, features = ["sqlite", "postgres", "rustls-aws-lc-rs"] }
# 这里不开 feature：只在 aster_forge_db 上开的后端会让构建失败。
aster_forge_db = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_db", default-features = false }
aster_forge_runtime = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_runtime", features = ["migrations"] }
aster_forge_audit = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_audit", features = ["migrations"] }
aster_forge_logging = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_logging" }
# 产品自己的 Migrator；不开驱动或 TLS feature。
sea-orm-migration = { version = "2.0.4", default-features = false, features = ["runtime-tokio"] }
```

### 运行迁移并构造 store

`run_product_migrations` 先拿跨进程锁，执行你 extend 的领域里尚未执行的 Forge 条目，再执行你自己的 `Migrator`，然后校验每张 Forge 表、每一列。只有校验通过才返回 `ForgeReady`，store 从它构造，不查询数据库：

```rust
use std::sync::Arc;

use aster_forge_audit::AuditLogStore;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_utils::time::{SystemClock, TimeSource};

// 进程唯一的时间来源和唯一的时钟，启动时建一次：store 读 `ForgeReady` 带的时钟，产品留一份自己读。
let time_source: Arc<dyn TimeSource> = Arc::new(SystemClock);
let clock = Clock::new(time_source.clone());
let writer = config.database.opener().open().await?;

let forge = ForgeMigrations::new()
    .extend(aster_forge_runtime::migrations())
    .extend(aster_forge_audit::migrations());

let ready = run_product_migrations::<Migrator>(
    writer.writer(),
    forge,
    &MigrationLockOptions::new("my_product:database_migrations"),
    clock.clone(),
)
.await?;

let db = writer.attach_reader().await?; // the handles the service reads and writes through
let audit = AuditLogStore::connect(&ready, db.clone())?;
```

领域没有 extend 的 store 会在 `connect` 时失败，错误里写明要加哪个领域的迁移。第二个参数是 store 的配置：从 `DbHandles` 打开的 store 传它（audit 是这样），邮件 outbox 传它的 `RuntimeId`，没有配置的传 `()`。

### 从服务模板开始

[`templates/aster-service-actix`](templates/aster-service-actix) 是新建 Actix 服务的 `cargo generate` 模板，已接好 runtime、数据库、迁移、后台任务、邮件 outbox 和审计组件，并带前端面板和 CI。

```bash
cargo generate --git https://github.com/AsterCommunity/AsterForge.git \
  templates/aster-service-actix \
  --no-workspace \
  --name aster_product_service
```

[新项目接入指南](https://forge.docs.astercosm.com/guide/new-project-integration/)讲完整的启动顺序、各 crate 的 feature，以及审计、邮件、任务、配置和缓存怎么接入。[接入原则](https://forge.docs.astercosm.com/guide/integration-principles/)说明哪些东西属于 Forge、哪些留在产品。

## 状态

AsterForge 处于 1.0 之前。版本之间会有破坏性变更，都记录在 [CHANGELOG.md](CHANGELOG.md) 里，并附产品侧的迁移说明。各 crate 独立定版、独立发布。

最低支持的 Rust 版本是 **1.95**（`rust-version = "1.95.0"`，edition 2024）。

## 文档

- [文档站点](https://forge.docs.astercosm.com/)与[英文概览](https://forge.docs.astercosm.com/en/)
- [Crate 总览](https://forge.docs.astercosm.com/crates/)：每个 crate 一页接入说明，API 参考在 [docs.rs](https://docs.rs)
- [RFC](https://forge.docs.astercosm.com/rfcs/)：crate 分层与领域自有表（0001）、crate 测试计划（0002）、TLS 后端与加密实现（0003）
- [参考项目](https://forge.docs.astercosm.com/guide/reference-projects/)

各 crate 的接入页用中文撰写；英文站提供概览、指南索引和 RFC。

## 参与贡献

欢迎提 issue 和 pull request。请先读 [AGENTS.md](AGENTS.md)：其中说明了 Forge 与产品的边界、代码约定，以及每类改动需要的验证。

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all

# 文档站点（Bun，Node.js 版本见 docs/.nvmrc）
cd docs && bun install && bun run docs:build
```

## 安全

请不要在公开的 issue 或 pull request 中报告漏洞。请发邮件到 `report@astercosm.com`，标题以 `[AsterForge Security]` 开头。

## 许可证

可任选以下其一授权：

- Apache License, Version 2.0（[LICENSE-APACHE](LICENSE-APACHE)）
- MIT license（[LICENSE-MIT](LICENSE-MIT)）
