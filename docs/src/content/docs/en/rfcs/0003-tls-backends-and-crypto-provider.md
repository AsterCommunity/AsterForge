---
title: "RFC 0003: TLS backends and the rustls crypto provider"
---

| Field | Value |
| --- | --- |
| Number | RFC 0003 |
| Status | Accepted (2026-12-03) |
| Date | 2026-12-03 |
| Tracking issue | [#248](https://github.com/AsterCommunity/AsterForge/issues/248) |
| Related | RFC 0001 (#178), RFC 0002 (#195), #166, #163, #215, #218, #293 |
| Revision | 2026-12-03: rule 5 corrected, because reqwest under `rustls-ring` relies on the process default as well as redis; both now install it through `aster_forge_tls::install_default_provider()`; same day: rule 5 changed to features alone, with Forge checking at compile time that rustls has exactly one provider compiled in; nothing is installed at runtime. On 2026-12-04, #269 moved JWT to Forge HMAC; 2026-12-06: new section [Database backends](#database-backends-293) (#293): `sqlite`, `postgres` and `mysql` are selected once, on `aster_forge_db_migration` or `aster_forge_db`, the same way as the TLS backend; 2026-12-08: ring support removed, see [Amendment: ring removed](#amendment-2026-12-08-ring-removed); same day: Redis consumers default to rustls, see [Amendment: Redis TLS by default](#amendment-2026-12-08-redis-tls-by-default) (#386) |

## Summary

A Forge crate that wraps a TLS library is a **driver crate**: `aster_forge_http` (reqwest), `aster_forge_mail` (lettre), `aster_forge_db` (sqlx through sea-orm) and `aster_forge_redis` (redis-rs). Each driver crate **chooses its TLS backend at compile time**, at most one of `rustls-aws-lc-rs` (the default) or `native-tls`. Two in the same crate are a `compile_error!`; different crates may choose different backends. Nothing is chosen at runtime. `rustls-ring` was a third choice until the 2026-12-08 [Amendment: ring removed](#amendment-2026-12-08-ring-removed) removed it, after rustls deprecated the provider.

The rustls **crypto provider** is aws-lc-rs, the same across the whole product. The L0 crate `aster_forge_tls` fails the build at compile time when any dependency enables a second provider on rustls directly; the probe compiles only when the build selects a rustls backend (any driver's `rustls-aws-lc-rs` forwards to `aster_forge_tls`'s `aws-lc-rs` feature, which compiles the probe), so a build that selects no rustls backend runs no probe. **aws-lc-rs is the default, and it is what AsterCommunity products use**; the former ring option is gone, as that amendment records, and is no longer a choice anywhere in Forge.

Intermediate crates (external_auth, metrics, cache, events, config, audit and others) never choose TLS for the product. Only the product chooses.

## Amendment (2026-12-08): ring removed

Forge no longer supports rustls's ring crypto provider. **aws-lc-rs is the only rustls provider**, and each driver crate chooses at most one of `rustls-aws-lc-rs` (the default) or `native-tls`.

- **Why.** rustls 0.23.48 deprecated its ring provider for lacking post-quantum key exchange ([rustls#3487](https://github.com/rustls/rustls/pull/3487), merged 2026-12-03: `crypto::ring::default_provider` is `#[deprecated]`, "no support for post-quantum algorithms"), and rustls main, the 0.24 line, dropped it ([rustls#3499](https://github.com/rustls/rustls/pull/3499), merged 2026-12-07); its maintainers will not maintain it any more. Forge's ring test sets ran Clippy with `-D warnings` and failed on the deprecation.
- **Removed features.** `rustls-ring` on `aster_forge_http`, `aster_forge_mail`, `aster_forge_db`, `aster_forge_db_migration` and `aster_forge_redis`; `ring` on `aster_forge_tls`. No alias remains (pre-1.0). Migration: use `rustls-aws-lc-rs`, the default; a build environment that cannot build aws-lc-rs uses `native-tls`.
- **What this supersedes in the body.** Rule 1's feature column has two features, not three. Rule 2's `aster_forge_tls` has only `aws-lc-rs`, so its two-provider `compile_error!` is gone, and "ring remains as a compatibility option" (and the rejected alternative "aws-lc-rs only") no longer hold. In rule 5 the compile-time probe stays and now checks only that no dependency enabled rustls's ring provider; the reqwest `rustls-no-provider` caveat and `aster_forge_http`'s `ClientConfig::builder()` call are gone with `rustls-ring`, and the probe's module name is pinned by the `mixed-provider-consumers` test set. The ring test sets (`tls-rustls-ring`, `provider-ring`, `providers-both-rejected`) are removed.
- **Test builds.** The dev-dependencies `testcontainers` and `rcgen` use their aws-lc-rs features, so no Forge build reaches ring: `cargo tree --workspace --all-features -e normal,build,dev --target all -i ring` is empty.
- **Next.** rustls 0.24 requires an explicit `CryptoProvider` when building a `ClientConfig` or `ServerConfig`, so rule 5's feature-derived process default needs revisiting when Forge moves to rustls 0.24. That is out of scope for this amendment.

## Amendment (2026-12-08): Redis TLS by default

`aster_forge_cache`, `aster_forge_events` and `aster_forge_config`, the crates a product uses Redis through, each get the **default** feature `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]` (#386).

- **Why.** Under rule 3, a product got `rediss://` only by also depending on `aster_forge_redis` and selecting its backend there. AsterYggdrasil's beta.1 adoption had no such line, so `rediss://` stopped working (`TlsNotCompiled` at construction). AsterDrive carried the line only for that. rustls is what products need, so it becomes the default where products already depend.
- **How.** The feature is a weak dependency feature (`?/`), so it takes effect only when the crate's Redis feature (`redis`, `redis-pubsub`) is on; a build without Redis compiles no TLS. Cargo unifies it onto the one `aster_forge_redis`, so one of the three crates with its defaults and its Redis feature on is enough for all three.
- **The opt-out stays explicit.** A product that wants `native-tls` or no TLS sets `default-features = false` on each of the three crates it uses and selects on `aster_forge_redis` as before. Keeping a default and selecting `native-tls` is `aster_forge_redis`'s two-backend `compile_error!`, which names both features: the "one of the two, or none" rule on the driver crate is unchanged.
- **What this supersedes in the body.** Rule 3 gets one exception: these three crates may make this one forward, through their default features. Everything else in rule 3 holds, and is extended: every other Forge crate, and each of the three on the others (config on events), depends on them with `default-features = false` and never enables `redis-rustls`, so no Forge edge turns the default on for a product that turned it off. `check-db-tls-selection.py` enforces both. The workspace entries for `aster_forge_config` and `aster_forge_events` are `default-features = false`, like cache's.
- **Tests.** Each crate's `redis-tls-default` set (Redis feature, default features: a `rediss://` endpoint gets past the client builder) and `redis-tls-none` set (`default-features = false`: `TlsNotCompiled`); `aster_forge_redis`'s `tls-selection` set builds isolated consumers that keep the defaults with no `aster_forge_redis` line (rustls with aws-lc-rs only) and add `native-tls` on top (the compile error).

## Background

### The original problem (#166)

Many Forge crates offered their own pair of TLS features (db's `rustls`/`native-tls`, cache's and events' `redis`/`redis-native-tls`, config's `redis-pubsub`/`redis-pubsub-native-tls`, and so on), and none rejected a build that enabled both. Cargo unifies features, so a product could end up with both stacks without asking for it. Which stack was then used was decided by each library's own precedence rule (measured on locked versions in #215):

| Library | Both compiled: which wins | Per-connection choice |
| --- | --- | --- |
| sqlx 0.9.1 | native-tls; rustls ignored | no |
| redis 1.8.3 | rustls | no |
| reqwest 0.13.5 | native-tls by default | yes |
| lettre 0.11.24 | rustls | yes |

A product that chose rustls still carried OpenSSL, which breaks musl and static builds. `redis-native-tls` also forwarded a same-named `redis` crate feature, so choosing native still used rustls (fixed in #215). `aster_forge_mail` didn't compile without a TLS feature (#163).

### The detour

#215 made rustls the default and turned both-compiled into a `compile_error!` for sqlx and redis. reqwest and lettre can choose per connection, so http and mail got an **explicit runtime choice** instead (`.tls_backend(…)`, else `TlsBackendNotChosen`). Sharing one selector enum across crates then required its variants to stop depending on features, so "chose a backend that isn't compiled" became a runtime `NotCompiled` error. http, mail, metrics and redis each declared the same pair of error variants on top of that.

There were two root causes. Cargo features flow only from dependent to dependency and unify, and a crate's `cfg` sees only its own features. And "the library can choose per connection" was mistaken for "we need to choose per connection": no product needs one driver crate to switch backends at runtime.

### The provider problem

A dependency graph has one `rustls` crate, and rustls can derive a process-default crypto provider only when exactly one provider is compiled in. sqlx passes its provider explicitly (`builder_with_provider`). redis-rs 1.8.3 calls `rustls::ClientConfig::builder()` (`connection.rs:1227`), which relies on the process default. reqwest 0.13.5's `rustls` feature means aws-lc-rs; ring needs `rustls-no-provider`, and in that mode reqwest reads the process default and panics without one (`src/async_impl/client.rs:2499-2507`). lettre prefers an installed default and otherwise uses the provider it was built with (`src/rustls_crypto.rs`).

In today's default build, lettre's `tokio1-rustls-tls` and sea-orm's `runtime-tokio-rustls` (which maps to sqlx `tls-rustls` → `tls-rustls-ring`) pull in ring, while http defaults to aws-lc-rs. AsterDrive's and AsterYggdrasil's builds contain both. Building a Redis client for a `rediss://` URL therefore panics. No deployment uses `rediss://` yet, so it hasn't surfaced.

## Rules

### 1. Driver crates choose their backend at compile time

| Driver crate | Library | Features (exactly one) | Default |
| --- | --- | --- | --- |
| `aster_forge_http` | reqwest | `rustls-aws-lc-rs` \| `rustls-ring` \| `native-tls` | `rustls-aws-lc-rs` |
| `aster_forge_mail` | lettre | same | `rustls-aws-lc-rs` |
| `aster_forge_db` | sqlx (through sea-orm) | same | `rustls-aws-lc-rs` |
| `aster_forge_redis` | redis-rs | same | `rustls-aws-lc-rs` |

- Two features in the same crate are a `compile_error!` from that crate. The message names the conflicting features and suggests `default-features = false` on dependencies that default to another one.
- Different driver crates may choose different backends: db and http on rustls with mail on native-tls is valid.
- Nothing is chosen at runtime: no `.tls_backend(…)`, no `TlsBackendNotChosen` / `TlsBackendNotCompiled`. Each driver crate calls the library's explicit API for the backend it compiled (reqwest per client, lettre `build_rustls` / `build_native`, sqlx and redis through features).
- Under `rustls-aws-lc-rs`, ring must not appear in the dependency tree. db uses sqlx's `tls-rustls-aws-lc-rs` directly, not sea-orm's `runtime-tokio-rustls`, and lettre uses its aws-lc-rs path. A CI guard checks that `cargo tree -e normal -i ring` is empty for each driver crate's default build.

### 2. One crypto provider per product

The new L0 crate `aster_forge_tls` holds only the provider: features `aws-lc-rs` \| `ring`, a `compile_error!` when both are enabled. Each driver crate's `rustls-aws-lc-rs` also enables `aster_forge_tls/aws-lc-rs`, and `rustls-ring` enables `aster_forge_tls/ring`; `native-tls` doesn't touch it. Whichever path enables them, the features meet in this one crate, so two driver crates with different providers fail to compile.

**aws-lc-rs is the default and the recommendation**, because:
- ring had a supply-chain gap: RUSTSEC-2025-0007 (2025-02-20, "ring is unmaintained") was withdrawn after maintenance moved, and RUSTSEC-2025-0010 declares versions before 0.17 unmaintained. aws-lc-rs is maintained by AWS.
- aws-lc-rs offers FIPS builds, and russh and reqwest already default to it. One provider across the organization keeps the audit surface small.

ring remains as a compatibility option for other Forge users who can't use aws-lc-rs (for example build environments without a C toolchain). AsterCommunity products and Forge's own code use aws-lc-rs.

### 3. Intermediate crates don't choose

No crate other than a driver crate (external_auth, metrics, cache, events, config, audit and others) may enable a driver crate's TLS feature, including through its default features. They depend on driver crates with `default-features = false`; otherwise the driver crate's default (`rustls-aws-lc-rs`) is enabled through them. This is the same rule as RFC 0001's "domain crates don't choose db TLS". Only the product chooses, once per driver crate. Intermediate crates' tests choose a backend in dev-dependencies or test sets, as a product would. A CI guard enforces this.

### 4. No backend

Building with no backend is allowed (#163); the driver crate then connects in plaintext only. A configuration that requires TLS (`https://`, `rediss://`, SMTP TLS modes and so on) fails at construction with the one shared error `TlsNotCompiled` from `aster_forge_tls`, which names the feature to enable. Each crate wraps it in a single variant: `Tls(#[source] TlsNotCompiled)`, with a fixed Display.

### 5. The process default: decided by features alone, nothing installed at runtime

rustls derives the process default from crate features when **exactly one** provider is compiled in (`crypto/mod.rs:245-267`). The paths that rely on the process default (redis-rs, and reqwest under `rustls-ring`) therefore need nobody to install anything at runtime. The only risk is the product or a third-party dependency enabling a second rustls provider, which defeats the automatic choice (and redis-rs then panics). Forge rules that out **at compile time**:

```rust
// aster_forge_tls with aws-lc-rs chosen (symmetric for ring)
mod fallback { pub mod ring {} }
use fallback::*;
use rustls::crypto::*;      // imports rustls::crypto::ring only if rustls compiled ring too
use ring as _;              // two `ring`s → E0659 (ambiguous name), compile error
```

- rustls's `crypto::ring` and `crypto::aws_lc_rs` modules exist only when their features are on, and features come from the whole dependency graph, so the check catches a second provider brought in by any dependency. If the build compiles, rustls has exactly one provider and the automatic choice succeeds.
- A comment at the error site explains the cause and gives the command to find it: `cargo tree -e features -i rustls`.
- **Nothing is called at runtime** and there is no proof type: no `install_default_provider`, `TlsProvider` or `TlsProviderConflict`. Forge never chooses a provider.
- One caveat: under `rustls-ring` (`rustls-no-provider`), reqwest 0.13.5 reads only an **installed** default (`client.rs:721`), never derives one from features, and panics without one (`:2499`). So under `rustls-ring`, `aster_forge_http` calls `rustls::ClientConfig::builder()` once before building a client, which triggers rustls's own feature-derived initialization, the same path redis-rs takes. The result is fixed by features; Forge chooses nothing.
- rustls's `custom-provider` feature disables the automatic choice and is not supported.
- This relies on rustls's public module names; a test pins them, so a rustls upgrade that renames them fails the test.

`aster_forge_auth` signs and verifies JWTs with the HMAC primitives in `aster_forge_crypto`. These rules apply to rustls.

Once redis-rs accepts a caller-built rustls config (redis-rs#2601, tracked in #249), revisit whether the process default is needed at all.

## Database backends (#293)

Which database drivers a build compiles follows the same pattern as its TLS backend: the owner crates select, once, and every other crate stays out of it. A program that only ever uses SQLite no longer compiles the PostgreSQL and MySQL drivers or a database TLS stack (measured on a one-query program: 7.36 MB with all three, 3.16 MB with SQLite alone).

### 1. One feature per backend, on the owners

| Feature | `aster_forge_db` enables | `aster_forge_db_migration` enables |
| --- | --- | --- |
| `sqlite` | sea-orm `sqlx-sqlite` and `sqlite-use-returning-for-3_35` | `aster_forge_db/sqlite`, sea-orm-migration `sqlx-sqlite` |
| `postgres` | sea-orm `sqlx-postgres`, sqlx | `aster_forge_db/postgres`, sea-orm-migration `sqlx-postgres` |
| `mysql` | sea-orm `sqlx-mysql`, sqlx | `aster_forge_db/mysql`, sea-orm-migration `sqlx-mysql` |

- The names are Forge's (the URL schemes, `DbMetricBackend`, RFC 0002's `services`); sqlx and sea-orm's `sqlx-*` names stay an implementation detail.
- Backends are additive: any combination builds, and there is no `exclusive-features` group.
- `default` enables all three and `rustls-aws-lc-rs`, so a product that depends on the owners with their defaults keeps every backend.
- `mysql` means MySQL. MariaDB is not supported (#174): a `mariadb://` URL stays an unsupported scheme, and sea-orm's `mariadb-use-returning` is not enabled.
- The database TLS features reach sqlx only through a network backend (`sqlx?/tls-…`; `postgres` and `mysql` enable sqlx): a SQLite-only build compiles no database TLS. A rustls feature still selects the product-wide provider in `aster_forge_tls` (rule 2).
- `sqlite` also enables sea-orm's `sqlite-use-returning-for-3_35`, so SQLite inserts and updates take the `RETURNING` path whether or not migrations are linked (see 5).

### 2. Selected once: on `aster_forge_db_migration` if the product depends on it, otherwise on `aster_forge_db`

`aster_forge_db_migration` forwards each backend to `aster_forge_db`, so the migration crate never has fewer backends than the connection crate. The other direction, a backend on `aster_forge_db` that `aster_forge_db_migration` lacks, fails the build: sea-orm-migration compiles its table probes per backend, so migrations on that backend would fail (or panic in sea-orm-migration's `get_current_schema`). The check runs at compile time (enforcement order) through Cargo's `links` metadata:

- `aster_forge_db` declares `links = "aster_forge_db"` (no native library), and its build script prints `cargo::metadata=backends=<compiled backends>`;
- `aster_forge_db_migration`'s build script reads `DEP_ASTER_FORGE_DB_BACKENDS` and emits one `cargo::error` per backend it lacks, naming the feature to enable on `aster_forge_db_migration`.

### 3. Intermediate crates don't select

As in rule 3, every other Forge crate depends on `aster_forge_db` and `aster_forge_db_migration` with `default-features = false` and no backend feature. It enables no sea-orm or sea-orm-migration `sqlx-*` feature and no sqlx database feature. The workspace `sea-orm`, `sea-orm-migration` and `sqlx` entries carry no driver feature, so inheriting them selects nothing. Dev-dependencies and test sets select backends as a product would. `scripts/ci/check-db-tls-selection.py` enforces this on `cargo metadata` and on the root manifest, and `scripts/ci/check-db-runtime-isolation.py` checks that the tree of a domain crate's `store` contains no database driver.

A product shouldn't enable sea-orm's `sqlx-*` features itself either. Forge compiles its error classification per Forge feature, so a connection the product opens to a backend Forge didn't compile would run without that backend's lock-timeout and deadlock classification.

### 4. No backend: it builds, and every URL fails at startup

A build without any backend compiles: intermediate crates, docs.rs and `cargo publish` verification build `aster_forge_db` without one, so there is no `compile_error!`. `DatabaseConfig::validate()` refuses a URL whose backend isn't compiled with `DbConfigProblem::BackendNotCompiled { backend, feature }` (`DbError::BackendNotCompiled` before #611), which names the feature to enable. That happens at configuration load (`aster_forge_config` runs it too) and again in `DatabaseOpen::open`, before any connection. This is rule 4's shape, applied to backends.

### 5. Known upstream limitation: sea-orm-migration's default features

sea-orm-migration 2.0.4 depends on sea-orm without `default-features = false`. Every build with `aster_forge_db_migration` therefore also gets sea-orm's defaults (`with-json`, `with-uuid`, `with-time`, `with-rust_decimal`, `stream`, `sqlite-use-returning-for-3_35`) and `schema-sync` (sea-schema). The measured cost is 14 extra crates and +0.18 to 0.39 MB per binary. Forge doesn't patch it: a `[patch]` applies only to the root workspace, so Forge's tests would then differ from products. The part that changes behaviour, `RETURNING` on SQLite, is pinned by `aster_forge_db`'s `sqlite` feature, so it no longer depends on whether migrations are linked.

### Test sets

`aster_forge_db` and `aster_forge_db_migration` declare a set for each backend alone and one with no backend (RFC 0002). Each has an isolated consumer build, so feature unification inside the workspace can't hide a missing feature, plus test and Clippy runs in the workspace. A fixture build pins the `links` check in both directions. Domain crates select backends in their dev-dependencies, so their sets don't change.

### Product adoption

| Product | Changes |
| --- | --- |
| AsterDrive | Select the backends once, on `aster_forge_db_migration` (its defaults, or `features = ["sqlite", "postgres", "mysql"]`), with no backend of its own on `aster_forge_db`. Drop `sqlx-mysql`, `sqlx-postgres` and `sqlx-sqlite` from its own sea-orm and from its migration crate's sea-orm-migration. Its driver-bound code (SQLite-specific CLI and migrations) keeps compiling while Drive ships all three backends |
| AsterYggdrasil | Same: drop the `sqlx-*` features from the workspace sea-orm and from `aster_yggdrasil_migration`'s sea-orm-migration, and select on `aster_forge_db_migration` |
| AsterACME | No change: it doesn't depend on `aster_forge_db`. If it ever stores state in a database, it selects only what it uses, for example `default-features = false, features = ["sqlite"]` |

Single-backend product builds are each product's decision and outside this RFC.

### Rejected alternatives

| Alternative | Why not |
| --- | --- |
| sea-orm's names (`sqlx-sqlite`, `sqlx-postgres`, `sqlx-mysql`) | They name sqlx, an implementation detail, and suggest sqlx's whole feature set |
| No backend by default | Every existing product would break on upgrade; all three is the safe default, and a small program opts out |
| `compile_error!` without a backend | Every intermediate crate, docs.rs and `cargo publish` verification would have to pick a backend |
| A runtime check for a db/db_migration mismatch | A compile error is stronger (enforcement order) and costs one `links` key and one build script |
| A `[patch]` for sea-orm-migration's default features | It applies only to Forge's workspace, so tests would differ from products |

## Product adoption

| Product | Changes |
| --- | --- |
| AsterDrive | Choose one backend each for http, mail, db and redis in Cargo.toml (recommended: `rustls-aws-lc-rs` everywhere); drop the intermediate crates' TLS features. delete the `initialize_jwt_crypto_provider()` startup call; `rediss://` stops panicking |
| AsterYggdrasil | Same |
| AsterACME | Delete the two `.tls_backend(TlsBackend::Rustls)` calls (`crates/aster_acme/src/http_client.rs:21`, `crates/aster_acme_dns_http/src/lib.rs:81`) and switch to the new feature names |

Known risk: until they adopt this, AsterDrive and AsterYggdrasil panic if configured with `rediss://`. No deployment uses it, so the products get no separate patch; it is fixed at adoption.

## Implementation

| PR | Content | Closes |
| --- | --- | --- |
| (a) | `aster_forge_tls` + http + external_auth + metrics, replacing #238 | — |
| (b) | mail, replacing #241 | #163 |
| (c) | db + redis + the remaining intermediate crates | #166 |

Each driver crate's test plan declares `exclusive-features`. Isolated builds cover aws-lc-rs only, ring only, native-tls only, none, a mixed backend (http rustls with mail native-tls, which must build), a mixed provider (which must fail to compile), and a `rediss://` client that doesn't panic with both providers compiled in.

## Rejected alternatives

| Alternative | Why not |
| --- | --- |
| Explicit runtime choice (#215's http and mail) | A shared enum can't reflect what each crate compiled, which forces runtime `NotCompiled` errors and duplicated error variants per crate, and no product needs to switch at runtime |
| One backend for the whole product | Forbids reasonable mixes such as db on rustls with mail on native-tls; only the provider truly needs to be product-wide |
| A provider choice per crate | Two crypto libraries in one binary, and a process default that depends on initialization order, with no real need |
| aws-lc-rs only | Cuts off other Forge users who can't use aws-lc-rs; instead, aws-lc-rs is the default and ring stays as a compatibility option |
