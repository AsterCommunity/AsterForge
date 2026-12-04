<p align="center">
  <img src="docs/public/favicon.svg" alt="AsterForge" width="112" />
</p>

<h1 align="center">AsterForge</h1>

<p align="center">
  Aster 服务的共享运行时基座与基础设施内核。
  <br />
  为 AsterDrive、AsterYggdrasil 及未来 Aster 项目提供产品无关的组件、schema、存储与生命周期机制。
</p>

<p align="center">
  <a href="https://forge.docs.astercosm.com/"><img alt="文档站点" src="https://img.shields.io/badge/docs-Starlight-0F766E?logo=astro&logoColor=white"></a>
  <a href="https://codecov.io/github/AsterCommunity/AsterForge"><img alt="Coverage" src="https://codecov.io/github/AsterCommunity/AsterForge/graph/badge.svg?token=IefDQVj2y6"></a>
  <a href="https://forge.docs.astercosm.com/guide/"><img alt="中文指南" src="https://img.shields.io/badge/guide-中文-E11D48"></a>
  <a href="https://forge.docs.astercosm.com/en/"><img alt="English Overview" src="https://img.shields.io/badge/overview-English-2563EB"></a>
  <a href="https://forge.docs.astercosm.com/crates/"><img alt="Crate 文档" src="https://img.shields.io/badge/crates-reference-059669"></a>
  <img alt="Rust 1.95+" src="https://img.shields.io/badge/rust-1.95%2B-B7410E?logo=rust&logoColor=white">
  <img alt="License MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0F172A">
</p>

<p align="center">
  <a href="README.md">English</a> | 中文
</p>

## AsterForge 是什么？

AsterForge 是 Aster 产品的共享运行时基座。它最初只是存放公共辅助函数的地方，如今已成为 Aster 服务接入的产品无关基础设施内核，涵盖生命周期管理、组件注册、健康上报、关闭顺序、配置重载、缓存后端、数据库基础设施表、邮件 outbox 分发、审计日志机制、定时任务、运行时租约、日志、指标、panic 处理、API 辅助、Actix 中间件、外部认证连接器、存储 key 辅助和校验能力。

Forge 不是产品业务框架。产品专属代码——权限、面向用户的 API 语义、产品实体、任务 payload/结果、审计 action 枚举、展示规则和业务 repository——留在各自的应用仓库中。Forge 只负责多个 Aster 服务共同需要的部分：产品无关的运行时机制、通用数据库 schema/存储、组件图契约、重试/认领/租约规则，以及跨进程协调。

