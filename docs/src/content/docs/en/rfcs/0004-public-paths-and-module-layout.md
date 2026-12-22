---
title: "RFC 0004: One public path per item, and module files that match the module tree"
---

| Field | Value |
| --- | --- |
| Number | RFC 0004 |
| Status | Implemented (2026-12-10) |
| Date | 2026-12-10 |
| Tracking issue | [#561](https://github.com/AsterCommunity/AsterForge/issues/561) |
| Related | RFC 0001 (#178), epic #558 (#548–#557) |
| Revision | 2026-12-22: `aster_forge_auth` features follow the combinations products choose (#692); rule 6's example is updated, see "Amendment (2026-12-22): aster_forge_auth features follow the combinations products choose" |

## Summary

Every public item of a Forge crate has **exactly one public path**. A crate exposes an item either through a public module or through a re-export from a private module, never both. Which of the two depends on the crate's shape:

- A crate with one domain exposes its items at the root, from private modules.
- A crate with several domains exposes each domain as a public module, and its root re-exports nothing from them.

Module files match the module tree: no `#[path]` in `src/`, and no `mod.rs`. Feature names and module names follow the domains. The guard `scripts/ci/check-public-paths.py` enforces the path and file rules in CI.

## Amendment (2026-12-22): aster_forge_auth features follow the combinations products choose

#692 (2026-12-12) changed the `aster_forge_auth` features to the combinations products actually choose: `tokens`, `credentials`, `verification` and `flows` were merged into `accounts`, and `invitations` was added. The current features are `password`, `accounts`, `mfa`, `external`, `invitations` and `migrations` (plus test-only features). Rule 6's example that named `tokens`, `flows` and `verification` as auth domain features no longer holds.

- **Why.** No product enables just one of those four features, and enabling one alone has no caller; grouping the account-kernel modules under one feature lets a product choose only the capabilities it actually uses.
- **Superseded in the body.** Rule 6's example now uses the current features: `accounts` gates the account kernel's public modules (`accounts`, `browser`, `cookies`, `sessions`, `sign_in`, `tokens`, `verification` and `flows`, and enables `password` to build `credentials`); `mfa` and `external` each gate the module of the same name; `password` builds only `credentials::PasswordHashRuntime`. The module names are unchanged, but domain modules and features no longer map one to one.

## Background

A layout survey of every crate (epic #558) found three related problems.

- **Two paths for one item.** `aster_forge_webdav` declares 25 `pub mod`s and also re-exports their items at the root, so `aster_forge_webdav::lock::DavLockPlan` and `aster_forge_webdav::DavLockPlan` both compile. `aster_forge_crypto` did the same with `hash::sha256_hex` and `sha256_hex` (fixed in #559). At master 50f9305a the guard counts 746 such re-exports in 9 crates, plus 30 `mod.rs` files and 3 `#[path]` modules. With two paths, callers mix them, docs pick one at random, and every later move has to keep both alive.
- **Names that differ by a suffix and mean different things.** These siblings mislead every reader:
  - `aster_forge_auth::account` (the transaction witness) and `accounts` (the account store);
  - `aster_forge_db::lock` (a production row lock) and `lock_wait` (a test probe);
  - `aster_forge_config::config_migrations` (key renames in `config.toml`) and `migrations` (database migrations).
- **Files that don't sit where their module is.** `aster_forge_crypto` mounted `password.rs` as `hash::password` with `#[path]`. Several crates use `mod.rs` while their neighbours use `x.rs` plus `x/`.

Before 1.0 a public path changes cheaply: the CHANGELOG states the break and there is no shim. After 1.0 every path is a compatibility promise, so the rule has to hold before the first stable release.

## Rules

### 1. One public path per item

An item is public through exactly one path.

- A `pub mod` is a public path. Its parent does not `pub use` anything from it.
- A private `mod` (or `pub(crate)`) is a place to put source. Its parent may `pub use` its items, and that re-export is the item's only public path.
- The rule applies at every level. `sessions` may re-export from its private file `sessions/refresh.rs`, but not from a public `sessions::admin`.
- `pub use` of another crate's item (`pub use sea_orm::DatabaseConnection`) is a different item's path and isn't judged by this rule. Forge crates don't re-export items of other Forge crates; the caller depends on the owning crate.

Exceptions:
- A `#[doc(hidden)] pub mod` that exists for macro expansion isn't part of the API and is exempt, as long as nothing re-exports from it. Re-exporting its items gives them a second, documented path, which the rule refuses like any other (amendment of 2026-12-10, #616).
- There is no `prelude` module. If one is ever proposed, it needs its own RFC.

### 2. The crate's shape decides which path

| Shape | Example | Public paths | Modules |
| --- | --- | --- | --- |
| One domain, few items | `aster_forge_crypto`, `aster_forge_tls`, `aster_forge_process`, `aster_forge_panic` | the root: `aster_forge_crypto::sha256_hex` | private, grouped by responsibility (`digest/`, `envelope/`) |
| Several domains | `aster_forge_auth` (`accounts`, `sessions`, `sign_in`, `mfa`, `verification`, `flows`, `credentials`, `tokens`), `aster_forge_webdav` (`transport`, `wire`, `methods`, `discovery`, `ports`), `aster_forge_config` (`file`, `system`), `aster_forge_external_auth`, `aster_forge_middleware` | the domain module: `aster_forge_auth::sessions::Sessions` | public per domain; private files inside, re-exported by the domain module |

In a crate with several domains, the root holds only what belongs to no single domain: the crate-wide error and identifier types and the connection or witness types every domain takes. These are re-exported from a private `shared` module, or declared at the root.

A toolbox crate whose modules are unrelated helpers (`aster_forge_utils`) has the second shape: each helper is a public module, and the root re-exports nothing.

Where a crate's shape isn't obvious, its AGENTS.md says which shape it has.

### 3. Domains first, then frameworks and backends

A module is named after the domain it serves, and framework or backend variants live inside it: `cors/{actix, axum}`, not `actix/cors` and `axum/cors`. A feature-gated variant is a `#[cfg(feature = "...")]` submodule of its domain.

### 4. No near-identical sibling names

Sibling modules don't differ only by a suffix, prefix or plural when they mean different things (`account`/`accounts`, `lock`/`lock_wait`, `config_migrations`/`migrations`, `recovery`/`recovery_file`). One of them is renamed to say what it is, or both move under parents that say it.

Test support lives under one module, `testing`, behind the `test-support` feature (`aster_forge_db::testing::{interleave, lock_wait, statement_log}`), never beside production modules at the root.

### 5. Module files match the module tree

- A module with submodules is `x.rs` plus a directory `x/`. There is no `mod.rs`.
- There is no `#[path]` in `src/`. Integration tests under `tests/` keep `#[path]` (a test target's root resolves `mod x;` next to itself, see #303).
- An inline module of 200 lines or more moves to its own file: `x/tests.rs` for tests, a submodule for code. The 1000-line file limit (#303) is unchanged.

### 6. Feature names follow the domains

A feature that gates a domain module has that module's name (`aster_forge_auth`: `mfa`, `external`; `accounts` is the account-kernel feature covering the `accounts`, `sessions`, `sign_in`, `tokens`, `verification`, `flows` and other modules, see "Amendment (2026-12-22)"). A feature that only exists to be implied by another one, and that nothing enables alone, is folded into it. Test-only features end in `-tests` or are `test-support`. A crate's `default` features are empty unless an RFC says otherwise (RFC 0003's `redis-rustls` is such a case).

## Enforcement

The guard `scripts/ci/check-public-paths.py` runs in the policies job of `rust.yml`. It reads every `src/` with tree-sitter and fails on these things:
- a `pub use` that re-exports from a `pub mod` declared next to it, including a `#[doc(hidden)] pub mod`, and a `pub use` of an item of a crate the same module also re-exports whole (`pub use redis;` next to `pub use redis::aio::ConnectionManager;`) (rule 1);
- a `pub use` of another `aster_forge_*` crate's item (rule 1's last point). A crate's own proc-macro companion (`aster_forge_config` re-exporting `aster_forge_config_macros::ValidateConfig`) is part of it. Neither rustc nor clippy can express this: `clippy::pub_use` refuses every `pub use`, and no lint knows which crates are Forge's (#616);
- two modules declared side by side whose names differ only by an `s`, or where one is the other with a prefix (`<other>_`) or a suffix (`_<other>`) (rule 4). It judges the module tree (the `mod` declarations of one file or inline module), not file names. Test modules (`#[cfg(test)]`, `tests`, `*_tests` and the modules declared inside a test file) are exempt. A pair related by design is listed in the guard's `ALLOWED_PAIRS` with its reason, for example middleware `metrics` / `metrics_auth`. An entry whose pair is gone fails, so the table only holds live pairs;
- a `#[path]` on a module in `src/` (rule 5);
- a `mod.rs` file (rule 5).

Rules 2, 3 and 6 are judgement and belong to review, as is a rule 4 pair the name check can't see (two names that mean nearly the same thing). The guard can't tell a domain from a helper.

Crates that still violate the guard are listed in its `PENDING` table, each with its layout issue. Their findings are printed but don't fail CI, and a listed crate with no findings left fails until its entry is removed. The table only shrinks: the PR that fixes a crate removes its entry, and no new entry may be added. The re-export findings of the two checks added by #616 have their own table, `PENDING_REEXPORTS`, one entry per `(file, name)` with the issue that removes it (#611, #615), under the same rules.

## Migration

Each crate in the epic #558 issues moves in one PR per issue. The moves are pure: `git mv`, no logic change, no shim, no `#[deprecated]` alias. The caller updates in other crates, the docs (en and zh), AGENTS.md and the CHANGELOG land in the same PR. All of it ships in 0.1.0-beta.1.

AsterDrive and AsterYggdrasil adopt beta.1 against the new paths, so their imports change once.

## Rejected alternatives

- **Re-export everything at the root, and keep the modules public too.** That's the status quo this RFC removes: two paths per item, with nothing to tell callers which is canonical.
- **Root paths for every crate.** A crate like `aster_forge_auth` has 8 domains. A flat root hides which domain an item belongs to, and a name collision forces a prefix (`AccountStoreError`, `SessionStoreError`) where a module path would say it.
- **Module paths for every crate.** For a crate with one domain, `aster_forge_crypto::digest::sha256_hex` adds a segment that carries nothing.
- **A lint instead of a guard.** Neither rustc nor clippy has a lint for an item reachable by two public paths (`clippy::module_name_repetitions` is about names, not paths). A guard over the syntax tree is the cheapest way to enforce it.
