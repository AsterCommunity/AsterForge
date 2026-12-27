# AGENTS.md

This file is for agents working in the AsterForge repository. Understand the project boundaries before changing code. Forge is no longer a dumping ground for duplicated functions; it is the shared runtime foundation for Aster products. That still does not make it a place for product business logic, because pulling that logic back out later is a miserable job.

## Project Positioning

AsterForge is the shared Rust crate workspace and product-neutral runtime kernel for Aster projects. It consolidates reusable infrastructure mechanics, component lifecycle management, shared schemas and stores, background-task runtime mechanics, configuration synchronization, cache backends, mail outbox handling, audit-log mechanics, and health and shutdown reporting.

It is evolving into a common framework foundation for Aster products, but it is not a repository for relocating the business layers of AsterDrive or AsterYggdrasil. Product repositories continue to own business semantics; Forge owns reusable mechanics.

Forge should own:

- Lifecycle infrastructure such as `AsterRuntime`, the runtime component registry, health checks, startup and shutdown phases, and signal handling.
- Product-neutral API helpers, pagination, cursors, sorting, and OpenAPI macros.
- Infrastructure mechanics such as caching, database connections, transactions, retries, metrics, logging, and panic hooks.
- Product-neutral database schemas, index builders, and stores for runtime leases, the scheduled-task catalog, mail outbox, and audit logs.
- Generic background-task mechanics such as leases, heartbeats, dispatch, runtime workers, step state, and scheduled-task due-run claims.
- Product-neutral mail mechanics such as senders, outbox dispatch, retry decisions, and template catalogs.
- Product-neutral audit mechanics such as the audit runtime component and audit-log write, query, count, and delete operations.
- Runtime configuration infrastructure such as the configuration registry, structured value conversion, runtime snapshots, and reload notifications.
- Reusable utilities for validation, cryptography, storage keys, and S3 endpoint normalization.

Forge should not own:

