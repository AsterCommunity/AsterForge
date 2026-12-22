# AGENTS.md

This file supplements the repository-level [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_middleware`. Follow the root file for the general workflow, Rust conventions, and Forge/product boundary. Use [`../../docs/src/content/docs/crates/aster_forge_middleware.md`](../../docs/src/content/docs/crates/aster_forge_middleware.md) as the complete API and integration reference instead of copying it here and creating two competing sources of truth.

## Before Making Changes

1. Read this crate's documentation, `Cargo.toml`, `src/lib.rs`, and the middleware module involved in the task.
   Each concern is one module (`src/cors.rs`, `src/rate_limit.rs`, …): the framework-neutral core at the module root and its adapters in `<concern>/actix.rs` and `<concern>/axum.rs`, gated by the features of the same names. Each public item has one path; neither `src/lib.rs` nor an adapter re-exports another module's items.
2. For shared primitives, also read `aster_forge_utils`; for metrics, read the `aster_forge_metrics` and `aster_forge_observability` documentation.
3. Determine whether the change is Actix transport or middleware mechanics, or product authentication, authorization, error-envelope, configuration-key, or audit semantics. The latter remain in product repositories.

## Ownership Boundaries

- This crate owns request IDs, security response headers, runtime CORS, trusted-proxy client IP handling, generic rate limiting, and optional HTTP metrics middleware.
- `aster_forge_api` must remain framework-neutral. Do not move Actix types into it.
- The `/metrics` endpoint belongs to `aster_forge_observability`; recorder and backend behavior belongs to `aster_forge_metrics`.
- Authentication, administrator checks, product `ApiResponse` types, localized text, route policy, audit, and business labels do not belong here.

## Change Constraints

- Proxy headers take effect only when the direct peer is trusted. Invalid forwarded values must fall back to the direct peer rather than expanding the trust boundary.
- Rate-limit string key normalization is ASCII-only (`trim` and `to_ascii_lowercase`): never promise Unicode case folding. Product identity canonicalization belongs to the product's identity layer.
- Middleware errors must remain classifiable so product code can map them into 4xx/5xx responses and product response bodies.
- Metrics route labels must be low-cardinality. Never use an unmatched real path directly as a label.
- Prefer explicit injection points such as resolvers, predicates, and response factories; do not read product global state.
- APIs behind the `metrics` feature must leave the base middleware buildable when the feature is disabled.

## Validation

```bash
cargo test -p aster_forge_middleware
cargo test -p aster_forge_middleware --all-features
cargo clippy -p aster_forge_middleware --all-targets --all-features -- -D warnings
```

Add tests as appropriate for trusted and untrusted proxies, CORS preflight, header-name case handling, rate-limit boundaries, missing app data, low-cardinality route labels, and custom error mapping.
- CSRF belongs to `aster_forge_auth::browser` (#734), with the browser session's cookies: do not add a CSRF module or adapter here again.
