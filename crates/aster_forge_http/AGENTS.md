# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_http`. See [`../../docs/src/content/docs/crates/aster_forge_http.md`](../../docs/src/content/docs/crates/aster_forge_http.md) for the client, feature, timeout and observer contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the module involved (`builder.rs`, `client.rs`, `error.rs`, `buffered.rs`, `response_body.rs`, `tls.rs`), and the crate documentation.
- Decide whether the change is transport mechanics (belongs here) or endpoint policy: retries, redirects, status mapping, credentials and product error text stay with the caller.

## Ownership Boundaries

- This crate is L0 and wraps reqwest behind one construction point, `HttpClientBuilder` / `HttpClient::builder()`, with redirects and automatic retries always disabled and no raw-client accessor.
- It owns compile-time TLS backend selection (exactly one of `rustls-aws-lc-rs` (default) or `native-tls`; both fail with `compile_error!`; none allows plaintext only), through `aster_forge_tls`; `require_tls` reports `TlsNotCompiled` at construction.
- It owns Forge's transport error types (`HttpClientBuildError`, `HttpTransportError`, `ResponseBodyError`, `BufferedHttpError`), the bounded response reader, the idle-read timer and the observation boundary (`HttpObserver`).
- It does not own product endpoint policy, retry policy, product user agents, credential storage or response schemas.

## Change Constraints

- Request and response types are reqwest's and `http`'s on purpose (thin wrapper, #389); error types are Forge-owned, never expose reqwest's URL, and classify only through `HttpTransportError::kind`, never by message text.
- Redirects and automatic retries stay disabled; any retry or redirect belongs to the caller. Keep the `compile_fail` doctests that prove `HttpClient` cannot be built from a raw client or the private constructor.
- Shared handles stay cheap clones of one pool; per-request overrides (`User-Agent`, credentials, timeout) must not mutate pool defaults.
- Bounded reads enforce the limit from `Content-Length` and while streaming; never buffer unbounded.
- Never install a rustls provider at runtime or add a second TLS backend: the provider is product-wide through `aster_forge_tls` (RFC 0003). Crates that build on this one depend on it with `default-features = false` and leave the backend to the product.
- Upstream TLS gaps keep a `FIXME(TLS): …; remove when …` comment.

## Validation

```bash
cargo test -p aster_forge_http --locked
cargo clippy -p aster_forge_http --all-targets --locked -- -D warnings
uv run scripts/ci/crate-test-plan.py --run aster_forge_http
```

Cover each TLS test set (backend alone, both rejected), bounded bodies, the idle-read timer on a paused clock (#633), error redaction (no URL or canary in any rendering or source chain) and `no_provider_install` (RFC 0003 rule 5).
