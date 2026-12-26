---
title: "RFC 0001: Crate layers and domain-owned tables"
---

| Field | Value |
| --- | --- |
| Number | RFC 0001 |
| Status | Accepted (2026-12-03) |
| Date | 2026-12-03 |
| Tracking issue | [#178](https://github.com/AsterCommunity/AsterForge/issues/178) |
| Related | #110, #165, #170, #172, #174, #175, #177, #180–#184 |
| Revision | 2026-12-03: boundary audit findings adopted (#180–#183); startup API settled (`ForgeReady`); connection ownership settled (formerly #172 D2); domain names are reverse-DNS (#184); L0 gains a same-layer column; `db → metrics` resolved by #187; TLS backend selection settled (open question 1); phase 1 complete (#185, #186); open question 4 resolved (#197, after #172); phase 3 moves `mail` first, a Cargo constraint; #181 follows the mechanical mail move; entry and store naming rules; typed domain errors in stores; `metrics → cache` same-layer edge registered (#205); open question 2 resolved: the auth tables go to `auth` and `external_auth`, with no L3 crate owning tables, and the same-layer edge `external_auth → auth` registered; a crate may own several domains (auth's MFA, #142); middleware depends on `cache` (#209); 2026-12-04: which migration entry each kind of schema change uses (`AddForgeColumns`, #207; release snapshots, #169); new L0 `aster_forge_redis`, the only place that selects Redis TLS; the TLS rule extended to Redis, HTTP and SMTP: rustls by default, native-tls only by explicit choice, and with both backends compiled db and redis fail to compile while http and mail require an explicit choice at construction (#166); 2026-12-05: status after phase 3: every Forge table lives in its owning crate (#216, #222, #243, #251), every `_in` method takes `InTransaction` (#255), and no layer exceptions are left; the fence check's placement and `current_holder` move to #280; phase 4 auth tables merged (#226, #259, #260); current dependencies and table ownership updated to master; connection ownership settled: a read replica is a separate store instance, with no explicit-connection read variants; layout rule for crates with several domains; the background table is labelled as the state at acceptance; 2026-12-06: `aster_forge_logging` moves to L0 as the logging facade, and `config → logging` (feature `logging`) replaces `logging → config` (#295); the L0 same-layer edges to `logging` are planned and registered with their dependencies (#295 L2); #295 L2: every Forge crate logs through `logging`, the edges `utils`, `alloc`, `db` and `db_migration → logging` are registered, and `config` depends on `logging` unconditionally (its `logging` feature is removed); 2026-12-08: hashing, MAC and constant-time primitives are used only through `aster_forge_crypto`, see [Amendment: hashing and MAC primitives only through aster_forge_crypto](#amendment-2026-12-08-hashing-and-mac-primitives-only-through-aster_forge_crypto) (#440); `ForgeReady` carries the process's `Clock`, a required argument where it is made (#445); 2026-12-09: the name key (#474) registers two L0 same-layer edges, `validation → crypto` and `db_migration → validation`, both behind feature `name-key`; 2026-12-10: the account flows (#230) register two L2 same-layer edges, `auth → mail` and `auth → audit`, both behind feature `flows`; one `ForgeStore::connect(&ready, config)`, `connect_with` removed (#611); 2026-12-10: the external sign-in kernel and its tables move into `aster_forge_auth` (feature `external`, #230); `aster_forge_external_auth` becomes the L1 provider-driver crate, the `external_auth → auth` edge is gone and `auth → external_auth` points down; 2026-12-22: the layer table no longer duplicates table names, so each crate page and the `crates/<crate>/schema/` snapshots are the authoritative table list; the auth `accounts` domain and `aster_forge_tasks`' task queue and event tables are recorded (#498, #683, #695); the `metrics → tasks` same-layer edge is registered (#695, #760); the `tokens`, `credentials`, `verification` and `flows` auth features were merged into `accounts` (#692), and the `auth → mail` and `auth → audit` edges sit under `accounts`; `aster_forge_db` no longer has pagination (#919) |

## Summary

1. **Layers.** Every crate belongs to one of L0–L3. Dependencies point only to lower layers. Same-layer dependencies must be listed one by one. Optional dependencies count; dev-dependencies don't. CI enforces this from `cargo metadata`.
2. **Domain-owned tables.** `aster_forge_db` and `aster_forge_db_migration` provide mechanisms only and know no tables. Each Forge table lives in the crate that owns it, together with its entity, store/facade, migration entries, legacy importer and container tests. Explicit `store` and `migrations` features turn these on. At startup, products pass the domains' migration entries explicitly. The history stays in #170's separate `aster_forge_migrations` table.

## Amendment (2026-12-08): hashing and MAC primitives only through aster_forge_crypto

**Hashing, MAC and constant-time primitives are used only through `aster_forge_crypto`** (#440). Only `aster_forge_crypto` depends on the crates that implement them; every other Forge crate calls crypto's API.

- **Why.** crypto is the L0 crate for hashing and MACs, but four crates bypassed it with their own `sha2`, `sha1` and `hmac` dependencies and hand-rolled the same primitives:

  | Duplicate | Sites | Now |
  | --- | --- | --- |
  | Length-framed SHA-256 (a version tag, then each field as its `u64` big-endian length and its bytes) | `aster_forge_audit` and `aster_forge_mail` request digests (`write_str`, word for word the same), mail's `MailMessage::message_id` (the same framing inline) | `Sha256Hasher` (`update`, `update_framed`) |
  | HMAC-SHA-256 under a key derived from the master key (HKDF label, key zero-padded to the block, zeroized, infallible) | auth's `CodeHashKey` and `CooldownKey`; crypto's `hmac_sha256_hex` returned `Result` and took one slice, so auth wrote its own | `HmacSha256Key` (`derive(master, label)`, `new(secret)`, `mac_hex(parts)`) |
  | Hand-written hex | mail's `HEX` table, next to `bytes_to_hex` | `Sha256Hasher::finalize_hex` |
  | Direct `Sha256::digest` | auth's `LinkSecret::hash`, external_auth's PKCE S256 challenge | `sha256_hex`, `Sha256Hasher` |
  | Direct HMAC-SHA-1 and a `digest` trait import | auth's TOTP codes (`hmac` + `sha1`), recovery-code hash (imported `sha1::Digest` only to call `new_sha256()`'s methods) | `hmac_sign(HmacAlgorithm::Sha1, ..)`, `Sha256Hasher` |

  `new_sha256()` returned `sha2::Sha256`, so a caller needed the `digest` traits, that is a hash crate of its own. Nothing stopped the next crate from doing the same.
- **crypto's API.** Only what the call sites needed: `Sha256Hasher` (feature `sha256`); `HmacSha256Key` (feature `hmac`, with `derive` also under `master-key`); `HmacAlgorithm::Sha1`, for TOTP and HOTP only. They replace `new_sha256`, `sha256_digest_to_hex` and `hmac_sha256_hex`, which are removed: one API per job, and no crypto type that needs a hash crate to use. PKCE needed nothing new.
- **Stored forms unchanged.** Request digests, code, cooldown, link and recovery-code hashes, TOTP codes, `Message-ID` and PKCE challenges are byte for byte the same. Each has a test pinned to a fixed value computed outside Rust; the ones that lacked such a pin got it on the code before the change.
- **Enforcement.** `scripts/ci/check-crate-layers.py` fails when a crate other than `aster_forge_crypto` depends on a crate in its `PRIMITIVE_CRATES` list (`sha1`, `sha2`, `sha3`, `md-5`, `md5`, `md4`, `blake2`, `blake3`, `ripemd`, `digest`, `hmac`, `hkdf`, `pbkdf2`, `argon2`, `scrypt`, `bcrypt`, `subtle`, `constant_time_eq`), **whatever the dependency kind, dev-dependencies included**: a test computes expected values through crypto's API or pins them as literals. Missing functionality is added to crypto, not depended on directly.
- **One documented exception: `aster_forge_utils → md-5`.** `gravatar_hash` names an avatar by the MD5 of the normalized email because Gravatar's URL scheme says so: a protocol identifier, not a security hash, and the URL must not change. MD5 stays out of crypto so that nothing reaches for it there as if it were a security primitive, and utils (L0) needs no same-layer edge to crypto for it. The guard's `PRIMITIVE_EXCEPTIONS` allows exactly this edge and fails if it goes stale.
- **What this adds to the body.** Rule 4's check gains this rule (dev-dependencies count here, unlike for layers). In the layer table, crypto's role now names HMAC and constant-time comparison and that it alone depends on their implementations; `audit` gains `crypto?` (feature `store`) and `mail` gains `crypto`.

## Amendment (2026-12-08): foreign keys to a required domain

**A migration set may declare that it requires another domain, and its entries may then have foreign keys to that domain's tables** (#230). This replaces "no cross-domain dependencies" in "Domain-owned tables".

- **Why.** Forge is getting an account table. Rows that belong to an account (second factors, external identities) are in other domains, and without a foreign key nothing but code review keeps them from naming an account that does not exist.
- **Declared.** `ForgeMigrationSet::requires(domain)`. A product that extends the set without the required domain is refused at startup, before any database access, with an error that names both. Domains that require each other in a circle are refused the same way.
- **Order.** Sets still run in domain order whatever the order of `extend` calls. Only a required domain moves, to right before the first set that needs it; several run by name. Entries that already ran are never run again or reordered: after a requirement is added, an existing deployment runs only the entries its history lacks.
- **Always `ON DELETE RESTRICT`.** Keys are built with `ForgeForeignKey`, which has no other action: one domain's delete never silently removes another domain's rows. The domain that owns them deletes them through its store.
- **In `CREATE TABLE` only.** Keys are declared on the entry that creates the table (`CreateForgeTable::foreign_keys`), as indexes are. SQLite adds a key to an existing column only by rebuilding the table, which is not an expand step, so a released table gets no new key.
- **What a key freezes.** Once released, the parent column and its unique key do not change. The referencing column has an index, because deleting a parent looks its rows up.
- **Products: published keys only.** A domain can publish a key that products' tables may reference. The first and only one is the account table's `id`, so a product's profile row cannot outlive or precede its account. The product's foreign key is `ON DELETE RESTRICT`. It can rely on the table, because the product's migrations run after Forge's, and Forge never changes or drops a published key. Everything else about Forge-owned tables stays closed to products: no other references, no DDL, no writes.
- **Unchanged.** Foreign keys are the only cross-domain DDL.
- **Checked.** Declared keys are part of `assert_schema_equals_entities` (`EntityTable::foreign_key`) and of the schema snapshots. The snapshot check also fails for a key to a domain the set does not require, whatever the two domains are called.

## Background: the problem is the crate boundaries

The structural problems we keep running into trace back to one cause: **a domain is split across three crates, and the low-level crate depends on domain crates.**

Audit as an example:

| Part | At acceptance |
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

"Current dependencies" lists internal normal dependencies only (`?` marks optional ones); dev-dependencies are omitted. The "Owns table" column only marks which crates own tables and links to each crate page; the exact table names and counts live on the crate page and in the `crates/<crate>/schema/` snapshots, so this RFC does not duplicate them.

### L0 primitives

| Crate | Role | Current dependencies | Target | Listed same-layer deps |
| --- | --- | --- | --- | --- |
| `aster_forge_utils` | Small shared helpers | `logging` | logs only through `logging` (#295) | `logging` |
| `aster_forge_api` | API response and pagination types | — | unchanged | — |
| `aster_forge_api_docs_macros` | OpenAPI attribute macros | — | unchanged | — |
| `aster_forge_macros` | String enum macros (open and closed sets) | — | unchanged | — |
| `aster_forge_alloc` | Allocator statistics | `logging?` | logs only through `logging`, with feature `jemalloc-stats` (#295) | `logging` |
| `aster_forge_crypto` | Password hashing, digests, HMAC, constant-time comparison, secret envelopes; the only crate that depends on hash, MAC and constant-time implementations (amendment of 2026-12-08) | — | unchanged | — |
| `aster_forge_validation` | Input validation and normalization; the case- and form-insensitive name key (feature `name-key`, #474) | `crypto?` | hashes the name key through `crypto` (amendment of 2026-12-08) | `crypto` |
| `aster_forge_http` | Outbound HTTP client mechanics; chooses its own TLS backend at compile time (RFC 0003) | `tls` | unchanged | `tls` |
| `aster_forge_xml` | Bounded XML parsing | `utils` | unchanged | `utils` |
| `aster_forge_process` | Bounded child processes | — | unchanged | — |
| `aster_forge_panic` | Panic reporting | — | unchanged | — |
| `aster_forge_storage_core` | Driver-independent storage helpers | — | unchanged | — |
| `aster_forge_file_classification` | Extensions and file categories | — | unchanged | — |
| `aster_forge_cloud_files_core` | Portable cloud-files core | — | unchanged | — |
| `aster_forge_db` | Connections, retry, search, sorting, transaction primitives, row locks, the `ForgeStore` mechanism and `ForgeReady`, pause points | `api`, `logging`, `tls`, `utils` | depends only on `api`, `logging`, `tls`, `utils`; **owns no tables**; the DB-handle runtime component moves to `runtime` (#180); chooses its own TLS backend at compile time (RFC 0003) | `api`, `logging`, `tls`, `utils` |
| `aster_forge_db_migration` | Migration runner, separate history table, migration lock, DDL helpers, import mechanics; the name key fill (feature `name-key`, #474) | `db`, `logging`, `utils`, `validation?` | depends only on `db`, `logging`, `utils` and `validation`; **no tables or per-table features** | `db`, `logging`, `utils`, `validation` |
| `aster_forge_tls` | The product-wide rustls crypto provider (`aws-lc-rs`) and the shared `TlsNotCompiled` error (RFC 0003) | — | no internal dependencies | — |
| `aster_forge_redis` | Redis client construction: URL and credentials, connection management, timeouts; **the only place that selects Redis TLS** (#166 follow-up) | `tls`, `utils` | depends only on `tls`, `utils`; `cache`, `events` and `config` connect to Redis through it and select no TLS themselves; chooses its TLS backend at compile time (RFC 0003) | `tls`, `utils` |
| `aster_forge_logging` | The logging facade: the event and span macros, `Span`, `Sensitive` and the shared field names; `LoggingConfig` and its validation; the outputs a product selects once by feature (#295) | — | depends on no Forge crate; every Forge crate logs through it and none depends on `tracing` or `log` directly (#295 L2) | — |

Registered L0 same-layer edges to `logging` (#295 L2), one for each L0 crate that logs: `utils → logging`, `alloc → logging` (feature `jemalloc-stats`), `db → logging` and `db_migration → logging`. Each is in the table above and in the crate's `same-layer-deps`. The L0 crates that do not log (`api`, `tls`, `redis`, `http` and the others) have no edge; one that starts logging adds its edge with the dependency. Nothing points back: `logging` depends on no Forge crate, so there is no cycle.

### L1 infrastructure

| Crate | Role | Current dependencies | Owns table | Listed same-layer deps |
| --- | --- | --- | --- | --- |
| `aster_forge_events` | Transient event transport | `logging`, `redis?`, `utils` | — | — |
| `aster_forge_config_macros` | Config section validation derives. The expanded code uses `aster_forge_config`, so it belongs to L1 | — | — | — |
| `aster_forge_config` | Runtime configuration mechanics | `api?`, `config_macros`, `db?`, `db_migration?`, `events`, `logging`, `redis?`, `utils` | see [`aster_forge_config`](/crates/aster_forge_config/) | `config_macros`, `events` |
| `aster_forge_runtime` | Process/runtime primitives, components, leases | `db?`, `db_migration?`, `logging`, `utils` | see [`aster_forge_runtime`](/crates/aster_forge_runtime/) | — |
| `aster_forge_tasks` | Background task mechanics | `config?`, `db?`, `db_migration?`, `logging`, `runtime?`, `utils` | see [`aster_forge_tasks`](/crates/aster_forge_tasks/) | `config`, `runtime` |
| `aster_forge_cache` | Cache abstractions and backends | `config`, `logging`, `redis?`, `runtime?` | — | `config`, `runtime` |
| `aster_forge_metrics` | Metrics recorders and registration; `DbClientMetrics` (feature `db`); cache degradation metrics (feature `cache`, #205) | `alloc?`, `cache?`, `config`, `crypto?`, `db?`, `http?`, `logging`, `runtime?`, `tls`, `utils` | — | `cache` (#205), `config`, `runtime`, `tasks` (#695) |
| `aster_forge_observability` | HTTP observability endpoints | `metrics?` | — | `metrics` |
| `aster_forge_cloud_files_linux` / `_windows` / `_macos_bridge` | Cloud-files platform adapters of the core, with no domain semantics | `cloud_files_core` | — | — |
| `aster_forge_external_auth` | External auth provider drivers: OIDC and OAuth2 protocol, the claims → profile mapping and its evidence (#230: protocol only) | `crypto?`, `http?`, `logging`, `tls`, `utils`, `validation?` | — | — |
| `aster_forge_captcha` | Captcha provider drivers: the image renderer and Turnstile verification (#1007: protocol only; the kernel is `aster_forge_auth`'s `captcha` feature) | `config`, `http?`, `logging`, `macros`, `tls?`, `utils` | — | `config` |

### L2 domains

| Crate | Role | Current dependencies | Owns table |
| --- | --- | --- | --- |
| `aster_forge_audit` | Audit writing and export | `api?`, `crypto?`, `db?`, `db_migration?`, `runtime`, `utils?` | see [`aster_forge_audit`](/crates/aster_forge_audit/) |
| `aster_forge_mail` | Mail sending, outbox dispatch | `crypto`, `db?`, `db_migration?`, `logging`, `runtime?`, `tasks?`, `tls`, `utils`, `validation` | see [`aster_forge_mail`](/crates/aster_forge_mail/) |
| `aster_forge_auth` | Sessions, JWT, passwords, login backoff, MFA; the contact-verification and account-recovery flow kernel (#153); the external sign-in kernel (#148, #230, feature `external`); the account kernel and flows (feature `accounts`, #692); the captcha kernel (feature `captcha`, #1007) | `audit?` (same layer), `cache?`, `captcha?`, `crypto?`, `db?`, `db_migration?`, `external_auth?`, `logging?`, `mail?` (same layer), `validation?` | see [`aster_forge_auth`](/crates/aster_forge_auth/); domains: `com.astercosm.forge.auth.accounts`, `com.astercosm.forge.auth`, `com.astercosm.forge.auth.mfa`, `com.astercosm.forge.external_auth` |
| `aster_forge_webdav` | WebDAV protocol engine | `utils`, `xml` | — |

Registered L2 same-layer edges: `auth → mail` and `auth → audit` (feature `accounts`, `store` only, #230; `flows` was merged into `accounts` in #692): the account flows write the outbox row and the audit row with their `create_in` in the delivery transaction. Neither `mail` nor `audit` depends on an auth crate, so there is no cycle. Through `mail`, `auth` gets the `aster_forge_tls` crate but never selects a TLS backend (RFC 0003).

These two edges are a **deliberate exception** (47, 2026-12-09), not a precedent:

- `flows` composes auth, mail and audit inside one transaction, under auth's private lock-order witness (the `AuthTxn` stages). An L3 crate couldn't hold that witness without auth exposing it.
- The hooks are synchronous value builders: auth asks the product for a mail or an audit value and writes it through `mail`'s or `audit`'s `create_in`. Neither crate calls back into auth, so the edges stay one-way and acyclic.

**Follow-up rule:** the next time another L2 crate wants a same-layer edge to `mail` or `audit`, re-evaluate splitting the account flows into an L3 crate first, instead of adding more L2 edges.

### L3 compositions

| Crate | Role | Current dependencies |
| --- | --- | --- |
| `aster_forge_middleware` | HTTP middleware and Actix/Axum adapters | `auth?`, `cache` (no backend, only `GcraLimitConfig`, #209), `logging`, `metrics?`, `utils` |
| ~~Account-flow kernel (planned)~~ | No separate crate (open question 2): the flow kernels live in the L2 crates that own the tables, contact verification and account recovery in `auth` (#153), external sign-in in `auth` too (#148; moved from `external_auth` in #230, feature `external`) | — |

### Test support

| Crate | Role | Current dependencies |
| --- | --- | --- |
| `aster_forge_test` | Test containers and fixtures, dev-dependency only | `http?`, `utils` |

## Current violations and fixes

| Violation | Fix |
| --- | --- |
| ~~`db` (L0) depends on `mail?`, `tasks?`, `config?`, and the `runtime-lease` part of `runtime?` (L1/L2)~~ **Resolved (#216, #222, #243, #172)** | These exist only for the table stores in `db`. They are removed when the tables move to their owning crates. How it was done: each table moved with its store into the owning crate; the config move removed the last edge, `db → config`, so `db` depends only on the L0 crates `api`, `tls` and `utils`. |
| ~~`db` (L0) depends on `runtime` (L1) through the `runtime-component` feature, and the umbrella feature `all` pulls in L1/L2 crates~~ **Resolved (#180)** | `runtime-component` is a DB-handle lifecycle adapter, not a table store, so it survives the table moves. It moves into `aster_forge_runtime` behind a feature that depends on `db`, and `all` stops pulling in higher layers (#180). How it was done: `aster_forge_runtime`'s `db` feature holds the database component and health check with their names unchanged; `aster_forge_db` drops `runtime-component` and `all`. |
| ~~`db` (L0) depends on `metrics` (L1)~~ **Resolved (#187)** | Invert it. The query-metrics trait and `DbQueryKind` move into `db`, and `metrics` implements them behind a `db` feature, or products wire them at startup. `metrics → db` is L1 → L0, the right direction. How #187 did it: db defines `DbMetricsRecorder` itself; `metrics` provides `DbClientMetrics::new(&provider)` behind feature `db`; the supertrait is removed; opening a database becomes `cfg.opener().metrics(..).open()` (`Database::connect(&cfg)` before #611). |
| ~~`db_migration` knows every Forge table~~ **Resolved (#172)** | Migration entries move to the owning crates. `db_migration` keeps the runner, history table, lock, DDL helpers and import mechanics. How it was done: every table's entries, schema names and legacy builders moved with the table; `db_migration` has no table features and no per-table set functions. |
| ~~`audit` (L2) depends on `mail` (L2), unlisted~~ **Resolved (#202)** | It only uses the component name `MAIL_OUTBOX_COMPONENT` to declare shutdown order. Products pass component dependencies explicitly instead, and the dependency goes away: every audit constructor takes `shutdown_dependencies`. |

As far as dependency direction goes, all other current dependencies already follow the rules. The same-layer dependencies listed in the L1 table are ordinary dependencies between mechanisms and stay.

### Other boundary violations

The boundary audit also found violations that don't involve dependency direction but break the boundaries all the same. Each is tracked separately:

| Issue | Problem | Rule broken |
| --- | --- | --- |
| #181 | mail's `MailTemplateCode` is a closed enum of 8 account flows, and the outbox table's column type is that enum | Product semantics in Forge. The fix is a product-supplied, validated newtype, done in `aster_forge_mail` after the mechanical mail table move. |
| #182 | `file_classification` (L0) gates its sea-orm derive on a TLS-selecting feature | Products pick the TLS backend once through `db` (open question 1). |
| #183 | utils holds Drive-specific upload path layouts and task temp-dir layouts; tasks and mail have pure forwarders; config normalizes Gravatar settings | Product or domain semantics in L0; no forwarders. |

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
- **Crates with several domains.** Each domain gets its own module with the same layout, `src/<domain>/store/` and `src/<domain>/migrations/`, as `aster_forge_auth` does with `src/mfa/` and `src/verification/`. A part that shares another domain's migration set may nest under that domain: `src/verification/cooldown/` holds the cooldown store, which uses `verification`'s `DOMAIN`, and its table is declared in `verification`'s migration set.

### Explicit migration entry point

Same shape as before: the product extends the Forge migrations, now one domain at a time.

```rust
// The domain list is written once.
let forge = ForgeMigrations::new()
    .extend(aster_forge_runtime::migrations())
    .extend(aster_forge_audit::migrations())
    .extend(aster_forge_mail::migrations());

// Migration and verification in one step; ForgeReady only when verification passes.
let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;

// Stores are built only from `ready`, with an in-memory check and no database query.
// The audit store's config is the product's `DbHandles` (from `DbWriter::attach_reader`).
let audit = AuditLogStore::connect(&ready, db_handles.clone())?;
let mail = MailOutboxStore::connect(&ready, RuntimeId::generate())?;
```

`run_product_migrations` runs, in order:

1. Take the cross-process migration lock.
2. Inspect the `aster_forge_migrations` history. An empty database runs everything. An existing history runs only pending entries. Entries this build doesn't know fail with `UnknownHistory` before anything changes.
3. Run the extended Forge entries.
4. Run the product's own `Migrator`.
5. Verify the Forge history.
6. For every extended domain, verify that every table and column it declares exists, and report all gaps in one error.
7. Release the lock and return `ForgeReady`.

It never repairs tables, never creates or alters tables outside migration entries, and never touches the product's own tables or data. Each step logs through `aster_forge_logging`, and every error names the step that failed.

- **The semantics of #170 stay.** Forge entries go into the separate `aster_forge_migrations` history and run before the product's migrations, under the migration lock, followed by verification. `extend` only collects entries. It does **not** append them to the product's own `seaql_migrations` list. #170 replaced that pre-#170 "append at the end of the product list" design: it collided with tables products had already shipped, and its order on fresh installs was wrong.
- **Entry names carry a domain prefix.** Domain names are reverse-DNS, typed as `aster_forge_utils`'s `ReverseDns` (#184). Forge's own domains live under `com.astercosm.forge.<domain>`, giving entry names such as `com.astercosm.forge.audit/m20261204_000001_audit_logs`. The name is written only to the `version` column of `aster_forge_migrations`. Reverse-DNS keeps the names stable if the product strategy changes later, for example if other crates are allowed to contribute entries.
- **Cross-domain dependencies are declared.** An entry references another domain's table only by a foreign key, and only when its set requires that domain (2026-12-08 amendment). The order of `extend` calls across domains doesn't matter. Extending the same domain twice is an error.
- **Fail fast.** A history that holds entries this build doesn't know (for example after dropping a domain) stops startup with #170's `UnknownHistory`.
- **`ForgeReady` has one constructor:** the verification function in `aster_forge_db::schema`, which returns it only after checking the database and finding no gaps. It holds **the connection that was verified** and **the list of verified tables**. Stores take their default connection from it, so a store always runs on the connection that was checked: no verifying database A and then using database B.
- **`S::connect(&ready, config)` is synchronous and doesn't query the database.** It checks that every table and column of `S::tables()` is in `ready`'s list. If not, it fails at startup with an error that names the store, domain, table and columns and says which domain's migrations to extend, e.g. `store AuditLogStore (domain \`com.astercosm.forge.audit\`) requires table aster_forge_audit_logs, which was not verified — extend \`com.astercosm.forge.audit\`'s migrations`. Domain crates provide only `const DOMAIN: ReverseDns`, `type Config`, `tables()` and `assemble()`; the `ForgeStore` trait implements `connect` once for all of them. `config` is the store's `type Config`: `()` for a store without configuration, or the inputs it requires (for example a verification-token store's `CodeHashKey`, or system config's registry). Required inputs belong to construction so that a store never exists half-configured. A domain crate defines its domain constant once (`ReverseDns::new` checks the format at compile time), and both its store and its migration set refer to it, so the two can't drift.
- **Connection ownership (formerly #172 D2).** A store keeps the connection from `ForgeReady` as its default connection. Writes that must commit in the same transaction as product data have `_in` variants taking `txn: &impl aster_forge_db::transaction::InTransaction` (sealed: only a transaction itself and a `TransactionRef` that lends it for statements; a pool does not compile). With read/write splitting (e.g. read replicas), the reader gets **a separate store instance**: the product obtains a `ForgeReady` for the reader connection (for example `SchemaPreflight` over `DbHandles::reader()`) and connects a second store from it, which reads through the reader. Stores offer no per-method variants taking an explicit connection, so each need has one API: the default connection, or `_in` for a transaction.
- **Runtime-only consumers** (without the `migrations` feature) get a `ForgeReady` from `SchemaPreflight::new(&db, clock.clone()).require::<S>()…run().await?`, which calls the same verification function. Requiring the same store twice is an error.
- **No tuple-arity macros.** Every API that collects several things uses chained calls whose builder holds plain data, like `aster_forge_runtime`'s `register_bundle`.
- A domain crate's `migrations` feature depends on its `store` feature, because the migration set carries the domain's table specs.
- **A crate may own several domains.** Each domain has its own `DOMAIN` constant and `migrations()` set, for example `aster_forge_auth`'s `com.astercosm.forge.auth.accounts`, `com.astercosm.forge.auth`, `com.astercosm.forge.auth.mfa` and `com.astercosm.forge.external_auth`. Domain crates usually use the two crate-level features `store` and `migrations`; `aster_forge_auth` is the exception: its features follow the combinations products actually choose (`password`, `accounts`, `mfa`, `external`, `invitations`, `migrations`, #692), it has no separate `store`, and `accounts` controls both the account kernel's API and its migration sets. An optional domain is gated by a capability feature (such as `mfa`) that controls both its API and its migration set. Products extend only the domains they use, a domain that isn't extended creates no tables, and a store whose domain wasn't extended fails at `connect` on startup.
- **Entry and store names.** An entry name's local part is `m<date>_<seq>_<table>`; the sequence counts from `000001` within each domain, independently of other domains. A store is named `<Name>Store` by default (`AuditLogStore`, `MailOutboxStore`). If the same crate already has a backend-neutral trait of that name (`aster_forge_tasks::ScheduledTaskStore`, `aster_forge_runtime::RuntimeLeaseStore`), the database implementation is `<Name>DbStore`, "the database implementation of that contract", and the trait keeps its name.
- **Which entry a schema change uses.**

  | Case | Entry | Notes |
  | --- | --- | --- |
  | A new domain or table (any time) | `CreateForgeTable` | append an entry to the domain's set |
  | Before the release, a table not yet shipped | edit its `CreateForgeTable` entry | no compatibility before the release |
  | After the release, add columns or indexes to a table | `AddForgeColumns` (#207), appended as `m<date>_<seq>_<what>` | expand-only: a column is nullable or has a constant default, and an index is non-unique. Unique keys, primary keys, drops, renames and type changes can't be written, so old binaries keep reading and writing during a rolling deploy |
  | After the release, drop or rename a column, or tighten a constraint | no entry type yet | expand/contract over two releases; a contract entry is designed when first needed |

  Shipped entries never change. The release snapshots (#169) record each backend's schema and mark entries released; a schema change with an unchanged list of released entries fails CI. A domain's set therefore grows like this:

  ```rust
  ForgeMigrationSet::new(DOMAIN, MailOutboxStore::tables())
      .entry(m20261204_000001_mail_outbox::ENTRY)        // CreateForgeTable, first release
      .entry(m20270115_000002_origin_correlation::ENTRY) // AddForgeColumns, appended later
  ```
- **Typed domain errors.** A store's input validation returns the domain's typed error (for example `ScheduledTaskStoreError::InvalidEntry { field, problem }`), never a text-only `DbError::non_retryable(String)`. Database errors get their own variant, whose `Display` doesn't carry driver text.

### Table ownership

Each `aster_forge_*` table's current owner and name live on its crate page and in the `crates/<crate>/schema/` snapshots. With every move complete: `aster_forge_runtime` (L1) owns the runtime lease table; `aster_forge_tasks` (L1) owns the scheduled-task, task-queue and task-event tables (#695); `aster_forge_config` (L1) owns the system config table; `aster_forge_mail` (L2) owns the mail outbox table; `aster_forge_audit` (L2) owns the audit log table; `aster_forge_auth` (L2) owns the tables of the `accounts`, `com.astercosm.forge.auth` (verification tokens and cooldowns), MFA and `external_auth` domains (the external_auth tables moved in #230, the accounts tables landed from #498, and the invitations table is #683).

## Phases

**Window:** The migration entries since #170 are unreleased (release PR #168 is still open). Renaming and moving them now needs no compatibility work. All phases ship before the next Forge release.

0. ✅ **This RFC and the layer table are agreed** (#178).
1. **Mechanisms, no table moves.**
   - ✅ Layer metadata on every crate, plus `check-crate-layers.py`. Current violations are `TODO(RFC-0001)` exceptions that later phases delete (#179).
   - ✅ `ReverseDns` (#184).
   - ✅ `db` stops depending on `metrics` (inversion), with one opening API (#187).
   - ✅ The `ForgeStore` mechanism and `ForgeReady` (#185).
   - ✅ `db_migration` takes explicit, domain-prefixed entry sets, and `run_product_migrations` returns `ForgeReady` (#186).
2. ✅ **Pilot: audit** (#202). Its table, store, entries, importer and tests move into `aster_forge_audit`, and `audit → mail` becomes an explicit input. It sets the layout the other domains copy: the features are named `store` and `migrations` (which depends on `store`); one `pub const DOMAIN` shared by the store and the migration set; `pub fn migrations()` declares its tables with `ForgeMigrationSet::new(DOMAIN, Store::tables())`; create entries use `db_migration`'s `CreateForgeTable` and the frozen `ddl` helpers, with sequence numbers counting from `000001` within the domain; the legacy import uses `LegacyImport::new(..)`; the schema-equals-entity check uses `test_support` from `db_migration`'s `test-support` feature.
3. ✅ **Remaining domains:** `mail`, `tasks`, `runtime` (with #180), and `config` (folding in #172), each a mechanical move; #181 follows the mail move. **`mail` must go first, as a Cargo constraint:** once `runtime` or `tasks` owns its table it depends on `db`, and while `db → mail → runtime/tasks` exists that closes a cycle (Cargo counts optional dependencies), so `db → mail` has to be gone first. Per-table features and the related dependencies are removed from `db` and `db_migration`, and the exceptions are deleted. #182 and #183 can land independently at any point.
   - ✅ `mail` owns its outbox table (#216); #181 is done.
   - ✅ `tasks` owns its scheduled task table (#222).
   - ✅ `runtime` owns its lease table and the database component (#243, #180).
   - ✅ `config` owns the system config table (#251, #172).
   - ✅ Every `_in` method takes `&impl InTransaction`, and SQLite write transactions begin `IMMEDIATE` (#255).
   - ✅ No layer exceptions are left: `EXCEPTIONS = {}` in `scripts/ci/check-crate-layers.py`.
   - Moved out of phase 3: where the lease fence check lives (#172 D10b) and `current_holder` are tracked in #280; the fence check becomes a store method, `check_fence_in`.
   - #182 and #183 are done.
4. **Auth redo** from P6 on writes its tables directly in their owning crates. The container tests of #177 land in their domain crates.
   - ✅ `aster_forge_auth`: TOTP factors and recovery codes (#226), verification tokens (#259), verification cooldowns (#260).
   - ✅ `aster_forge_external_auth`: identities, login flows and pending flows (#258).
   - #177 is in progress.

Each phase is one or a few independently reviewable PRs. Table moves are mechanical (no behaviour change) to keep them reviewable.

## Relation to work in flight

- **#165 (mail/audit)** is closed and split by issue. #163 and #100 come as separate PRs after the RFC. #158, #149 and #143 are written directly in the domain crates once the mail/audit tables have moved. The `ForgeStore` mechanism was split out into phase 1.
- **#175 / #171 / #177.** #175 is closed. After the RFC, #171 is redone with its coverage-by-construction design, and the container tests land in their domain crates. #177 is resolved in phases 3–4, after which `create_table_from_entity` for Forge tables is forbidden.
- **#172 (store unification)** folds into phase 3, alongside the `config`, `tasks` and `runtime` moves. Done in #222, #243 and #251; its remaining runtime points moved to #280.
- **Auth redo.** P1 (#176) and P2 are unaffected. PRs that add tables (P6, P11, …) start after phase 1 and follow the new boundaries.

## Open questions

1. ~~**TLS backend selection.**~~ **Resolved (2026-12-03):** domain crates don't need to know which TLS backend the database uses.
   - **The product chooses once:** `aster_forge_db = { features = ["rustls"] }` (or `native-tls`). Cargo's feature unification applies that choice to sqlx across the whole dependency tree.
   - **Domain crates never mention TLS.** They depend on `aster_forge_db` and `aster_forge_db_migration` with `default-features = false`. `store` and `migrations` are single features with no `-native-tls` variants; existing variants such as `db-writer-native-tls` and `mail-outbox-native-tls` are removed with the table moves.
   - **Choosing both fails to compile:** a `compile_error!` in `aster_forge_db` (#166).
   - **Choosing neither is allowed,** for products that use only SQLite or plaintext local connections. But when the configuration requires TLS (e.g. `sslmode=require`) and none was compiled in, `DatabaseConfig::opener().open()` fails at startup and names the feature to enable.
   - **Mechanical enforcement:** no crate other than `aster_forge_db` and `aster_forge_db_migration` may enable sqlx or sea-orm TLS features, or features such as `aster_forge_db/rustls`. A guard reading `cargo metadata` checks this.
   - **Other TLS backends (2026-12-03, #166):** the same principle extends to Redis, outbound HTTP and SMTP.
     - **Rustls by default.** Every crate's default features select rustls or no TLS at all; no path defaults to native-tls, which only an explicit product choice reaches. A guard checks that no crate's resolved default features include native-tls.
     - **`aster_forge_redis` alone owns Redis**, as `aster_forge_db` owns the database. `cache`, `events` and `config` depend on it with `default-features = false`. The reason: Cargo unifies every crate's features onto the one `redis` crate, and a per-crate check can't see a mix across crates.
     - **Both backends compiled.** Where the library can use only one per process (sqlx, redis), `aster_forge_db` and `aster_forge_redis` fail to compile. Where it can choose per client (reqwest, lettre), `aster_forge_http` and `aster_forge_mail` allow both, but building a client or transport requires an explicit choice and returns a typed error otherwise. (Superseded by RFC 0003: every driver crate, http and mail included, chooses exactly one backend at compile time, and the rustls provider is product-wide.) Measured with both enabled, the libraries silently pick different backends: sqlx native-tls, redis rustls, reqwest native-tls by default.
     - **None selected** is allowed. A configuration that requires TLS (`sslmode=require`, `rediss://`, STARTTLS) fails at construction with an error naming the feature to enable.
2. ~~**Which crate owns the auth tables.**~~ **Resolved (2026-12-03):** the two existing L2 crates. `aster_forge_auth` owns verification tokens, cooldowns and MFA, and provides `AccountId` and the lock-order witness `AuthTxn<Stage>` (account → flow → mfa → cooldown → token → identity). `aster_forge_external_auth` owns identities and flows, with the new same-layer edge `external_auth → auth`. No L3 crate owns tables, since L3 only composes. Decisions and reasons: #150, #148, #142.
3. ~~**Whether `metrics` implements `db`'s metrics trait or products wire it.**~~ **Resolved (#187):** `metrics` provides `DbClientMetrics::new(&provider)` behind feature `db`, implementing db's `DbMetricsRecorder`. Products may also implement the trait themselves, and `MetricsRecorder` no longer requires it.
4. ~~**Whether `ValidatableConfig` moves down to L0.**~~ **Resolved (2026-12-03):** it doesn't. `aster_forge_config` gains a `db` feature that depends on `aster_forge_db` (L1 → L0, allowed) and implements `ValidatableConfig` for `aster_forge_db::DatabaseConfig`; the rules stay only in `db`, mirroring #187 (#197). This needs the `db → config` edge gone first, or it forms a cycle, so #197 follows the phase 3 `config` move (#172). Products then delete their copies of `DatabaseConfig` and the conversion functions.
