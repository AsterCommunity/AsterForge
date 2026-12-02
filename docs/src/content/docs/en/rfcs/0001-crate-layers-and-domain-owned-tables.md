---
title: "RFC 0001: Crate layers and domain-owned tables"
---

| Field | Value |
| --- | --- |
| Number | RFC 0001 |
| Status | Accepted (2026-12-03) |
| Date | 2026-12-03 |
| Tracking issue | [#178](https://github.com/AsterCommunity/AsterForge/issues/178) |
| Related | #110, #165, #170, #172, #175, #177 |

## Summary

1. **Layers.** Every crate belongs to one of L0–L3. Dependencies point only to lower layers. Same-layer dependencies must be listed one by one. Optional dependencies count; dev-dependencies don't. CI enforces this from `cargo metadata`.
2. **Domain-owned tables.** `aster_forge_db` and `aster_forge_db_migration` provide mechanisms only and know no tables. Each Forge table lives in the crate that owns it, together with its entity, store/facade, migration entries, legacy importer and container tests. Explicit `store` and `migrations` features turn these on. At startup, products pass the domains' migration entries explicitly. The history stays in #170's separate `aster_forge_migrations` table.

## Background: the problem is the crate boundaries

The structural problems we keep running into trace back to one cause: **a domain is split across three crates, and the low-level crate depends on domain crates.**

Audit as an example:

| Part | Current location |
| --- | --- |
| Entity, store, CSV export queries | `aster_forge_db`, module `audit_log` (feature `audit-log`) |
| Table migration | `aster_forge_db_migration`, `m20261202_000103_audit_logs` (feature `audit-log`) |
| Writer, CSV encoding | `aster_forge_audit` |

The mail outbox, scheduled tasks, runtime leases and system config are split the same way. The results:

- **The low layer depends upward.** `aster_forge_db` optionally depends on `aster_forge_mail`, `aster_forge_tasks`, `aster_forge_config` and `aster_forge_runtime`, and non-optionally on `aster_forge_metrics`. Meanwhile `aster_forge_audit` depends on `aster_forge_db`, so domain crates sit on both sides of `db`.
- **Mirrored features.** `db` and `db_migration` each keep the same set of per-table features (`audit-log`, `mail-outbox`, `mail-outbox-native-tls`, `scheduled-task`, `system-config`).
- **No good home for tests.** A container test on real Forge tables needs the store (in `db`) and the real DDL (in `db_migration`).
  - In `db`, it needs a dev-dependency cycle.
  - Entity-built tables are wrong on MySQL (#177).
  - Moving the tests into `db_migration` patches over the boundary problem instead of fixing it.
- **Larger PRs.** Changing one domain touches three or four crates; #165 changed `db`, `db_migration`, `audit` and `mail`.
- **Facade-only by convention.** With the entities in `db`, "products use the facade only" can only be documented and reviewed.

**Tables can't simply be moved; the layering comes first.** Cargo rejects a dependency cycle **even when it runs through an optional dependency whose feature is not enabled**; a minimal workspace confirms this with `cyclic package dependency`. Today `db → metrics → config`, and `metrics` optionally depends on `runtime`. Letting `config` own system config or `runtime` own leases directly would create `config → db → metrics → config` and `runtime → db → metrics → runtime`. What sits below what must be settled first.

## Layer rules

| Layer | Role |
| --- | --- |
| **L0 primitives** | Know no other Forge infrastructure and depend only on L0. `db` and `db_migration` belong here: mechanisms only, no tables. |
| **L1 infrastructure** | Runtime mechanisms built on L0. They may own tables through `store` / `migrations` features. |
| **L2 domains** | Product-neutral domain capabilities. They may own tables. |
| **L3 compositions** | Kernels and adapters that combine several domains. |
| Test support | Outside the layers and used only as a dev-dependency (`aster_forge_test`). |

1. **Dependencies point only to lower layers.**
2. **Same-layer dependencies are listed.** L1 crates naturally depend on each other (for example `tasks → runtime`). That is allowed, but each such dependency is recorded in this document and in the crate's metadata. Any unlisted same-layer dependency is an error.
3. **Optional dependencies count**, as they do in Cargo's cycle detection. **Dev-dependencies don't.**
4. **Mechanical enforcement.** Each crate declares in `Cargo.toml`:

   ```toml
   [package.metadata.aster-forge]
   layer = "L1"
   same-layer-deps = ["aster_forge_config", "aster_forge_runtime"]
   ```

   `scripts/ci/check-crate-layers.py` reads `cargo metadata` and fails on any of:
   - a dependency on a higher layer;
   - an unlisted same-layer dependency;
   - a crate without a layer.

   It compares metadata only and parses no source.

## Layer table

"Current dependencies" lists internal normal dependencies only (`?` marks optional ones); dev-dependencies are omitted.

### L0 primitives

| Crate | Role | Current dependencies | Target |
| --- | --- | --- | --- |
| `aster_forge_utils` | Small shared helpers | — | unchanged |
| `aster_forge_api` | API response and pagination types | — | unchanged |
| `aster_forge_api_docs_macros` | OpenAPI attribute macros | — | unchanged |
| `aster_forge_macros` | String protocol enum macros | — | unchanged |
| `aster_forge_config_macros` | Config section validation derives | — | unchanged |
| `aster_forge_alloc` | Allocator statistics | — | unchanged |
| `aster_forge_crypto` | Password hashing, digests, secret envelopes | — | unchanged |
| `aster_forge_validation` | Input validation and normalization | — | unchanged |
| `aster_forge_http` | Outbound HTTP client mechanics | — | unchanged |
| `aster_forge_xml` | Bounded XML parsing | `utils` | unchanged |
| `aster_forge_process` | Bounded child processes | — | unchanged |
| `aster_forge_panic` | Panic reporting | — | unchanged |
| `aster_forge_storage_core` | Driver-independent storage helpers | — | unchanged |
| `aster_forge_file_classification` | Extensions and file categories | — | unchanged |
| `aster_forge_cloud_files_core` | Portable cloud-files core | — | unchanged |
| `aster_forge_db` | Connections, retry, pagination, search, sorting, transaction primitives, row locks, the `ForgeStore` mechanism, pause points | `api`, `config?`, `mail?`, `metrics`, `runtime?`, `tasks?`, `utils` | depends only on `api`, `utils`; **owns no tables** |
| `aster_forge_db_migration` | Migration runner, separate history table, migration lock, DDL helpers, import mechanics | `db` | depends only on `db`; **no tables or per-table features** |

### L1 infrastructure

| Crate | Role | Current dependencies | Owns table | Listed same-layer deps |
| --- | --- | --- | --- | --- |
| `aster_forge_events` | Transient event transport | `utils` | — | — |
| `aster_forge_config` | Runtime configuration mechanics | `config_macros`, `events`, `utils` | `aster_forge_system_config` | `events` |
| `aster_forge_runtime` | Process/runtime primitives, components, leases | `utils` | `aster_forge_runtime_leases` | — |
| `aster_forge_tasks` | Background task mechanics | `config?`, `runtime?`, `utils` | `aster_forge_scheduled_tasks` | `config`, `runtime` |
| `aster_forge_cache` | Cache abstractions and backends | `config`, `runtime?`, `utils?` | — | `config`, `runtime` |
| `aster_forge_metrics` | Metrics recorders and registration | `alloc?`, `config`, `crypto?`, `http?`, `runtime?` | — | `config`, `runtime` |
| `aster_forge_observability` | HTTP observability endpoints | `metrics?` | — | `metrics` |
| `aster_forge_logging` | Tracing setup | `config` | — | `config` |

### L2 domains

| Crate | Role | Current dependencies | Owns table |
| --- | --- | --- | --- |
| `aster_forge_audit` | Audit writing and export | `db?`, `mail?`, `runtime` | `aster_forge_audit_logs` |
| `aster_forge_mail` | Mail sending, outbox dispatch | `runtime?`, `tasks?`, `utils`, `validation` | `aster_forge_mail_outbox` |
| `aster_forge_auth` | Sessions, JWT, passwords, login backoff | `cache?`, `crypto?`, `validation?` | auth redo tables (verification, cooldown); ownership decided before P6 |
| `aster_forge_external_auth` | External auth provider drivers | `crypto`, `http?`, `utils`, `validation` | external auth tables; ownership decided before P11 |
| `aster_forge_webdav` | WebDAV protocol engine | `utils`, `xml` | — |
| `aster_forge_cloud_files_linux` / `_windows` / `_macos_bridge` | Cloud-files platform adapters | `cloud_files_core` | — |

### L3 compositions

| Crate | Role | Current dependencies |
| --- | --- | --- |
| `aster_forge_middleware` | HTTP middleware and Actix/Axum adapters | `auth?`, `metrics?`, `utils` |
| Account-flow kernel (planned) | Activation, reset, email change, external sign-in flows | decided by the auth redo |

### Test support

| Crate | Role | Current dependencies |
| --- | --- | --- |
| `aster_forge_test` | Test containers and fixtures, dev-dependency only | `http?`, `utils` |

## Current violations and fixes

| Violation | Fix |
| --- | --- |
| `db` (L0) depends on `mail?`, `tasks?`, `config?`, `runtime?` (L1/L2) | These exist only for the table stores in `db`. They are removed when the tables move to their owning crates. |
| `db` (L0) depends on `metrics` (L1) | Invert it. The query-metrics trait and `DbQueryKind` move into `db`, and `metrics` implements them behind a `db` feature, or products wire them at startup. `metrics → db` is L1 → L0, the right direction. |
| `db_migration` knows every Forge table | Migration entries move to the owning crates. `db_migration` keeps the runner, history table, lock, DDL helpers and import mechanics. |
| `audit` (L2) depends on `mail` (L2), unlisted | It only uses the component name `MAIL_OUTBOX_COMPONENT` to declare shutdown order. Products pass component dependencies explicitly instead, and the dependency goes away. |

All other current dependencies already follow the rules. The same-layer dependencies listed in the L1 table are ordinary dependencies between mechanisms and stay.

## Domain-owned tables

### Layout of a domain crate

```text
aster_forge_audit/
  src/store/        entity (crate-private), store/facade, schema names   ← feature `store` (depends on aster_forge_db)
  src/migrations/   frozen migration entries, legacy importer            ← feature `migrations` (depends on aster_forge_db_migration)
  tests/            container tests: tables from this crate's migrations, behaviour of this crate's store
```

- **`store`**: the entity, rows, store/facade and the `ForgeStore` implementation. The entity is crate-private, so the compiler enforces facade-only access.
- **`migrations`**: the domain's frozen migration entries and legacy importer. Runtime-only consumers leave it off, so `db_migration` and `sea-orm-migration` stay out of their dependency tree. This keeps the 2026-12-02 decision, enforced by the CI isolation check.
- **Container tests live in the domain crate.** It depends on both `db` and `db_migration`, so it creates its tables with its own entries and tests its own store. No cycle is needed, and the tests don't have to move into `db_migration`; option A in #177 is temporary.
- **Schema-consistency tests** (migrated schema equals the entity-derived schema) exist per domain, using a shared test helper from `db_migration`.

### Explicit migration entry point

Same shape as before: the product extends the Forge migrations, now one domain at a time.

```rust
let forge = ForgeMigrations::new()
    .extend(aster_forge_runtime::migrations())
    .extend(aster_forge_audit::migrations())
    .extend(aster_forge_mail::migrations());

run_product_migrations::<Migrator>(&db, forge, &options).await?;
```

- **The semantics of #170 stay.** Forge entries go into the separate `aster_forge_migrations` history and run before the product's migrations, under the migration lock, followed by verification. `extend` only collects entries. It does **not** append them to the product's own `seaql_migrations` list. #170 replaced that pre-#170 "append at the end of the product list" design: it collided with tables products had already shipped, and its order on fresh installs was wrong.
- **Entry names carry a domain prefix**, for example `audit/m20261204_000001_audit_logs`, so they stay unique in the shared history.
- **No cross-domain dependencies.** Entries never add cross-domain foreign keys or DDL dependencies, so the order of `extend` calls across domains doesn't matter. Extending the same domain twice is an error.
- **Fail fast.** A history that holds entries this build doesn't know (for example after dropping a domain) stops startup with #170's `UnknownHistory`.
- **Store construction is explicit too.** `ForgeStores::new(db).add::<AuditLogDbStore>(()).finish().await?` reports every gap in one error.

### Table ownership

| Table | Today | Target |
| --- | --- | --- |
| `aster_forge_runtime_leases` | `db` + `db_migration` | `aster_forge_runtime` (L1) |
| `aster_forge_scheduled_tasks` | `db` + `db_migration` | `aster_forge_tasks` (L1) |
| `aster_forge_system_config` | `db` + `db_migration` | `aster_forge_config` (L1), together with #172 |
| `aster_forge_mail_outbox` | `db` + `db_migration` | `aster_forge_mail` (L2) |
| `aster_forge_audit_logs` | `db` + `db_migration` | `aster_forge_audit` (L2) |
| verification, cooldown, external auth | not merged yet (auth redo) | written directly in the owning crate |

## Phases

**Window:** The migration entries since #170 are unreleased (release PR #168 is still open). Renaming and moving them now needs no compatibility work. All phases ship before the next Forge release.

0. **This RFC and the layer table are agreed** (#178).
1. **Mechanisms, no table moves.**
   - Add layer metadata to every crate, plus `check-crate-layers.py`. Current violations are listed as `TODO(RFC-0001)` exceptions that later phases delete.
   - `db` stops depending on `metrics` (inversion).
   - `db_migration` takes explicit, domain-prefixed entry sets (`ForgeMigrations`).
   - The `ForgeStore` mechanism (from #165).
2. **Pilot: audit** (after #165 merges). Its table, store, entries, importer and tests move into `aster_forge_audit`, and `audit → mail` becomes an explicit input.
3. **Remaining domains:** `mail`, `tasks`, `runtime`, and `config` (folding in #172). Per-table features and the related dependencies are removed from `db` and `db_migration`, and the exceptions are deleted.
4. **Auth redo** from P6 on writes its tables directly in their owning crates. The container tests of #177 land in their domain crates.

Each phase is one or a few independently reviewable PRs. Table moves are mechanical (no behaviour change) to keep them reviewable.

## Relation to work in flight

- **#165 (mail/audit)** finishes on the current boundaries, because it is mostly about behaviour. Moving files is mechanical and cheaper afterwards.
- **#175 / #177.** #175 only does the CI wiring and the coverage-by-construction script; the tests stay where they are, and so do the two ALTER fix-ups for now. #177 is resolved in phases 3–4: the tests land in their domain crates, and `create_table_from_entity` for Forge tables is forbidden from then on.
- **#172 (store unification)** folds into phase 3, alongside the `config`, `tasks` and `runtime` moves.
- **Auth redo.** P1 (#176) and P2 are unaffected. PRs that add tables (P6, P11, …) start after phase 1 and follow the new boundaries.

## Open questions

1. **TLS backend selection.** A domain crate's `store` feature should not pick a TLS backend. Products choose it once through `aster_forge_db`, and domain crates use `default-features = false`. To be settled with #166.
2. **Which crate owns the auth tables:** `aster_forge_auth`, `aster_forge_external_auth`, or the L3 account-flow kernel. Settle before P6.
3. **Whether `metrics` implements `db`'s metrics trait or products wire it.** Decide in the phase 1 PR.
