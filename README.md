<p align="center">
  <img src="docs/public/favicon.svg" alt="AsterForge" width="112" />
</p>

<h1 align="center">AsterForge</h1>

<p align="center">
  AsterCommunity's shared Rust service kernel.
  <br />
  Product-neutral mechanisms for storage, auth, mail, background tasks, runtime lifecycle and transport, used by AsterDrive, AsterYggdrasil and other Aster services.
</p>

<p align="center">
  <a href="https://forge.docs.astercosm.com/"><img alt="Documentation Site" src="https://img.shields.io/badge/docs-Starlight-0F766E?logo=astro&logoColor=white"></a>
  <a href="https://codecov.io/github/AsterCommunity/AsterForge"><img alt="Coverage" src="https://codecov.io/github/AsterCommunity/AsterForge/graph/badge.svg?token=IefDQVj2y6"></a>
  <a href="https://forge.docs.astercosm.com/en/"><img alt="English Overview" src="https://img.shields.io/badge/overview-English-2563EB"></a>
  <a href="https://forge.docs.astercosm.com/guide/"><img alt="Chinese Guide" src="https://img.shields.io/badge/guide-中文-E11D48"></a>
  <a href="https://forge.docs.astercosm.com/crates/"><img alt="Crate Docs" src="https://img.shields.io/badge/crates-reference-059669"></a>
  <img alt="Status pre-1.0" src="https://img.shields.io/badge/status-pre--1.0-F59E0B">
  <img alt="MSRV 1.95" src="https://img.shields.io/badge/MSRV-1.95-B7410E?logo=rust&logoColor=white">
  <img alt="License MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0F172A">
</p>

<p align="center">
  English | <a href="README.zh.md">中文</a>
</p>

## What is AsterForge?

AsterForge is a workspace of Rust crates that holds the infrastructure every Aster service needs and that is easy to get subtly wrong: database correctness, authentication primitives, the mail outbox, background tasks and leases, and the runtime lifecycle that starts and stops them in order. Products such as AsterDrive and AsterYggdrasil build on it instead of keeping their own copies.

Forge holds mechanisms, not product semantics. Permissions, user-facing API behaviour, product entities, task payloads, audit action enums and business repositories stay in the product repositories. Forge provides the parts several products need in the same form: shared tables and their stores, retry, claim and lease rules, and cross-process coordination.

## What it provides

- **Storage correctness.** Write transactions that lock what they read (`SELECT ... FOR UPDATE`, `BEGIN IMMEDIATE` on SQLite), lock witnesses that a store clock requires before it reads the time, and transactional `_in` methods that accept a transaction but not a pool.
- **Migrations with domain-owned tables.** Each Forge table belongs to the crate whose domain it is, together with its entity, store and migration entries. Products extend the domains they use; Forge's entries run in their own history table, before the product's own migrations, and the schema is verified before any store can be built.
- **Auth primitives.** JWT sessions with refresh rotation, password hashing, login backoff, MFA (TOTP and recovery codes), one-time verification tokens with send cooldowns, and OIDC/OAuth2 provider drivers with an external sign-in flow.
- **Mail outbox.** Templates, an idempotent transactional outbox that commits with the business write, dispatch with retries, and SMTP.
- **Audit log.** A buffered best-effort writer, atomic writes inside the business transaction, queries and retention.
- **Background tasks and leases.** Task steps, retry classification, workers with heartbeats, scheduled tasks with due-run claims, and runtime leases with fencing.
- **Runtime lifecycle.** `AsterRuntime` and its component graph: startup phases, health reports, signal handling and dependency-ordered shutdown.
- **Configuration, logging and observability.** Typed runtime configuration with reload and cross-process notification, a logging facade with configurable outputs, metrics (Prometheus pull and OTLP push) and panic reporting.
- **Cache and rate limiting.** Memory and Redis cache backends, GCRA rate limiting, and HTTP middleware for CORS, CSRF, security headers and rate limits with Actix and Axum adapters.
- **HTTP and TLS.** An outbound HTTP client, Redis client construction, and compile-time TLS backend selection with one rustls crypto provider per product.
- **File protocols.** A WebDAV protocol engine, and a cloud-files core with Windows Cloud Files, Linux FUSE and Apple File Provider layers.

