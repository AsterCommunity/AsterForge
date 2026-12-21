# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_oauth`.

## Ownership Boundaries

- The only production public domains are `oauth2` and `oidc`. JOSE/JWK/Discovery parsing, JWKS cache state and claim validation stay private.
- `oidc::VerifiedIdToken` has no public constructor or deserialization path. Only complete signature and claim validation may create it.
- OAuth2 and OIDC share one OAuth2 request/client-authentication implementation. Do not add provider-specific token exchange copies.
- Provider kinds, fixed endpoints, profiles, Microsoft tenant policy and product-visible errors belong to `aster_forge_external_auth`, not here.

## Security Constraints

- Verification algorithms are a static allow-list; never add `none`, HMAC with JWKS keys, algorithm guessing or fallback.
- Verify the compact JWS signature before decoding or exposing payload claims. Discovery/JWKS responses are bounded, strict JSON and fail closed.
- Unknown `kid` may force one rotation refresh; concurrent refreshes coalesce and a failed/expired refresh never falls back to stale keys.
- Token wall time comes only from the injected `aster_forge_utils::time::TimeSource`. JWKS TTL and HTTP limits use monotonic time.
- `client_secret_basic` percent-encodes credentials before Basic base64 as RFC 6749 requires. Never retry a failed request with another authentication method or put credentials in logs/URLs.
- Do not retain old public names or compatibility aliases unless a product boundary requires them.

## Testing

```bash
cargo test -p aster_forge_oauth --features oauth2,oidc
cargo clippy -p aster_forge_oauth --all-targets --all-features -- -D warnings
```

Every validation rule needs an independent negative test. The `testing` feature exposes only strict-parser boolean entry points for the six fuzz targets under `fuzz/`; it must not expose signing or verification bypasses.
