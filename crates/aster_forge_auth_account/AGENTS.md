# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_auth_account`. See [`../../docs/src/content/docs/crates/aster_forge_auth_account.md`](../../docs/src/content/docs/crates/aster_forge_auth_account.md) for the flow contracts, the port contract and the response rules.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/ports.rs`, the target flow module and `tests/`.
- Read `aster_forge_db::verification` (tokens and cooldowns) and `aster_forge_auth` (credentials, backoff) first: this crate composes them and must not re-implement either.

## Ownership Boundaries

- This crate owns account flow ordering: uniform anonymous responses with deferred account-dependent work, cooldowns (only through `VerificationStore::try_start_cooldown`), token issue and consumption, and the ownership rule (only a confirmed `users.email` owns an address; pending changes reserve nothing).
- Products own the account entity and its state policy (through `AccountPorts`), routes, cookies, templates, sessions, audit events and which flows are enabled.
- `aster_forge_auth` stays SeaORM-free: database-bound flows live here, primitives there.
- External sign-in: provider drivers and their HTTP I/O stay in `aster_forge_external_auth`; this crate consumes their types and owns the account flow. An existing account is never linked by a mailed link or a password alone: those yield `LinkPending`, completed by `complete_pending_link` inside the account's full authentication.

## Change Constraints

- Local anonymous request entry points (`request_activation`, `request_password_reset`, `request_email_code`) never touch the database or ports before returning; the deferred work decides cooldown and eligibility on the locked row. Keep that structural (tests assert zero port calls).
- External `request_email_verification` does read the browser-bound pending flow, start the cooldown and enqueue mail before returning, but never looks up an account; its uniformity rests on that (tests compare port calls between registered and unknown addresses).
- Never accept a target (address) from the caller at confirmation time; read it from the token record.
- Addresses enter only as `NormalizedEmail` (parsed once with `aster_forge_validation::email::normalize_email`); do not add another normalizer or accept `&str` addresses in flows or ports.
- Keep states typed: account state is `AccountStatus`, eligibility goes through `AccountSnapshot::meets` / `is`, provider toggles are enums, pending flows are checked once into `OpenFlow`. No `bool` flags or `Option<bool>` in public types, and no `_ =>` arm over this crate's or the stores' enums.
- Every flow transaction runs through `error::transact`; a refusal is `Abort::Rollback(outcome)`, never a sentinel error.
- Every `pause_point!` here is armed by a test in `tests/` that fails without the guard it protects.
- Exactly one JWT backend feature is forwarded to `aster_forge_auth`; never enable both.

## Validation

```bash
cargo test -p aster_forge_auth_account --all-targets
cargo test -p aster_forge_auth_account --no-default-features --features rust-crypto --all-targets
cargo clippy -p aster_forge_auth_account --all-targets -- -D warnings
```