## Crates

Crate names use the `aster_forge_` prefix and match their crates.io names. They are organized in the layers of [RFC 0001](https://forge.docs.astercosm.com/en/rfcs/0001-crate-layers-and-domain-owned-tables/): a crate depends only on lower layers (plus listed same-layer edges), and CI checks this from `cargo metadata`. The Tables column lists the tables a crate owns; L0 crates own none.

### L0: primitives

| Crate | Role |
| --- | --- |
| [`aster_forge_db`](https://forge.docs.astercosm.com/crates/aster_forge_db/) | Connections, transactions, row locks and lock witnesses, store clocks, pagination, `ForgeStore` and `ForgeReady`; owns no tables |
| [`aster_forge_db_migration`](https://forge.docs.astercosm.com/crates/aster_forge_db_migration/) | Migration runner with its own history table, migration lock, DDL and import helpers; owns no tables |
| [`aster_forge_logging`](https://forge.docs.astercosm.com/crates/aster_forge_logging/) | Logging facade, `LoggingConfig` and outputs; every Forge crate logs through it |
| [`aster_forge_tls`](https://forge.docs.astercosm.com/crates/aster_forge_tls/) | The product-wide rustls crypto provider (aws-lc-rs) and the shared `TlsNotCompiled` error |
| [`aster_forge_http`](https://forge.docs.astercosm.com/crates/aster_forge_http/) | Outbound HTTP client mechanics |
| [`aster_forge_redis`](https://forge.docs.astercosm.com/crates/aster_forge_redis/) | Redis client construction; the only crate that selects Redis TLS |
| [`aster_forge_crypto`](https://forge.docs.astercosm.com/crates/aster_forge_crypto/) | Password hashing, digests, HMAC, secret envelopes, random bytes and allow-listed asymmetric verification |
| [`aster_forge_utils`](https://forge.docs.astercosm.com/crates/aster_forge_utils/) | Small shared helpers, including clocks and reverse-DNS identifiers |
| [`aster_forge_api`](https://forge.docs.astercosm.com/crates/aster_forge_api/) | API response and pagination types |
| [`aster_forge_api_docs_macros`](https://forge.docs.astercosm.com/crates/aster_forge_api_docs_macros/) | OpenAPI attribute macros |
| [`aster_forge_macros`](https://forge.docs.astercosm.com/crates/aster_forge_macros/) | Macros for lossless string protocol enums |
| [`aster_forge_validation`](https://forge.docs.astercosm.com/crates/aster_forge_validation/) | Input validation and normalization |
| [`aster_forge_xml`](https://forge.docs.astercosm.com/crates/aster_forge_xml/) | Bounded XML parsing |
| [`aster_forge_process`](https://forge.docs.astercosm.com/crates/aster_forge_process/) | Bounded child processes |
| [`aster_forge_panic`](https://forge.docs.astercosm.com/crates/aster_forge_panic/) | Panic hook and private crash reports |
| [`aster_forge_alloc`](https://forge.docs.astercosm.com/crates/aster_forge_alloc/) | Allocator statistics |
| [`aster_forge_storage_core`](https://forge.docs.astercosm.com/crates/aster_forge_storage_core/) | Driver-independent storage helpers |
| [`aster_forge_file_classification`](https://forge.docs.astercosm.com/crates/aster_forge_file_classification/) | File extensions and categories |
| [`aster_forge_cloud_files_core`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_core/) | Portable cloud-files contracts shared by the platform layers |

### L1: infrastructure

| Crate | Role | Tables |
| --- | --- | --- |
| [`aster_forge_runtime`](https://forge.docs.astercosm.com/crates/aster_forge_runtime/) | `AsterRuntime`, components, health, startup and shutdown phases, runtime leases | `aster_forge_runtime_leases` |
| [`aster_forge_tasks`](https://forge.docs.astercosm.com/crates/aster_forge_tasks/) | Background task mechanics, workers and scheduled tasks | `aster_forge_scheduled_tasks` |
| [`aster_forge_config`](https://forge.docs.astercosm.com/crates/aster_forge_config/) | Typed runtime configuration, snapshots and reload notification | `aster_forge_system_config` |
| [`aster_forge_config_macros`](https://docs.rs/aster_forge_config_macros) | Derives for configuration validation | — |
| [`aster_forge_cache`](https://forge.docs.astercosm.com/crates/aster_forge_cache/) | Memory and Redis cache backends, GCRA rate limiting | — |
| [`aster_forge_events`](https://forge.docs.astercosm.com/crates/aster_forge_events/) | Transient cross-process event transport | — |
| [`aster_forge_metrics`](https://forge.docs.astercosm.com/crates/aster_forge_metrics/) | Metrics recorders and registration; Prometheus and OTLP | — |
| [`aster_forge_observability`](https://forge.docs.astercosm.com/crates/aster_forge_observability/) | HTTP observability endpoints | — |
| [`aster_forge_cloud_files_windows`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_windows/) | Windows Cloud Files layer | — |
| [`aster_forge_cloud_files_linux`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_linux/) | Linux FUSE layer | — |
| [`aster_forge_cloud_files_macos_bridge`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_macos_bridge/) | Bridge contracts for Apple File Provider extensions | — |
| [`aster_forge_external_auth`](https://forge.docs.astercosm.com/crates/aster_forge_external_auth/) | External auth provider drivers, provider-specific policy, claims-to-profile mapping and product-visible error classification; protocol only | — |
| [`aster_forge_oauth`](https://forge.docs.astercosm.com/crates/aster_forge_oauth/) | Shared OAuth 2.0 / OpenID Connect client mechanics, Discovery, JWKS and typed ID-token validation | — |

### L2: domains

| Crate | Role | Tables |
| --- | --- | --- |
| [`aster_forge_auth`](https://forge.docs.astercosm.com/crates/aster_forge_auth/) | Sessions and JWT, passwords, login backoff, accounts, MFA, one-time verification tokens and send cooldowns | `aster_forge_auth_accounts`, `aster_forge_auth_totp_factors`, `aster_forge_auth_recovery_codes`, `aster_forge_auth_verification_tokens`, `aster_forge_auth_verification_cooldowns` |
| [`aster_forge_mail`](https://forge.docs.astercosm.com/crates/aster_forge_mail/) | Templates, SMTP, the transactional outbox and its dispatch | `aster_forge_mail_outbox` |
| [`aster_forge_audit`](https://forge.docs.astercosm.com/crates/aster_forge_audit/) | Buffered and transactional audit writes, filtered queries and retention | `aster_forge_audit_logs` |
| [`aster_forge_webdav`](https://forge.docs.astercosm.com/crates/aster_forge_webdav/) | WebDAV protocol engine with Actix and Axum adapters | — |

### L3: compositions, and test support

| Crate | Role |
| --- | --- |
| [`aster_forge_middleware`](https://forge.docs.astercosm.com/crates/aster_forge_middleware/) | HTTP middleware (CORS, CSRF, security headers, rate limits) for Actix and Axum |
| [`aster_forge_test`](https://forge.docs.astercosm.com/crates/aster_forge_test/) | Test containers and fixtures; outside the layers, for dev-dependencies only |

## Getting started

### Add the crates

Depend on the crates you use from this Git repository, as the [service template](templates/aster-service-actix) does; they move to `version = "..."` entries once a release reaches crates.io. Two choices are made **once, by the product**, on the crates that own them ([RFC 0003](https://forge.docs.astercosm.com/en/rfcs/0003-tls-backends-and-crypto-provider/)):

- **Database backends** (`sqlite`, `postgres`, `mysql`) and the **database TLS backend** are features of `aster_forge_db_migration`, which forwards them to `aster_forge_db`. A product without migrations selects them on `aster_forge_db`. Both crates enable all three backends and `rustls-aws-lc-rs` by default.
- **TLS for HTTP, mail and Redis** is a feature of `aster_forge_http`, `aster_forge_mail` and `aster_forge_redis`: one of `rustls-aws-lc-rs` (the default) or `native-tls`. The rustls crypto provider is aws-lc-rs across the product; a second one, enabled on rustls by any dependency, fails to compile. ring is not supported (rustls deprecated its ring provider in 0.23.48).

Other Forge crates never select a backend. A domain crate's tables come with its `store` feature, and `migrations` adds its migration entries.

```toml
[dependencies]
# Backends and database TLS, selected once, on the migration crate.
aster_forge_db_migration = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_db_migration", default-features = false, features = ["sqlite", "postgres", "rustls-aws-lc-rs"] }
# No features here: a backend enabled only on aster_forge_db fails the build.
aster_forge_db = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_db", default-features = false }
aster_forge_runtime = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_runtime", features = ["migrations"] }
aster_forge_audit = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_audit", features = ["migrations"] }
aster_forge_logging = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_logging" }
# The product's own Migrator; no driver or TLS features.
sea-orm-migration = { version = "2.0.4", default-features = false, features = ["runtime-tokio"] }
```

### Run migrations and build stores

`run_product_migrations` takes a cross-process lock, runs the pending Forge entries of the domains you extend, then your own `Migrator`, and verifies every Forge table and column. It returns `ForgeReady` only when that check passes, and stores are built from it without a database query:

```rust
use std::sync::Arc;

use aster_forge_audit::AuditLogStore;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_utils::time::{SystemClock, TimeSource};

// The process's one time source and its one clock, built once at startup: the stores read the
// clock the `ForgeReady` carries, and the product keeps a clone for its own reads.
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

A store whose domain was not extended fails at `connect` with an error naming the migrations to add. The second argument is the store's configuration: the `DbHandles` for a store that opens from them (audit does), the `RuntimeId` for the mail outbox, `()` for a store without one.

### Start from the service template

[`templates/aster-service-actix`](templates/aster-service-actix) is a `cargo generate` template for a new Actix service. It wires the runtime, database, migrations, background tasks, mail outbox and audit components, with a frontend panel and CI.

```bash
cargo generate --git https://github.com/AsterCommunity/AsterForge.git \
  templates/aster-service-actix \
  --no-workspace \
  --name aster_product_service
```

The [new project integration guide](https://forge.docs.astercosm.com/guide/new-project-integration/) (in Chinese) covers the full startup order, features per crate, and how audit, mail, tasks, config and cache plug in. [Integration principles](https://forge.docs.astercosm.com/guide/integration-principles/) describes what belongs in Forge and what stays in the product.

## Status

AsterForge is pre-1.0. Breaking changes are expected between releases and are listed in [CHANGELOG.md](CHANGELOG.md), with migration notes for products. Crates are versioned and published individually.

The minimum supported Rust version is **1.95** (`rust-version = "1.95.0"`, edition 2024).

## Documentation

- [Documentation site](https://forge.docs.astercosm.com/) and [English overview](https://forge.docs.astercosm.com/en/)
- [Crate overview](https://forge.docs.astercosm.com/crates/): an integration page per crate, with the API reference on [docs.rs](https://docs.rs)
- [RFCs](https://forge.docs.astercosm.com/en/rfcs/): crate layers and domain-owned tables (0001), crate test plans (0002), TLS backends and the crypto provider (0003)
- [Reference projects](https://forge.docs.astercosm.com/en/guide/reference-projects/)

The per-crate integration pages are written in Chinese; the English site has the overview, the guide index and the RFCs.

## Contributing

Issues and pull requests are welcome. Read [AGENTS.md](AGENTS.md) first: it describes the boundary between Forge and products, the code conventions and the validation each change needs.

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all

# Documentation site (Bun, Node.js from docs/.nvmrc)
cd docs && bun install && bun run docs:build
```

## Security

Do not report vulnerabilities in public issues or pull requests. Email `report@astercosm.com` with a subject starting with `[AsterForge Security]`.

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
