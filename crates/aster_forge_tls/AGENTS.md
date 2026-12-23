# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_tls`. See [`../../docs/src/content/docs/crates/aster_forge_tls.md`](../../docs/src/content/docs/crates/aster_forge_tls.md) and RFC 0003 for the provider and error contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/tests.rs`, `scripts/test-http-crypto-features.py` and RFC 0003 (including the 2026-12-08 ring-removal amendment).
- Confirm the change belongs to the product-wide rustls provider or `TlsNotCompiled`; backend selection belongs to the driver crates (`aster_forge_http`, `aster_forge_mail`, `aster_forge_db`, `aster_forge_redis`).

## Ownership Boundaries

- This crate is L0 and owns two things: the single product-wide rustls crypto provider feature (`aws-lc-rs`) and the shared `TlsNotCompiled` error.
- aws-lc-rs is the only supported provider; ring support was removed on 2026-12-08 and no ring feature or alias may return.
- It owns the compile-time probe (`single_provider`) that fails the build when any dependency enables a second rustls provider or ring directly.
- It never selects a driver's TLS backend and never installs a provider at runtime.

## Change Constraints

- Nothing is installed at runtime: rustls derives its process default from features; never call `install_default` in a library path or add a proof type for it.
- The probe relies on rustls's public provider module names (`rustls::crypto::aws_lc_rs`, `ring`) and pins them with the `mixed-provider-consumers` test set; rustls's `custom-provider` feature cannot be seen at compile time and stays documented as the `cargo tree -e features -i rustls` check (#249).
- Keep both `FIXME(TLS)` comments true; remove them only when rustls exposes a compile-time provider query.
- Driver crates enable `aster_forge_tls/aws-lc-rs` only through their own `rustls-aws-lc-rs` feature; intermediate crates never enable it and depend with `default-features = false`.
- `TlsNotCompiled` has fixed `Display` text naming the crate and the requirement without echoing configuration values; each driver wraps it once in its own error.

## Validation

```bash
uv run scripts/ci/crate-test-plan.py --run aster_forge_tls provider-aws-lc-rs mixed-provider-consumers
cargo clippy -p aster_forge_tls --all-targets --locked -- -D warnings
```

The provider set runs the positive build and checks that nothing installs a provider; the mixed-provider set pins the E0659 probe failure and that `rustls/custom-provider` stays detectable from `cargo tree`.
