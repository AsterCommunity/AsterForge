<p align="center">
  <img src="docs/public/favicon.svg" alt="AsterForge" width="112" />
</p>

<h1 align="center">AsterForge</h1>

<p align="center">
  Shared runtime foundation and infrastructure kernel for Aster services.
  <br />
  Product-neutral components, schemas, stores, and lifecycle mechanics for AsterDrive, AsterYggdrasil, and future Aster projects.
</p>

<p align="center">
  <a href="https://forge.docs.astercosm.com/"><img alt="Documentation Site" src="https://img.shields.io/badge/docs-Starlight-0F766E?logo=astro&logoColor=white"></a>
  <a href="https://codecov.io/github/AsterCommunity/AsterForge"><img alt="Coverage" src="https://codecov.io/github/AsterCommunity/AsterForge/graph/badge.svg?token=IefDQVj2y6"></a>
  <a href="https://forge.docs.astercosm.com/guide/"><img alt="Chinese Guide" src="https://img.shields.io/badge/guide-中文-E11D48"></a>
  <a href="https://forge.docs.astercosm.com/en/"><img alt="English Overview" src="https://img.shields.io/badge/overview-English-2563EB"></a>
  <a href="https://forge.docs.astercosm.com/crates/"><img alt="Crate Docs" src="https://img.shields.io/badge/crates-reference-059669"></a>
  <img alt="Rust 1.95+" src="https://img.shields.io/badge/rust-1.95%2B-B7410E?logo=rust&logoColor=white">
  <img alt="License MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0F172A">
</p>

<p align="center">
  English | <a href="README.zh.md">中文</a>
</p>

## What is AsterForge?

AsterForge is the shared runtime foundation for Aster products. What started as a home for duplicated helper functions is now the product-neutral infrastructure kernel that Aster services plug into. Forge covers lifecycle management, component registration, health reporting, shutdown ordering, configuration reload, cache backends, database-owned infrastructure tables, mail outbox dispatch, audit log mechanics, scheduled tasks, runtime leases, logging, metrics, panic handling, API helpers, Actix middleware, external-auth connectors, storage key helpers, and validation.

Forge is not a product business framework. Product-specific code — permissions, user-facing API semantics, product entities, task payloads/results, audit action enums, presentation rules, and business repositories — stays in the owning application repositories. Forge only owns what multiple Aster services need in common: product-neutral runtime mechanics, shared database schemas/stores, component graph contracts, retry/claim/lease rules, and cross-process coordination.

The target shape for a new product is a thin entrypoint:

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

Product code still owns resource creation and business semantics; Forge owns the reusable lifecycle and persistence mechanics behind those components.

All crate names use the `aster_forge_*` prefix. The workspace targets Rust `1.95.0+` and edition 2024, and is dual-licensed under `MIT OR Apache-2.0`.

## Crates