每张 Forge 表都归它所属领域的 crate 所有：邮件 crate 拥有 outbox，审计 crate 拥有审计日志，认证 crate 拥有它的 MFA 和验证表。产品只能通过意图 API（例如 outbox 的 `create_in` 或 `AuditWriter`）访问这些表，不能直接使用 entity，entity 是 crate 私有的。TLS 后端在编译期通过 Cargo feature 选定，每个驱动 crate 选一次，整个产品只用一个加密实现（[RFC 0003](https://forge.docs.astercosm.com/rfcs/0003-tls-backends-and-crypto-provider/)）。

新产品的目标形态是一个薄入口：

```rust
aster_forge_runtime::AsterRuntime::builder()
    .component(http_component(...))
    .component(database_component(...))
    .component(background_task_component(...))
    .component(mail_outbox_component(...))
    .component(audit_component(...))
    .run()
    .await?;
```

产品代码仍然负责资源创建和业务语义，Forge 负责这些组件背后可复用的生命周期与持久化机制。

所有 crate 名称统一使用 `aster_forge_*` 前缀。workspace 面向 Rust `1.95.0+` 和 edition 2024，采用 `MIT OR Apache-2.0` 双许可证。

## Crates

crate 按 [RFC 0001](https://forge.docs.astercosm.com/rfcs/0001-crate-layers-and-domain-owned-tables/) 分层组织：依赖只指向更低的层，每个领域 crate 拥有自己的表，产品通过该 crate 的意图 API 使用这些表，而不是直接操作它的 entity。

### 业务领域（L2）

| 领域 | Crates | 涵盖内容 | 表 |
| --- | --- | --- | --- |
| 身份与认证 | [`aster_forge_auth`](https://forge.docs.astercosm.com/crates/aster_forge_auth/)、[`aster_forge_external_auth`](https://forge.docs.astercosm.com/crates/aster_forge_external_auth/) | `auth`：会话与 JWT（基于 `jsonwebtoken` 的 access/refresh token 对与 refresh 轮换，编译期选定一个后端）、密码哈希、登录退避、MFA（TOTP 与恢复码）、一次性验证 token。`external_auth`：OIDC 与 OAuth2 provider 驱动，包括 GitHub、Google、Microsoft 和 QQ。 | `aster_forge_auth_totp_factors`、`aster_forge_auth_recovery_codes`、`aster_forge_auth_verification_tokens` |
| 邮件 | [`aster_forge_mail`](https://forge.docs.astercosm.com/crates/aster_forge_mail/) | 模板注册与渲染、带幂等 `create_in` 的事务性 outbox、outbox 分发、编译期选定 TLS 后端的 SMTP | `aster_forge_mail_outbox` |
| 审计 | [`aster_forge_audit`](https://forge.docs.astercosm.com/crates/aster_forge_audit/) | 尽力而为的缓冲 `AuditWriter`、在业务事务内原子写入的 `create_in`、过滤查询与保留期清理 | `aster_forge_audit_logs` |
| 文件协议 | [`aster_forge_webdav`](https://forge.docs.astercosm.com/crates/aster_forge_webdav/) | WebDAV 协议引擎：请求解析、前置条件、锁、multistatus 响应与后端端口，附带 Actix 和 Axum 适配 | — |

### 基础设施（L1）

产品以组件形式注册的运行时机制。`runtime`、`tasks` 和 `config` 分别拥有 `aster_forge_runtime_leases`、`aster_forge_scheduled_tasks` 和 `aster_forge_system_config` 表。

| 分组 | Crates |
| --- | --- |
| 运行时与配置 | [`aster_forge_runtime`](https://forge.docs.astercosm.com/crates/aster_forge_runtime/)、[`aster_forge_config`](https://forge.docs.astercosm.com/crates/aster_forge_config/)、[`aster_forge_config_macros`](https://docs.rs/aster_forge_config_macros)、[`aster_forge_tasks`](https://forge.docs.astercosm.com/crates/aster_forge_tasks/) |
| 缓存与事件 | [`aster_forge_cache`](https://forge.docs.astercosm.com/crates/aster_forge_cache/)、[`aster_forge_events`](https://forge.docs.astercosm.com/crates/aster_forge_events/) |
| 遥测 | [`aster_forge_metrics`](https://forge.docs.astercosm.com/crates/aster_forge_metrics/)、[`aster_forge_observability`](https://forge.docs.astercosm.com/crates/aster_forge_observability/)、[`aster_forge_logging`](https://forge.docs.astercosm.com/crates/aster_forge_logging/) |
| 云文件平台适配 | [`aster_forge_cloud_files_linux`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_linux/)、[`aster_forge_cloud_files_windows`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_windows/)、[`aster_forge_cloud_files_macos_bridge`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_macos_bridge/) |

### 原语（L0）

不依赖其他 Forge 基础设施的基础构件。`db` 和 `db_migration` 只提供机制，不拥有任何表。

| 分组 | Crates |
| --- | --- |
| 数据 | [`aster_forge_db`](https://forge.docs.astercosm.com/crates/aster_forge_db/)、[`aster_forge_db_migration`](https://forge.docs.astercosm.com/crates/aster_forge_db_migration/) |
| 传输与加密 | [`aster_forge_http`](https://forge.docs.astercosm.com/crates/aster_forge_http/)、[`aster_forge_tls`](https://forge.docs.astercosm.com/crates/aster_forge_tls/)、[`aster_forge_redis`](https://forge.docs.astercosm.com/crates/aster_forge_redis/)、[`aster_forge_crypto`](https://forge.docs.astercosm.com/crates/aster_forge_crypto/) |
| 通用 | [`aster_forge_utils`](https://forge.docs.astercosm.com/crates/aster_forge_utils/)、[`aster_forge_api`](https://forge.docs.astercosm.com/crates/aster_forge_api/)、[`aster_forge_api_docs_macros`](https://forge.docs.astercosm.com/crates/aster_forge_api_docs_macros/)、[`aster_forge_macros`](https://forge.docs.astercosm.com/crates/aster_forge_macros/)、[`aster_forge_validation`](https://forge.docs.astercosm.com/crates/aster_forge_validation/)、[`aster_forge_xml`](https://forge.docs.astercosm.com/crates/aster_forge_xml/)、[`aster_forge_process`](https://forge.docs.astercosm.com/crates/aster_forge_process/)、[`aster_forge_panic`](https://forge.docs.astercosm.com/crates/aster_forge_panic/)、[`aster_forge_alloc`](https://forge.docs.astercosm.com/crates/aster_forge_alloc/)、[`aster_forge_storage_core`](https://forge.docs.astercosm.com/crates/aster_forge_storage_core/)、[`aster_forge_file_classification`](https://forge.docs.astercosm.com/crates/aster_forge_file_classification/)、[`aster_forge_cloud_files_core`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_core/) |

### 组合（L3）与测试支持

| 分组 | Crates |
| --- | --- |
| 组合（L3） | [`aster_forge_middleware`](https://forge.docs.astercosm.com/crates/aster_forge_middleware/) |
| 测试支持（不属于任何层，只作 dev-dependency） | [`aster_forge_test`](https://forge.docs.astercosm.com/crates/aster_forge_test/) |

panic 报告支持私有 writer 与独立的人类、静默或产品 CLI 输出策略，详见 [panic 合同](https://forge.docs.astercosm.com/crates/aster_forge_panic/)。

## 集成规则

- 产品权限、面向用户的错误、业务 repository、API 语义、任务 payload/结果、审计 action/详情和展示规则，留在产品仓库中。
- 启动时运行各领域的 Forge migration 集，并且只通过拥有该表的 crate 的 store 访问 Forge 表；entity 是 crate 私有的（[`aster_forge_db_migration`](https://forge.docs.astercosm.com/crates/aster_forge_db_migration/)）。
- 必须与产品数据一起提交的写入使用 `_in` 方法，参数是 `&impl InTransaction`：只能传事务，不能传连接池。SQLite 写事务以 `IMMEDIATE` 开始（[`aster_forge_db`](https://forge.docs.astercosm.com/crates/aster_forge_db/)）。
- 邮件只通过 outbox 的 `create_in` 入队，放在它所属的业务写入的事务里；每个幂等键只入队一次（[`aster_forge_mail`](https://forge.docs.astercosm.com/crates/aster_forge_mail/)）。
- 审计有两种语义：尽力而为的条目用 `AuditWriter`，必须与业务写入原子提交的条目用 `create_in`（[`aster_forge_audit`](https://forge.docs.astercosm.com/crates/aster_forge_audit/)）。
- 每个驱动 crate（`http`、`mail`、`db`、`redis`）的 TLS 后端由产品选一次，其他 Forge crate 都不替产品选择。一个依赖图里只有一个 rustls 加密实现（默认 aws-lc-rs）和一个 `jsonwebtoken` 后端，出现第二个就无法编译（[RFC 0003](https://forge.docs.astercosm.com/rfcs/0003-tls-backends-and-crypto-provider/)）。
- 通过 Forge 组件注册运行时子系统，不要在产品入口手写关闭顺序。
- 在产品服务边界处映射 Forge 错误，并为指标、运行时配置、权限、审计展示和策略决策编写显式的产品侧适配器。
- 把 AsterDrive 和 AsterYggdrasil 当作参考，而不是把业务逻辑搬进 Forge 的理由。

目标新产品形态见 [`新项目接入指南`](https://forge.docs.astercosm.com/guide/new-project-integration/)，详细边界规则见 [`接入原则`](https://forge.docs.astercosm.com/guide/integration-principles/)。

## 服务模板

从内置的 `cargo generate` 模板创建新的 Aster 服务：

```bash
cargo generate --git https://github.com/AsterCommunity/AsterForge.git \
  templates/aster-service-actix \
  --name aster_product_service \
  --define server_port=3000
```

该模板将薄产品入口接入 Forge 运行时组件。生成提示只询问包描述和 HTTP 端口。Forge 依赖指向官方 AsterForge Git 仓库，服务器、数据库、缓存、配置同步和日志均采用保守默认值。数据库 URL 和配置同步 topic 按项目名推导，文件日志默认关闭。模板自带 Forge 基础设施表的 migration crate，并使用 `env!("CARGO_PKG_NAME")` 等 Cargo 元数据作为进程、健康检查、panic 和占位邮件的显示名。

构建与 CI 沿用 AsterDrive 的模式：锁定的工具链与分离的 dev profile、隔离的 debug/test 前端回退、发布期前端强制校验、纳入版本控制的 OpenAPI/TypeScript 产物及漂移检查、覆盖率摘要、依赖触发的安全审计，以及 PostgreSQL/MySQL 迁移冒烟任务。产品仓库仍拥有各自的业务路由、产品迁移、配置注册表、审计枚举/详情、任务 payload/结果和邮件模板渲染。

## 文档

- [文档站点](https://forge.docs.astercosm.com/)
- [中文指南](https://forge.docs.astercosm.com/guide/)
- [新项目集成指南](https://forge.docs.astercosm.com/guide/new-project-integration/)
- [English 概览](https://forge.docs.astercosm.com/en/)
- [Crate 总览](https://forge.docs.astercosm.com/crates/)：每个 crate 的接入指南和 [docs.rs](https://docs.rs) API 参考
- [参考项目](https://forge.docs.astercosm.com/guide/reference-projects/)

目前中文 crate 页面是权威的集成参考，Rust API 参考按已发布版本托管在 docs.rs；英文页面在逐 crate 文档镜像完成前作为入口使用。

## 开发

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all
```

文档站点（Astro Starlight，Node.js 版本见 `docs/.nvmrc`）：

```bash
cd docs
bun install
bun run docs:dev      # 本地开发服务器
bun run docs:build    # 构建、校验链接并检查路由
bun run docs:preview  # 预览构建产物
```

Rust API 参考由 docs.rs 按 crates.io 发布版本生成；各 crate 的 `[package.metadata.docs.rs]` 决定文档启用的 feature。

## 项目结构

```text
crates/                 Rust workspace crates
docs/                   Astro Starlight 文档站点与 crate 接入指南
scripts/                仓库维护脚本
tools/                  独立仓库工具，包括 Forge 发布规划工具
templates/              新 Aster 服务的 cargo-generate 模板
```

## 许可证

根据 workspace 包元数据声明，可在以下两种许可证中任选其一：

- Apache License, Version 2.0（[LICENSE-APACHE](LICENSE-APACHE)）
- MIT license（[LICENSE-MIT](LICENSE-MIT)）