- Product business entities, product API DTOs, product permission models, or user, team, and organization rules.
- Historical product migrations. Products own their migration lists, names, ordering and product tables. Forge's own infrastructure tables (`aster_forge_*`) are not in product lists: products extend the domains' migration sets explicitly (`ForgeMigrations::new().extend(...)`, sets named by reverse-DNS domains), and `run_product_migrations` runs them in their own history (`aster_forge_migrations`) before the product Migrator, verifies them and returns the `ForgeReady` stores are built from (see that crate's AGENTS.md and RFC 0001).
- Product repository SQL. Forge may own product-neutral store and query mechanics such as audit cursor queries, mail-outbox claims, and scheduled-task claims.
- Product audit-action enums, detail schemas, presentation, permissions, or business-statistics definitions.
- Product business state machines.
- Product API error text, status codes, localization, or frontend presentation policy.
- AsterDrive- or AsterYggdrasil-specific task kinds, payloads and results, storage policies, or external-auth account-binding rules.
- Thin wrappers with no semantic value that exist only to make code look uniform.

## Required Reading Before Making Changes

Before implementing anything, read the documentation first, then the code, and only then inspect downstream replacement points. Do not reverse that order. Do not be lazy, kitty.

1. Read the entry-point documentation:
   - `README.md`
   - `docs/src/content/docs/guide/index.md`
   - `docs/src/content/docs/guide/new-project-integration.md`
   - `docs/src/content/docs/guide/integration-principles.md`
   - `docs/src/content/docs/guide/reference-projects.md`

2. Read the relevant crate documentation:
   - `docs/src/content/docs/crates/aster_forge_api.md`
   - `docs/src/content/docs/crates/aster_forge_config.md`
   - `docs/src/content/docs/crates/aster_forge_tasks.md`
   - Or the `docs/src/content/docs/crates/*.md` pages directly involved in the task.

3. Read the corresponding crate code:
   - `crates/<crate>/Cargo.toml`
   - `crates/<crate>/src/lib.rs`
   - `crates/<crate>/src/**/*.rs`
   - `crates/<crate>/tests/**/*.rs`

4. Only then inspect reference projects or downstream integration points:
   - Prefer AsterYggdrasil for lightweight integrations with clear boundaries.
   - Use AsterDrive for complete but more complex integrations.

Reference projects may confirm an integration pattern. They are not justification for moving business logic into Forge.

## Integration and Replacement Workflow

For tasks such as "integrate Forge," "replace the existing function," or "extract a shared module," map the replacement relationship before changing code. Do not ask only whether functions are duplicated. Also determine whether Forge should own a complete mechanism consisting of a component, schema builder, store, runner, registry, and query layer.

Before replacing anything, confirm at least the following:

- Does the existing function or module implement shared mechanics or product semantics?
- Should the work extract only a function, or a complete mechanism such as a component, schema or index builder, store, runner, registry, hook, and test model?
- Does Forge already provide an equivalent API?
- At which layer should Forge errors be mapped into product errors?
- Does the product need to retain an adapter, trait implementation, metrics, audit behavior, or permission check?
- Which existing behaviors need test coverage to prevent semantic drift during replacement?

Before editing, write down these four columns:

```text
Old function/module -> Forge API/component/schema/store -> Product-owned responsibility -> Required behavior tests
```

If an old function is a meaningless thin wrapper that only calls Forge without mapping errors, injecting configuration, recording metrics, or expressing product semantics, remove the wrapper and call Forge directly.

If an old function carries a product-boundary responsibility such as error mapping, configuration injection, audit, metrics, or permission checks, retain the product-side adapter and keep those responsibilities out of Forge.

## Code-Boundary Rules

- Shared mechanics and the product-neutral runtime foundation belong in Forge; product semantics remain in product repositories.
- Forge error types describe infrastructure or mechanism failures only. Product API layers decide status codes, messages, and error envelopes.
- Write trait adapters explicitly in product code. Do not rely on hidden global state or make product crates depend on Forge implementation details.
- Do not introduce global singletons, implicit registries, or untestable static product state merely to remove a few lines of code.
- Do not make `aster_forge_api` depend on Actix, Axum, or concrete product entities.
- Each Forge-owned table belongs to the domain crate that owns its mechanics (RFC 0001 "Domain-owned tables"). `aster_forge_audit` is the template: feature `store` (a `ForgeStore` built from `ForgeReady`, a crate-private entity, one `pub const DOMAIN`) and feature `migrations` (depends on `store`; `pub fn migrations()` returning `ForgeMigrationSet::new(DOMAIN, Store::tables())`, one frozen module per entry built with `aster_forge_db_migration::CreateForgeTable` and its `ddl` helpers, entry sequence counting from `000001` within the domain, the legacy import through `LegacyImport::new`), with a typed store error (`InvalidEntry { field, problem }` and `Database(DbError)` whose `Display` hides driver text), never a `DbError` for a domain case; `MailOutboxStoreError` follows it. Domain crates depend on `aster_forge_db` and `aster_forge_db_migration` with `default-features = false` and never select a database TLS backend. Their container tests create tables only through their own migrations and `run_product_migrations` (never `create_table_from_entity` or another entity DDL builder; the shared clippy contract rejects them outside the schema-equals-entity check, #177), and their schema-equals-entity test uses `aster_forge_db_migration`'s `test-support`. `aster_forge_mail`, `aster_forge_tasks`, `aster_forge_runtime` and `aster_forge_config` own `aster_forge_mail_outbox`, `aster_forge_scheduled_tasks`, `aster_forge_runtime_leases` and `aster_forge_system_config` the same way; `aster_forge_db` owns no table. A domain store is named `XStore`, or `XDbStore` when the crate already has a backend-neutral `XStore` trait it implements. All tables carry the `aster_forge_` prefix; schema changes ship as new entries of the table's Forge migration set, never as builders products call. Startup checks that every entry has run and every declared table and column exists (`run_product_migrations`). Every store of a Forge table is a `ForgeStore` (`AuditLogStore`, `MailOutboxStore`, `ScheduledTaskDbStore`, `RuntimeLeaseDbStore`, `SystemConfigStore`) and proves its tables at construction. Entities, row types and table names stay crate-private where possible; products use the stores. Migrations are history and entities are current state: each Forge migration entry carries its own frozen DDL (in the owning domain crate), schema names come only from the owner's name constants, and a schema change is an entity change plus a new entry in the same PR (the schema-equals-entity tests check that the final migrated schema equals the entities, and each domain's release schema snapshots (`schema/<backend>/<table>.sql`, `testing::assert_schema_snapshot`) fail when a released entry changes the schema it shipped or a released entry is renamed, removed or reordered; the release workflow stamps the entries it ships, and tags each published crate `<crate>/<version>` at the release commit as the released signal). Runtime-only consumers enable only the domain crate's `store`; migrations are run by whatever component owns the schema, and the dependency direction is strictly migration → db. `aster_forge_db` must not own product business entities, historical product migrations, or business repository queries.
- Products use Forge-owned tables only through intention-level Forge APIs, never by writing them. A product sends mail by calling the mail API (for example "send this message, optionally delayed or superseding"), records an audit event by calling the audit API, and so on. Product code never builds rows, queries Forge entities, or runs SQL against Forge-owned tables. Forge therefore exposes intention-level entry points such as `MailOutboxStore::create_in` and `AuditLogStore::create_in`, whose `_in` methods take the product's transaction when the write must commit atomically with product data, and `AuditWriter::record` for buffered admission to the running writer. Every `_in` variant takes `txn: &impl aster_forge_db::transaction::InTransaction` (sealed: a transaction, or a `TransactionRef` lending one; never `&DatabaseTransaction` or `C: ConnectionTrait`, so a pool does not compile and `aster_forge_auth`'s witness can lend its transaction). It keeps entities, row structs and table names crate-private wherever the compiler can enforce it. If a product needs something the facade lacks, add it to the facade instead of exposing the table.
- Do not let `aster_forge_tasks` define product task kinds, payloads and results, administration APIs, or concrete task implementations.
- Do not let `aster_forge_config` define product configuration keys, categories, i18n text, administration APIs, or business normalizers.
- Do not copy Drive or Yggdrasil business enums, permission rules, or audit fields into Forge.

Crates are layered (L0 primitives, L1 infrastructure, L2 domains, L3 compositions, plus dev-only test support) as [RFC 0001](docs/src/content/docs/rfcs/0001-crate-layers-and-domain-owned-tables.md) defines. Each crate declares `[package.metadata.aster-forge] layer` and its `same-layer-deps`, and Rust CI runs `uv run scripts/ci/check-crate-layers.py`: normal and build dependencies, optional ones included, may only point to a lower layer or a listed same-layer crate. A new crate or a new same-layer dependency needs the RFC's layer table and the metadata updated together. Never add an entry to the script's `EXCEPTIONS`; it only holds the current violations the RFC phases remove.

Only `aster_forge_db` and `aster_forge_db_migration` select the database runtime and TLS backend (RFC 0001 open question 1): every other crate depends on them with `default-features = false` and no TLS feature, and on sea-orm, sea-orm-migration and sqlx without `runtime-*` or TLS features (a derive needs only `sea-orm = ["dep:sea-orm"]`). The same holds for the database backends (#293, RFC 0003 "Database backends"): `sqlite`, `postgres` and `mysql` exist only on those two crates (all three in `default`; `mysql` is MySQL only, MariaDB is unsupported), a product selects them once, on `aster_forge_db_migration` if it depends on it and otherwise on `aster_forge_db`, and no other crate enables a backend feature, a sea-orm or sea-orm-migration `sqlx-*` feature or a sqlx database feature; the workspace `sea-orm`, `sea-orm-migration` and `sqlx` entries carry no driver feature, and tests select backends in dev-dependencies. A backend on `aster_forge_db` that `aster_forge_db_migration` lacks fails the build (`links = "aster_forge_db"` metadata read by the migration crate's build script); no backend compiles, and every URL then fails `DatabaseConfig::validate` with `DbConfigProblem::BackendNotCompiled`. Driver-bound code stays in `aster_forge_db` (`lib.rs`, `connection.rs`, `connection/sqlite.rs`, the pool-size check in `testing/lock_wait.rs`) and `aster_forge_db_migration` (`coordination.rs` and its `postgres`/`mysql` modules) behind `#[cfg(feature = ...)]`; per-backend SQL elsewhere matches on `DatabaseBackend`, which every build has, and needs no cfg. A test that opens SQLite is gated on `sqlite` (module `#[cfg]` or `required-features`). Known upstream limitation: sea-orm-migration 2.0.4 depends on sea-orm with its default features (14 extra crates, +0.18 to 0.39 MB, RETURNING on SQLite, which `aster_forge_db`'s `sqlite` enables anyway); don't add a `[patch]` for it. Likewise only `aster_forge_redis` selects the Redis TLS backend (#166): `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` depend on it with `default-features = false`, construct Redis clients through it, and enable no TLS feature of `redis`. Their one exception is the default feature `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]` (#386, RFC 0003 amendment of 2026-12-08), so a product that keeps their defaults gets `rediss://` with no `aster_forge_redis` line; a product that wants native-tls or no TLS sets `default-features = false` on them and selects on `aster_forge_redis`. Every other crate, and each of the three on the others, depends on them with `default-features = false` and never enables `redis-rustls`. RFC 0003 (TLS backends and the rustls crypto provider) generalizes this: each **driver crate** (`aster_forge_http`, `aster_forge_mail`, `aster_forge_db`, `aster_forge_redis`) chooses its backend at compile time with at most one of `rustls-aws-lc-rs` (the default) or `native-tls`, both being a `compile_error!` in that crate and declared in `exclusive-features`; there is no runtime selection. Driver crates may differ from each other, but the rustls crypto provider is product-wide and is aws-lc-rs: every `rustls-aws-lc-rs` feature enables `aster_forge_tls/aws-lc-rs`. Forge supports no other rustls provider (ring was removed on 2026-12-08, RFC 0003 amendment); never add a ring TLS feature, and never enable ring on rustls, sqlx, lettre, rcgen or testcontainers. Nothing installs a rustls provider at run time (RFC 0003 rule 5): rustls derives its process default from its features when exactly one provider is compiled in, and a compile-time probe in `aster_forge_tls` fails the build when any dependency enables a second provider on rustls directly; never add an `install_default` call to a library path or a proof type for it. Never enable sea-orm's `runtime-tokio-rustls` (it maps to sqlx's ring): `aster_forge_db` selects sqlx's TLS feature itself next to sea-orm's TLS-free `runtime-tokio`. **Intermediate crates never choose**: they depend on driver crates with `default-features = false` (a plain dependency would enable the driver's default backend through them), declare no TLS features, and pick a backend only in dev-dependencies or test sets. A configuration that requires TLS in a build without a backend fails at construction with `aster_forge_tls::TlsNotCompiled`, wrapped once per crate. Rust CI runs `uv run scripts/ci/check-db-tls-selection.py` on `cargo metadata` and the root manifest for the database backends, the database, Redis and HTTP TLS backends and the provider; its `EXCEPTIONS` only shrink. Every workaround for an upstream TLS gap carries a comment, in code or in `Cargo.toml`, of the form `FIXME(TLS): <what we bypass and why>; remove when <upstream condition> (<upstream issue/PR link, or our tracking issue>)`; the same script lists them all in its output and fails one without "remove when". `uv run scripts/check-native-tls.py` checks that each crate's default features reach no native TLS and each `*native-tls*` feature alone reaches no rustls; forward a dependency feature with `dep?/feature` when the crate has a feature of the same name as the dependency.

Every pre-1.0 compatibility path for data, formats, configuration or product schemas from before the stable API (the legacy table imports and the `legacy:` keys they reserve, a serde alias for an old configuration field or stored value, lenient parsing kept for old stored values) carries a comment, in code or in `Cargo.toml`, of the form `TODO(1.0): <what this keeps compatible and why>; remove when <condition, such as "every product has squashed its migration history"> (#<tracking issue>)`, like `FIXME(TLS)`. 1.0 removes them, or decides to keep them, in one sweep from that list (#399). Add the marker in the PR that adds such a path, and add the site to the tracking issue. A genuine feature that also reads older input (key rotation in `SecretSealer`, unknown task names kept as text) is no compatibility path. An old *code* name is not kept at all: no `#[deprecated]` item, `pub type Old = New` alias or re-export under an old name; rename, migrate the callers and state the break in the CHANGELOG. `uv run scripts/ci/check-todo-markers.py` lists every marker and fails one without "remove when" or an issue reference, and any other spelling of the tag (`TODO(v1.0.0)`).

Every public item has exactly one public path ([RFC 0004](docs/src/content/docs/rfcs/0004-public-paths-and-module-layout.md)): a `pub mod` is a public path and its parent re-exports nothing from it, and a private module's items are re-exported by its parent. A crate with one domain exposes its items at the root from private modules; a crate with several domains exposes one public module per domain and re-exports nothing from them at the root. Modules are named by domain first, then framework or backend (`cors/{actix, axum}`); sibling modules never differ only by a suffix or plural; test support lives in `testing` behind `test-support`; a module with submodules is `x.rs` plus `x/` (no `mod.rs`), with no `#[path]` in `src/`; feature names follow the domain modules they gate. Rust CI runs `uv run scripts/ci/check-public-paths.py`; its `PENDING` table only shrinks, and the PR that fixes a crate removes its entry.

What CI tests for a crate is declared in that crate's manifest ([RFC 0002](docs/src/content/docs/rfcs/0002-crate-test-plans.md), fields in `.github/CI.md`): every crate runs the implicit generic set, a crate with features also the implicit `feature-tests` set (`cargo test` with `--no-default-features`, each feature alone and every compatible feature together, on Linux stable), and each extra feature combination, platform, service-backed test, expected compile error or special check is a `[[package.metadata.aster-forge.test]]` set, with mutually exclusive features in `exclusive-features`. Never add a crate-specific step to a workflow. A new test, example or bench target behind `required-features` needs a set that enables and runs it, or `uv run scripts/ci/crate-test-plan.py --check` fails; never add an entry to that script's `UNCOVERED`. Run a crate's sets locally with `uv run scripts/ci/crate-test-plan.py --run <crate> [<set>...]`. A `compile_fail` doctest names the error code that proves its rule (`compile_fail,E0451`): the generic set runs every crate's doctests on the MSRV, where the runner makes rustdoc check the code (#678), so a typo or a moved path fails instead of passing. A plain `cargo test --doc` does not check codes; `--run <crate> generic` does. Leave the code out only when the error has none (`compile_error!`, a denied lint), and then give the doctest a passing twin with the same imports and receiver. A struct literal that proves fields are private ends in `..todo!()`, so a field added later can't turn E0451 into another error.

## Crate Adoption Order

Integrate Forge in foundation order instead of treating it as a loose utility collection:

- Entry-point foundation: `aster_forge_runtime`, `aster_forge_logging`, `aster_forge_metrics`, `aster_forge_panic`, and `aster_forge_alloc`.
- Data and coordination: `aster_forge_db`, `aster_forge_cache`, and `aster_forge_config`.
- Background mechanics: `aster_forge_tasks`, `aster_forge_mail`, and `aster_forge_audit`.
- Web and API: `aster_forge_api`, `aster_forge_api_docs_macros`, `aster_forge_middleware`, and `aster_forge_external_auth`.
- Utility and storage foundation: `aster_forge_validation`, `aster_forge_utils`, `aster_forge_crypto`, `aster_forge_file_classification`, and `aster_forge_storage_core`.

Be more careful when integrating high-impact modules because they affect startup, shutdown, error handling, concurrency, test isolation, and data consistency. Prefer the final intended shape; do not retain compatibility facades that have no boundary value.

## Pull Request Evidence

Use the [PR template](.github/PULL_REQUEST_TEMPLATE.md) even when supplying the body from the CLI. Reviewers check the following evidence:

- **Invariant changes** (such as write cancellation, dependency validation or visibility): show the full before/after matrix across operations, outcomes and relevant backends or interleavings. Include unchanged paths. For each applicable cell, name the mutation and the test assertion that failed for that reason; explain any inapplicable cells.
- **Adoption claims:** under "Adoption cost (#691)", list every affected product call site as `repo:path:line` and the adaptation it needs, in addition to the API counts below. For a product with no callers, give the revision and search scope checked. Distinguish that from a product not checked.
- **New mechanisms:** include a design section or link directly to the design in rustdoc. For concurrency-sensitive changes, still put the design in the PR as required by [Designing Mechanisms and Missing Primitives](#designing-mechanisms-and-missing-primitives).

## Documentation Synchronization

Adding or changing a public API normally requires documentation updates. Each crate document should retain the following structure:

- Purpose and ownership boundary.
- Appropriate use cases.
- Cargo features and integration method.
- Minimal integration example.
- New-project or runtime-component integration shape.
- Error boundary.
- Testing requirements.
- Reference projects.

When code and documentation disagree, determine whether the code is wrong or the documentation is stale. Do not update only one side by reflex.

A PR that changes a public API a product implements or names (a hook trait, a generic parameter or lock-stage type in a signature, a required feature) states in its body which [adoption cost](docs/src/content/docs/en/adoption-cost.md) measure it changes and why, and updates the measured product's table once the change reaches that product (#691). A PR that changes a crate's public API also pastes the output of `uv run --locked scripts/ci/public-api-count.py <crate> --base "$(git merge-base origin/master HEAD)"` into its body under "Adoption cost (#691)": the crate's public items, inherent methods and trait items by kind and top-level module, base against head (rustdoc JSON, so it needs a nightly toolchain; CI's report-only `Public API Count` job writes the same table to its summary).

The documentation site is Astro Starlight under `docs/` (content in `docs/src/content/docs/`, Chinese at the root and English under `en/`; pages missing in English fall back to the Chinese page). Run `bun run docs:build` in `docs/` after documentation changes: it validates Markdown links and runs `scripts/check-routes.mjs` (every page and legacy URL resolves, every crate links to docs.rs). The Rust API reference is docs.rs, not this site:

- A new or removed workspace crate must be registered in `docs/src/lib/crates.ts`; the build fails when the list drifts from the Cargo workspace or from the `crates/*.md` guide pages.
- A crate whose public API sits behind features declares what docs.rs builds in `[package.metadata.docs.rs]`: `all-features = true` when the features are compatible, otherwise an explicit list with exactly one choice per mutually exclusive TLS backend and no test-only features. Check a change with `uv run scripts/ci/docs-rs-rustdoc.py <crate>` (what Rust CI runs, `-D warnings`).

## Rust Conventions

- The workspace uses Rust 1.95+ (`rust-version = "1.95.0"` in the root `Cargo.toml`) and edition 2024.
- Prefer declaring dependencies in the root `Cargo.toml` under `[workspace.dependencies]`, then reference workspace dependencies from individual crates as needed.
- Keep all workspace member dependency versions (including internal path + exact release versions) in `[workspace.dependencies]`; members inherit with `workspace = true` and retain their own optional flags and capability features. If any consumer disables defaults, disable them in the workspace declaration; a consumer that intentionally needs defaults must explicitly enable them. Do not let inheritance silently widen TLS/backend or other feature boundaries. Standalone template/fuzz workspaces keep their own dependency roots.
- Name new crates with the `aster_forge_*` prefix.
- Product-neutral string-enum generation belongs in `aster_forge_macros`; protocol variants and execution policy stay in consumers. Read its crate AGENTS.md and docs before editing.
- Public APIs must have explicit boundaries and should avoid exposing implementation details.
- Do not use `unwrap`, `expect`, `panic`, `todo`, or `unimplemented` by default. Most crates deny these Clippy lints in non-test builds.
- `clippy.toml`'s `disallowed-methods` block is managed by `aster-automation` (`contracts/clippy-disallowed-methods.json`), which distributes the same list to products. To add, change or remove an entry (typically alongside a new primitive that replaces a raw SeaORM entry point), change the aster-automation contract in the same change set, with `crate` and `since` naming the crate and its first release that ships the replacement (`aster_forge_db` by default), then run `node ../aster-automation/scripts/clippy-contract.ts sync .` here; never edit the managed block by hand. Forge-local entries (not for products) go in the same array after the `# END` marker, which the sync never touches: the bulk writes that `aster_forge_db::lock::KeyOrdered` replaces (#543), with `allow-invalid` and a canary in `aster_forge_db` (`lock::bulk_write_canary`) whose `#[expect]`s fail clippy when an entry stops resolving. The raw column types the `aster_forge_db_migration::ddl` helpers replace (#713: sea-query's `ColumnDef` type builders and sea-orm-migration's `schema` shorthands) are managed-block entries since aster-automation v0.1.8, gated for products on `aster_forge_db_migration` `0.1.0-beta.1`; their canary is `aster_forge_db_migration`'s `forge::raw_column_canary`. An exemption is an `#[expect]` on the statement (or on a small helper that holds only that write), never on a whole function. Only list entry points whose Forge replacement exists. Forge's own raw uses inside the primitives opt out with `#[expect(clippy::disallowed_methods, reason = "...")]`. The list also disallows reading the system clock (`chrono::Utc::now`, `chrono::Local::now`, `std::time::SystemTime::now`, #273) and reading a time source directly (`aster_forge_utils::time::TimeSource::now`, #404): every reading goes through `aster_forge_db::clock::Clock` (a store gets it from `ForgeReady`; products build one at startup over `SystemClock` and pass it where their `ForgeReady` is made, #445; tests wrap a `ManualClock`), with `now(&held)` after a lock and `now_unlocked(WaitBound)` otherwise; use `std::time::Instant` for elapsed time, and a random UUID, never the time, for a unique name. Only `SystemClock::now` reads the system clock in production. A function that takes a lock takes `&TxnClock` (a `&Clock` derefs to it; #849) and reads after the lock; in a store, the reading after a lock is made by a function without `self` that gets `&self.clock` as `&TxnClock` (#852), and the store keeps `now_unlocked` for readings no lock precedes; only pure functions take a `DateTime`; a trait a product implements receives durations, never a reading (`TaskRunConfig`'s `LeaseTtl`, `RefreshRotationRequest`). `TimeSource::now` is read directly in exactly five documented places, each with `#[expect(clippy::disallowed_methods, reason = "exemption N of #404 ...")]`: `TxnClock::read` (`aster_forge_db::clock`), `aster_forge_auth::time::unix_seconds` (JWT and login backoff), the cache's memory GCRA `acquire` (under its own mutex), the OTLP exporter's last-success diagnostic and the config migration backup's file name (`aster_forge_config::file::write::write_backup`); a test time source that delegates to `ManualClock` is the only other reader. Never add another without the same reasoning: no database lock precedes the reading, and the crate cannot depend on `aster_forge_db` there. A type that reads a `TimeSource` takes it in its one constructor (`LoginBackoff::new`, `GcraLimiter::new`, `JwtSigner::new`, `JwtVerifier::new`): the process's one source, the `Arc` its `Clock` wraps, which a product holding the `Clock` takes with `Clock::time_source()` (#988) instead of keeping a second `Arc` or building its own `SystemClock`. Never add a constructor that builds its own `SystemClock` or a `with_clock` setter next to a defaulting one (#443).
- Use unsafe only when genuinely necessary and include an accurate `SAFETY:` explanation. `aster_forge_alloc` applies stricter unsafe requirements.
- Log only through `aster_forge_logging` (#295): its level macros, `span!` and `Instrument`, with a dependency declared `aster_forge_logging.workspace = true` (no output feature; tests capture with its `test-support` feature and `test_support::CapturedLogs`). No crate but `aster_forge_logging` depends on `tracing`, `tracing-subscriber` or `log`, dev-dependencies included; `uv run scripts/ci/check-logging-deps.py` enforces it, and `clippy.toml`'s Forge-local `disallowed-macros` lists the `tracing` and `log` macros. Field names on `aster_forge_logging::fields::DENIED` (`path`, `url`, `email`, `to`, `value`, `origin`, `panic_message`, `cache_key`, ...) and messages with `{}` do not compile: put values in precisely named fields, never secrets or personal data. `print_stdout`, `print_stderr` and `dbg_macro` are denied; a test, example or bench that must print says why with `#[expect(.., reason)]`.
- Levels follow `aster_forge_logging`'s crate docs (#294): return or log, never both (a returned failure is DEBUG at most; WARN and ERROR are for what Forge swallows); WARN is edge-triggered when the cause can repeat per request, poll, tick or row (first failure WARN, repeats DEBUG, recovery INFO); INFO is O(1) per process or outage and never "nothing happened"; hot paths are TRACE only; a new event starts at DEBUG, and promoting it needs the O(1) or edge-trigger argument. Spans per unit of work are DEBUG or below unless they must frame INFO lines. Field names come from `aster_forge_logging::fields`: durations are `<name>_ms` as `u64` (`aster_forge_utils::numbers::duration_to_u64_millis_saturating`), classifications (`outcome`, `reason`, `decision`, `error_kind`, ...) are static strings from `as_str()`, and a backend host is logged only as `endpoint_host`, credentials stripped. The macros refuse an alias (`kind`, `count`, `user_id`, `target`, ... name the canonical field in the error), a `_secs`/`_seconds` suffix and `?` on a classification, in every crate, with no exemptions.
- Write error types with `thiserror` as "Error types" below defines, and expose classifications that product layers can map. Do not hard-code product-facing text in Forge.
- Test code may be more direct, but it must not hide real boundary problems.
- Production functions and types hold no test-only code (#490): no `#[cfg(test)]` (or `cfg_attr(test, ..)`, `cfg!(test)`) function, method, constant, static, impl, field, variant, `use` or statement outside a test module, and no production code the tests skip (`#[cfg(not(test))]`, `not(all(test, unix))`, `cfg!(not(test))`). A test helper lives in its test module (an `impl` there may add methods to a crate type), and a test module imports by path; a behaviour is proven from outside, or through a value the caller passes in. The only test-only `cfg` target is `#[cfg(test)] mod <name>` at module level (or in a macro's tokens); a test-dependent `cfg_attr` only adds lints; code compiled for production and tests alike (`any(test, feature = "test-support")`) is not test-only. `uv run scripts/ci/check-test-only-code.py` enforces it in Rust CI, judging each `cfg` under every assignment of its other options; its `PENDING` and `ALLOWED` tables only shrink (`ALLOWED` holds the production no-op `pause_point!`). The guard stops mistakes and the usual mock patterns, not deliberate obfuscation: review covers the rest (2026-12-11).
- A `.rs` file is at most 1000 lines, counting the whole file (#303); `uv run scripts/ci/check-file-length.py` enforces it in Rust CI, with no exceptions. A source file under the limit may keep its inline `#[cfg(test)] mod tests`; once the whole file goes over, the tests move to `x/tests.rs` (`#[cfg(test)] mod tests;`, no `mod.rs`). Production code over the limit on its own is split into private submodules by responsibility, and the parent re-exports their items so each public item keeps its one path. An integration test file over the limit keeps its single target and moves groups of tests into submodules in `tests/foo/` (`tests/foo.rs` declares `#[path = "foo/group.rs"] mod group;`, since a test target's root resolves `mod group;` next to itself), with shared fixtures staying in `tests/foo.rs` or the existing support modules.

## Error types

Every Forge error type follows one convention (#307): `Display` is fixed text, the cause is a typed source, and nothing carries rendered text. The tools that enforce it:

- `thiserror` writes error types. `clippy.toml` disallows `anyhow::Error` and `eyre::Report` (Forge-local `disallowed-types`, outside the managed block; the standalone `tools/forge-release` binary, which is headed for aster-automation, has its own `clippy.toml` and may use anyhow), and the workspace denies `clippy::error_impl_error`, so no type is named `Error`.
- Rust CI runs `uv run --locked scripts/ci/check-error-types.py` for R2, R3, R4, R6 and R7. It reads the tree-sitter-rust syntax tree and has known limits (its docstring lists them). Every finding fails with its file and line, so fix the code — the one exception is R7's signed table: a public `#[non_exhaustive]` enum whose name carries no error suffix must appear in the script's `R7_NON_EXHAUSTIVE_ALLOWED` with its reason (#901), an entry that no longer matches a scanned enum fails as stale, and #915 settled every entry's keep-or-drop call (the five remaining entries are final verdicts). Its two narrow allowances are commented in the script: `IDENTIFIER_FIELDS` (`String` fields any `#[error]` may print because code chose them) and `TYPE_IDENTIFIER_FIELDS` (one type's identifier fields, such as the Redis version and eviction policy `GcraStartupError` reports); extend them only for a value that is an identifier, never for text.
- R1, R5 and R8 are enforced by review and the compiler.

Redacted is still internal: a Forge error's `Display` (for `DbError`, the stage, the class and the SQLSTATE or code) is meant for logs, never for users. Products map `DbError`, and every other Forge error, to their own client-facing messages, and a 5xx response carries a generic message.

**R1. `Display` is fixed text.** It is lowercase (proper nouns aside), has no trailing period, and contains only identifiers chosen by code (field labels, table names, config keys, feature names) and bounded numbers. It never contains input values, emails, URLs, credentials, or driver, server or provider text. Why: `Display` reaches logs and, in products, response bodies. Data in it leaks personal data and secrets, and the text changes with the input.

```rust
#[error("{field} is longer than {max_bytes} bytes")] // a code-chosen label and a bound
#[error("invalid email {email}")]                    // wrong: an input value
```

**R2. A wrapped error is a typed `#[source]` or `#[from]`, and `Display` does not interpolate it.** Pure pass-through uses `#[error(transparent)]`, and only over a type that is itself redacting (`DriverError`, `RedisDriverError`, `SmtpFailure` and the like, R4), never over a raw driver error. Why: chain renderers (R6) print every source, so interpolating it prints the cause twice; and a cause flattened to `String` ends the chain.

```rust
#[error("the redis client failed")]
RedisClient(#[from] RedisClientError), // not #[error("redis client failed: {0}")]
```

**R3. No public error type has a variant that carries a message `String`.** A refused input is `Invalid* { field, problem }` with a typed problem enum. A `{ kind, message }` struct uses `&'static str` plus typed fields. Identifier strings that code chose (`key`, `table`) are fine. Why: products branch on structure, never on text (aster-automation's message-classification guard), and a `String` field invites input values and driver text into `Display`.

```rust
#[error("invalid {field}: {problem}")]
InvalidEntry { field: &'static str, problem: AuditLogFieldProblem }, // not InvalidValue(String)
```

**R4. A sensitive inner error is not exposed through `source()`.** Driver and provider errors go into a crate-local newtype. Its `Display` and `Debug` print only the kind, codes and identifiers, and an explicit accessor documented "never log" returns the raw error, as `ValidationError::input()` does, typed `&dyn Error` (`ProviderFailure::raw()`, `XmlSyntaxError::raw()`), never a third-party error type, and no public variant field holds one: such a type would make the library's major upgrade a Forge breaking change. The one exception is `DriverError::driver()` (`&sea_orm::DbErr`), since sea-orm is already part of `aster_forge_db`'s API. The rule covers error types only: `aster_forge_http` is a thin reqwest wrapper, so its request and response types (`reqwest::Request`, `reqwest::Response`, `http::Request`/`Response`) are reqwest's and `http`'s, and `HttpClient::execute` / `HttpRequestBuilder::send` return `reqwest::Error`, on purpose (#389); its own errors (`HttpClientBuildError`, `HttpTransportError`, which converts that `reqwest::Error`) keep reqwest's error private. A newtype whose callers need nothing beyond its kind and codes keeps nothing raw: `SmtpFailure` drops lettre's error, and with it the server's reply text, once it is classified. A third-party reason that is safe to log (no input, no server text) stays reachable only through `source()` behind a Forge type with fixed `Display` (`MailAddressParseError`, `MailMessageBuildError`, `HttpTransportError`), or is mapped to a Forge enum (`UrlParseProblem` for `url`'s `ParseError`), so logged chains keep it while no public variant or field names the library's type. A settings type that holds a secret writes its `Debug` by hand. Such a newtype may be passed through with `#[error(transparent)]` (R2), since its `Display` is already redacted. Startup errors whose operator needs the raw cause to act (`ForgeMigrationsError`, `MigrationLockError`) add an `operator_detail()` returning the one shared `aster_forge_utils::error::OperatorDetail<'_>` (never a crate-local copy), documented for the operator at startup only; request-path errors (`DbError`, `DriverError`) never get one. The guard fails a `.operator_detail()` call outside the startup paths in its `OPERATOR_DETAIL_CALLERS` (the service template's entrypoint, which `main` hands over to, and its migration failure report) and outside an `operator_detail` accessor that composes another error's detail (the template's `AppError::operator_detail`); test code may call it. A product that adopts the rule lists its own startup module. Why: driver errors echo connection URLs, SQL and rejected values, and a derived `Debug` prints them through `{:?}`, panics and `dbg!`.

```rust
/// A database driver failure: only structured signals, never the driver's text.
pub struct DriverError { kind: Option<DatabaseErrorKind>, stage: DriverStage, raw: sea_orm::DbErr }

impl DriverError {
    /// The raw driver error. Never log it: it can contain URLs, SQL and values.
    pub fn driver(&self) -> &sea_orm::DbErr { &self.raw }
}
// Display and Debug: "database operation failed (unique violation)"; source() is None.
```

**R5. Branching uses structured kinds or methods, and each crate has one classifier.** Methods state facts (`is_transient`, `DbError::kind`). Whether a retry is safe is the caller's decision, because only the caller knows whether its operation is idempotent. Why: two classifiers in one crate disagree (`aster_forge_db` retried a lost connection or not depending on the helper, #305). Enforced by review and the message-classification guard.

```rust
if error.is_transient() && write_is_idempotent { /* retry */ } // the caller decides
```

**R6. Errors are logged as `error = &e as &dyn std::error::Error`,** never `%e`, `?e` or `e.to_string()`. Why: `%e` prints only the top `Display`, so under R2 the cause disappears from the log; every `aster_forge_logging` output renders the chain (`error.sources`, #295). A generic error a Forge API logs is therefore bounded `std::error::Error + 'static`. The one error whose text Forge does not control, the product's deliver error in mail's outbox, is logged at debug level with its whole chain, each link escaped as a string literal, because its text may hold personal data and line breaks or ANSI escapes that would forge log records.

```rust
aster_forge_logging::warn!(error = &error as &dyn std::error::Error, "lease renewal failed");
```

**R7. Before 1.0, error and problem enums are not `#[non_exhaustive]`.** A new variant is a breaking change listed in the CHANGELOG. Why: with `#[non_exhaustive]` products need a wildcard arm that silently absorbs a new variant; without it, the compiler makes them update their mappings. The checker's net is every public enum (#901): one whose name carries no error suffix is signed in the script's `R7_NON_EXHAUSTIVE_ALLOWED` with its reason — a table that only shrinks, its entries' keep-or-drop calls settled in #915 — or it drops the attribute.

```rust
#[derive(Debug, thiserror::Error)] // no #[non_exhaustive]
pub enum MailOutboxStoreError { /* ... */ }
```

**R8. Runtime phase errors are `Box<dyn Error + Send + Sync>`,** stored as `Arc` in reports, and `AsterRuntimeError` has no `PartialEq` or `Eq`. Why: phases run product code with heterogeneous error types, and converting them to `String` at every registration point dropped the chain. This box erases types; it does not silence a lint. Enforced by the compiler.

```rust
async fn start(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> // not Result<(), String>
```

## Enforcement Order: Compiler First, Then Clippy

When a rule can be enforced mechanically, enforce it at the strongest layer that can express it. Don't stop at documentation or review:

1. **Compiler.** Types and ownership (make the wrong state unrepresentable: newtypes, private constructors, typestate, `#[must_use]`, sealed traits, exhaustive matches), `cfg` plus `compile_error!`, and `build.rs` checks of features and profiles. Example: `aster_forge_db` refuses to build a release profile with `test-support` enabled.
2. **Clippy** for what the compiler can't express: the shared `disallowed-methods` contract (managed by aster-automation), plus workspace lints set to `deny`. Exceptions only via `#[expect(..., reason = "...")]`.
3. **CI guards** for what needs the whole repository or the dependency graph: aster-automation's repository contract (workflow and Gate drift, message-classification guard, test-only feature guard) and repo scripts.
4. **Documentation and review** only for what no tool can check. Say so explicitly when a rule is documentation-only.

When review finds a bug class twice, add the mechanical check at the highest layer that can catch it in the same change set (or open an issue for it), rather than only fixing the instance.

## Designing Mechanisms and Missing Primitives

The costliest review cycles in Forge came from first designs built on a primitive too weak for the job. Login backoff (#126) emulated an atomic counter with `set_if_absent` twice, and each version had a correctness hole that only review found; adding `increment` to `aster_forge_cache` removed the whole class. Before implementing a mechanism that shares state across tasks, processes or nodes, do the following:

1. **Name the atomic guarantee the design needs** (an atomic counter, compare-and-set, a conditional update, a fenced lease, set-with-TTL-on-create) and check whether the owning crate already provides it on every backend it supports (memory and Redis for `aster_forge_cache`; SQLite, PostgreSQL and MySQL for `aster_forge_db`).
2. **If it is missing, add the primitive to the crate that owns that state**, with contract docs and tests on every backend, instead of emulating it with weaker operations in the consumer. An extra crate bump in the release batch is cheap. An emulation that is subtly wrong is not. Emulate only when a backend genuinely cannot provide the guarantee, and then document the gap and its bound.
3. **Write the design down before coding,** in the PR description for anything concurrency-sensitive:
   - the invariants;
   - the failure model: unknown commit outcome, cancellation or a paused task mid-operation, process crash, a backend error or fallback, clock skew;
   - the interleavings that could break each invariant and what prevents each one;
   - the per-backend guarantees relied on (isolation level, Redis atomicity);
   - the bound on every piece of keyed state. Nothing keyed by user input may grow without an eviction or TTL bound.
4. **If review finds a second flaw in the same design, stop patching.** Re-check step 1: repeated holes usually mean the primitive underneath is wrong, not that one more guard is missing.

Errors that products or retry logic must distinguish get structured variants or kinds. Never classify an error by its message text, in Forge or in a consumer; aster-automation's message-classification guard enforces this.

## Testing and Validation

Common commands:

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all
```

Choose validation according to the change scope:

- Documentation-only changes: verify links, paths, and crate names (`bun run docs:build` in `docs/`).
- Python scripts under `scripts/`: run them with uv (`uv run scripts/<path>.py`, never a bare `python3`), and run `uv run pytest`, `uv run ruff check` and `uv run ruff format --check`; dependencies are locked in `uv.lock` (`.github/CI.md` "Python scripts"). Read Rust and TOML through the parsers there (`scripts/ci/rust_syntax.py`, `tomllib`), never with regular expressions.
- Pure-function helpers: run the relevant crate tests and, when needed, a workspace check.
- Public API or feature changes: compile the relevant crate with its default and target feature sets.
- Task, configuration, cache, database, or external-auth changes: run at least the relevant crate tests and `cargo check --workspace`; use `cargo test --workspace` for higher-risk changes.
- Foundation changes involving runtime components, schemas and stores, tasks, mail, audit, configuration, or cache: run the relevant crate tests and Clippy. If Yggdrasil is integrated, run its corresponding tests through a local patch as well.

A release publishes only after 47 merges a reviewed `automation/forge-release` PR whose `release-plan.json` is anchored to its `base_commit`, and both `Rust CI` and `Forge Release Checks` succeed on that exact merge SHA (`.github/CI.md` "Release automation"). Any later master commit while versions remain unpublished yields a fresh release PR; `Rust Full Validation` (`rust-full.yml`) is a periodic/manual health check tracked in its issue, not a release gate.

High-impact integrations must test at least:

- Success paths.
- Failure paths.
- Error-mapping boundaries.
- Retry, degradation, or cancellation behavior.
- Concurrency, lease, token-fence, or shutdown behavior.

New or changed mechanisms ship with complete tests and edge-case tests in the first version of the PR, not after review asks for them:

- Boundaries on both sides of every threshold: exactly at a deadline, TTL or cap, one step before and one step after, plus zero, maximum and overflow values.
- Every backend the crate supports, with the same scenarios run against each (memory and Redis; SQLite and PostgreSQL locally, MySQL in CI).
- Concurrency asserted exactly: N concurrent operations produce exactly the expected result, with no lost updates or duplicates.
- Deterministic time through injected clocks, and deterministic orderings through `fail_commit` and pause-point interleavings (#134). Don't use sleeps and hope for a race.
- Isolation between keys or tenants, and cleanup: state is removed when expected and stays bounded.
- Each fix of a review finding comes with a regression test shown to fail without the fix.
- List the coverage in the PR description.

## Code Review Fixes

When the user provides review comments from Greptile, CodeRabbit, Gemini, or similar tools:

1. Classify each comment as a real issue or a false positive.
2. Fix real issues first. Do not change correct code merely to satisfy a bot.
3. Run compilation or tests after each batch of fixes.
4. In the final response, state which comments were fixed, which were false positives, and which validation commands were run.

## Working Style

- Read existing patterns before changing code. If the pattern is unclear, keep investigating rather than guessing.
- Prefer `rg` and `rg --files` for searches.
- Keep changes focused and avoid opportunistic refactors.
- Do not revert the user's existing changes.
- Do not edit `target/`, `docs/node_modules/`, `docs/dist/`, `docs/.astro/`, or other generated or dependency directories.
- Do not proactively write long usage documents unless explicitly requested, but keep crate documentation current when public APIs change.

If a feature appears extractable but extracting it would prevent the product repository from expressing its own business boundary, leave it in the product.

If a feature is clearly a shared runtime, component, schema, store, runner, or query mechanism used by multiple products, do not extract only a token helper function. Move the complete shared kernel and leave only explicit business boundaries in product code.