| Area | Crates |
| --- | --- |
| Runtime kernel | [`aster_forge_runtime`](https://forge.docs.astercosm.com/crates/aster_forge_runtime/), [`aster_forge_process`](https://forge.docs.astercosm.com/crates/aster_forge_process/), [`aster_forge_config`](https://forge.docs.astercosm.com/crates/aster_forge_config/), [`aster_forge_logging`](https://forge.docs.astercosm.com/crates/aster_forge_logging/), [`aster_forge_metrics`](https://forge.docs.astercosm.com/crates/aster_forge_metrics/), [`aster_forge_panic`](https://forge.docs.astercosm.com/crates/aster_forge_panic/), [`aster_forge_alloc`](https://forge.docs.astercosm.com/crates/aster_forge_alloc/) |
| Web and API | [`aster_forge_api`](https://forge.docs.astercosm.com/crates/aster_forge_api/), [`aster_forge_api_docs_macros`](https://forge.docs.astercosm.com/crates/aster_forge_api_docs_macros/), [`aster_forge_middleware`](https://forge.docs.astercosm.com/crates/aster_forge_middleware/), [`aster_forge_observability`](https://forge.docs.astercosm.com/crates/aster_forge_observability/), [`aster_forge_external_auth`](https://forge.docs.astercosm.com/crates/aster_forge_external_auth/), [`aster_forge_http`](https://forge.docs.astercosm.com/crates/aster_forge_http/), [`aster_forge_webdav`](https://forge.docs.astercosm.com/crates/aster_forge_webdav/) |
| Data, coordination, and background work | [`aster_forge_db`](https://forge.docs.astercosm.com/crates/aster_forge_db/), [`aster_forge_db_migration`](https://forge.docs.astercosm.com/crates/aster_forge_db_migration/), [`aster_forge_cache`](https://forge.docs.astercosm.com/crates/aster_forge_cache/), [`aster_forge_tasks`](https://forge.docs.astercosm.com/crates/aster_forge_tasks/), [`aster_forge_mail`](https://forge.docs.astercosm.com/crates/aster_forge_mail/), [`aster_forge_audit`](https://forge.docs.astercosm.com/crates/aster_forge_audit/) |
| Storage and domain-neutral helpers | [`aster_forge_cloud_files_core`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_core/), [`aster_forge_cloud_files_linux`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_linux/), [`aster_forge_cloud_files_macos_bridge`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_macos_bridge/), [`aster_forge_cloud_files_windows`](https://forge.docs.astercosm.com/crates/aster_forge_cloud_files_windows/), [`aster_forge_storage_core`](https://forge.docs.astercosm.com/crates/aster_forge_storage_core/), [`aster_forge_file_classification`](https://forge.docs.astercosm.com/crates/aster_forge_file_classification/) |
| Utilities | [`aster_forge_macros`](https://forge.docs.astercosm.com/crates/aster_forge_macros/), [`aster_forge_crypto`](https://forge.docs.astercosm.com/crates/aster_forge_crypto/), [`aster_forge_utils`](https://forge.docs.astercosm.com/crates/aster_forge_utils/), [`aster_forge_validation`](https://forge.docs.astercosm.com/crates/aster_forge_validation/), [`aster_forge_xml`](https://forge.docs.astercosm.com/crates/aster_forge_xml/) |
| Authentication | [`aster_forge_auth`](https://forge.docs.astercosm.com/crates/aster_forge_auth/), [`aster_forge_auth_account`](https://forge.docs.astercosm.com/crates/aster_forge_auth_account/) |

Panic reporting supports private report writers and separate human, silent or product-defined CLI diagnostics; see the [panic contract](https://forge.docs.astercosm.com/crates/aster_forge_panic/).

## Integration rules

- Keep product permissions, user-facing errors, business repositories, API semantics, task payloads/results, audit actions/details, and presentation rules in the product repository.
- Use Forge-owned schema/store builders for product-neutral infrastructure tables such as runtime leases, scheduled tasks, mail outbox, and audit logs.
- Register runtime subsystems through Forge components instead of hand-writing shutdown order in product entrypoints.
- Map Forge errors at the product service boundary.
- Write explicit product-side adapters for metrics, runtime config, permission, audit presentation, and policy decisions.
- Use AsterDrive and AsterYggdrasil as references, not as reasons to move business logic into Forge.

See [`New Project Integration`](https://forge.docs.astercosm.com/guide/new-project-integration/) for the target new-product shape and [`Integration Principles`](https://forge.docs.astercosm.com/guide/integration-principles/) for the detailed boundary rules.

## Service template

Start a new Aster service from the bundled `cargo generate` template:

```bash
cargo generate --git https://github.com/AsterCommunity/AsterForge.git \
  templates/aster-service-actix \
  --name aster_product_service \
  --define server_port=3000
```

The template wires a thin product entrypoint to Forge runtime components. Generation prompts are limited to the package description and HTTP port. Forge dependencies point at the official AsterForge Git repository, with conservative defaults for the server, database, cache, config sync, and logging. The database URL and config sync topic derive from the project name, and file logging stays disabled by default. A migration crate for Forge-owned infrastructure tables is included, and Cargo metadata such as `env!("CARGO_PKG_NAME")` provides the process, health, panic, and placeholder mail display names.

Build and CI follow the AsterDrive model: a pinned toolchain with a split dev profile, isolated debug/test frontend fallbacks, release-time frontend enforcement, tracked OpenAPI/TypeScript artifacts with drift checks, coverage summaries, dependency-triggered audits, and PostgreSQL/MySQL migration smoke jobs. Product repositories still own their business routes, product migrations, config registry, audit enums/details, task payloads/results, and mail template rendering.

## Documentation

- [Documentation site](https://forge.docs.astercosm.com/)
- [Chinese guide](https://forge.docs.astercosm.com/guide/)
- [New project integration guide](https://forge.docs.astercosm.com/guide/new-project-integration/)
- [English overview](https://forge.docs.astercosm.com/en/)
- [Crate overview](https://forge.docs.astercosm.com/crates/): every crate with its integration guide and its API reference on [docs.rs](https://docs.rs)
- [Reference projects](https://forge.docs.astercosm.com/guide/reference-projects/)

For now, the Chinese crate pages are the authoritative integration reference, and the Rust API reference lives on docs.rs for each published version; the English pages serve as entry points while the crate-by-crate documentation is being mirrored.

## Development

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all
```

Documentation site (Astro Starlight, Node.js from `docs/.nvmrc`):

```bash
cd docs
bun install
bun run docs:dev      # local dev server
bun run docs:build    # build, validate links and check routes
bun run docs:preview  # serve the built site
```

The Rust API reference is published by docs.rs from crates.io releases; each crate's `[package.metadata.docs.rs]` selects the features it documents.

## Project structure

```text
crates/                 Rust workspace crates
docs/                   Astro Starlight documentation site and crate integration guides
developer-docs/         Compatibility entry points for developer documentation
scripts/                Repository maintenance scripts
tools/                  Standalone repository tools, including the Forge release planner
templates/              cargo-generate templates for new Aster services
```

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option, as declared in the workspace package metadata.
