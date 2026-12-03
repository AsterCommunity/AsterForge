---
title: "RFC 0003: TLS backends and the rustls crypto provider"
---

| Field | Value |
| --- | --- |
| Number | RFC 0003 |
| Status | Accepted (2026-12-03) |
| Date | 2026-12-03 |
| Tracking issue | [#248](https://github.com/AsterCommunity/AsterForge/issues/248) |
| Related | RFC 0001 (#178), RFC 0002 (#195), #166, #163, #215, #218 |
| Revision | 2026-12-03: rule 5 corrected, because reqwest under `rustls-ring` relies on the process default as well as redis; both now install it through `aster_forge_tls::install_default_provider()`; same day: rule 5 changed to features alone, with Forge checking at compile time that rustls (and jsonwebtoken) have exactly one provider compiled in; nothing is installed at runtime, and JWT works the same way |

## Summary

A Forge crate that wraps a TLS library is a **driver crate**: `aster_forge_http` (reqwest), `aster_forge_mail` (lettre), `aster_forge_db` (sqlx through sea-orm) and `aster_forge_redis` (redis-rs). Each driver crate **chooses its TLS backend at compile time**, exactly one of `rustls-aws-lc-rs`, `rustls-ring` or `native-tls`. Two in the same crate are a `compile_error!`; different crates may choose different backends. Nothing is chosen at runtime.

The rustls **crypto provider** (aws-lc-rs or ring) must be the same across the whole product. A new L0 crate, `aster_forge_tls`, makes the providers mutually exclusive at compile time. **aws-lc-rs is the default, and it is what AsterCommunity products use.** ring stays supported for compatibility, for other projects that depend on Forge.

Intermediate crates (external_auth, metrics, cache, events, config, audit and others) never choose TLS for the product. Only the product chooses.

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
- aws-lc-rs offers FIPS builds, and jsonwebtoken, russh and reqwest already default to it. One provider across the organization keeps the audit surface small.

ring remains as a compatibility option for other Forge users who can't use aws-lc-rs (for example build environments without a C toolchain). AsterCommunity products and Forge's own code use aws-lc-rs.

### 3. Intermediate crates don't choose

No crate other than a driver crate (external_auth, metrics, cache, events, config, audit and others) may enable a driver crate's TLS feature, including through its default features. They depend on driver crates with `default-features = false`; otherwise the driver crate's default (`rustls-aws-lc-rs`) is enabled through them. This is the same rule as RFC 0001's "domain crates don't choose db TLS". Only the product chooses, once per driver crate. Intermediate crates' tests choose a backend in dev-dependencies or test sets, as a product would. A CI guard enforces this.

### 4. No backend

Building with no backend is allowed (#163); the driver crate then connects in plaintext only. A configuration that requires TLS (`https://`, `rediss://`, SMTP TLS modes and so on) fails at construction with the one shared error `TlsNotCompiled` from `aster_forge_tls`, which names the feature to enable. Each crate wraps it in a single variant: `Tls(#[source] TlsNotCompiled)`, with a fixed Display.

### 5. The process default: decided by features alone, nothing installed at runtime

rustls and jsonwebtoken both derive the process default from crate features when **exactly one** provider is compiled in (rustls `crypto/mod.rs:245-267`, jsonwebtoken `crypto/mod.rs:116`). The paths that rely on the process default (redis-rs, and reqwest under `rustls-ring`) therefore need nobody to install anything at runtime. The only risk is the product or a third-party dependency enabling a second rustls provider, which defeats the automatic choice (and redis-rs then panics). Forge rules that out **at compile time**:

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

`aster_forge_auth`'s JWT provider works the same way: the same check on jsonwebtoken's `crypto::aws_lc` / `crypto::rust_crypto` modules. `initialize_jwt_crypto_provider()`, `CryptoProviderNotInitialized` and `CryptoProviderAlreadyInstalled` are removed, and products call nothing at startup.

Once redis-rs accepts a caller-built rustls config (redis-rs#2601, tracked in #249), revisit whether the process default is needed at all.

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
