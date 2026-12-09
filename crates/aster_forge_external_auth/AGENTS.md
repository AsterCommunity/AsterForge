# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_external_auth`. See [`../../docs/src/content/docs/crates/aster_forge_external_auth.md`](../../docs/src/content/docs/crates/aster_forge_external_auth.md) for provider contracts, features, profile trust semantics, and the product integration boundary.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/provider/driver.rs`, `src/provider/kind.rs`, `src/flow.rs`, the target provider, the registry, and `tests/registry.rs`.
- Shape (RFC 0004): a crate with several domains. The public paths are the domain modules `provider` (kinds, options, the driver trait, the registry; `provider::normalize`; the built-in drivers as feature-gated submodules `provider::{oidc, oauth2, github, google, microsoft, qq}`, RFC 0004 rule 3), `flow` (the values a sign-in passes to and from a driver) and `store` (the tables, their migration set `store::migrations()` and `store::legacy`). Their other files are private and re-exported by the domain module; the root keeps only the crate-wide error types.
- Provider protocols and endpoints can drift. Check official provider, OIDC, or OAuth specifications before implementation, and keep product account-binding logic out of this crate.

## Ownership Boundaries

- This crate owns the provider-neutral driver, OIDC and OAuth2 mechanics, built-in connectors, registry, configuration normalization, and generic profile and result types.
- It also owns the external identity, login flow and pending flow tables (features `store` and `migrations`, domain `com.astercosm.forge.external_auth`, RFC 0001), following the `aster_forge_audit` template. `ExternalIdentityStore` is public for reads and deletes only; linking, signing in and the flow store are crate-private for the sign-in kernel (#148), and every write of a sign-in step takes `aster_forge_auth`'s `AuthTxn` at its stage (identity rows at `Identity`, flows at `Flow`); only the expired-flow cleanup runs on its own, like the token store's. The identity table's `account_id` references `aster_forge_auth`'s account table (`ON DELETE RESTRICT`, the set `requires` the accounts domain, the store needs auth's `accounts` feature, which holds the constants and the witness); the tables keep no foreign keys to product rows, and the product calls `delete_account_in` and `delete_for_provider_in`. Tests lock real accounts through `AccountStore` (`testing::{seed_accounts, hold}`, auth's `accounts` in `[dev-dependencies]` only).
- Products own provider tables and migrations, credential encryption, local-user creation, sessions, audit, callback routes, return-URL policy, and final error text.
- The `sea-orm` feature adds persistence mappings for stable kinds and protocols only; it does not take ownership of product entities.

## Change Constraints

- Keep explicit validation boundaries for state, PKCE/verifiers, nonce, return paths, issuers and endpoints, and outbound HTTP failures.
- A provider profile's `email_verified` flag is a trust contract. Set it only when the upstream provider supplies evidence the product can rely on, not merely because an email field exists.
- Provider kind and protocol wire and DB string values are compatibility contracts. Adding a connector requires checking its feature, descriptor, registry entry, and round-trip behavior together.
- The default registry exposes only connectors enabled by features. Consumer code injects a product-specific User-Agent.
- Shared errors must remain classifiable. Do not include access tokens, client secrets, raw callbacks, or sensitive provider responses in Display output or logs.

## Validation

```bash
cargo test -p aster_forge_external_auth --no-default-features
cargo test -p aster_forge_external_auth
cargo test -p aster_forge_external_auth --all-features
cargo clippy -p aster_forge_external_auth --all-targets --all-features -- -D warnings
uv run scripts/ci/crate-test-plan.py --run aster_forge_external_auth   # the store sets, containers included
```

The store tests are unit tests (the link, sign-in and flow methods are crate-private) in `src/store/tests/` and `src/store/migrations/tests.rs`, run on `SQLite` and, with `database-container-tests`, on PostgreSQL and MySQL. A new table needs its schema snapshots (`ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`).

For each provider, cover feature presence, missing fields, option parsing, state/nonce/PKCE, profile normalization, verified-email semantics, and secret redaction.
