# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_oauth`.

## Ownership Boundaries

- The only production public domains are `oauth2` and `oidc`. JOSE/JWK/Discovery parsing, JWKS cache state and claim validation stay private.
- `oidc::VerifiedIdToken` has no public constructor or deserialization path. Only complete signature and claim validation may create it.
- `oidc::VerifiedUserInfo` has no public constructor or deserialization path. Only `OidcClient::fetch_userinfo` may create it, after a strict response and exact subject match against an already verified ID token. Built-in OIDC, Google and Microsoft Drivers continue to build profiles from the verified ID token only; UserInfo is an explicit caller action.
- OAuth2 and OIDC share one OAuth2 request/client-authentication implementation. Do not add provider-specific token exchange copies.
- Provider kinds, fixed endpoints, profiles, Microsoft tenant policy and product-visible errors belong to `aster_forge_external_auth`, not here.

## Security Constraints

- Verification algorithms are a static allow-list; never add `none`, HMAC with JWKS keys, algorithm guessing or fallback.
- Verify the compact JWS signature before decoding or exposing payload claims. Discovery/JWKS responses are bounded, strict JSON and fail closed.
- JWKS cache keys include configured issuer, advertised issuer, client ID and `jwks_uri`. Keep at most 64 scopes and evict one entry rather than clearing the cache; cap global in-flight fetches at 8. One async lock per scope coalesces refreshes. A cancelled fetch must not consume the retry cooldown.
- Honor `Cache-Control: max-age` only within 60 seconds to 24 hours; default to one hour when absent. `no-store` and `no-cache` must not be reused across requests. Unknown `kid` may force one cooldown-limited rotation refresh; failed or expired entries never fall back to stale keys.
- Token wall time comes only from the injected `aster_forge_utils::time::TimeSource`. JWKS TTL uses `std::time::Instant`, and HTTP limits use monotonic time.
- Local Endpoint rejection covers loopback, private, link-local, CGNAT, `0/8`, documentation, benchmark, reserved, IPv4-compatible and mapped IPv6, and NAT64 forms. DNS resolution remains an outbound HTTP policy responsibility; a resolved-address SSRF bypass is a known Medium until that policy pins checked addresses.
- `client_secret_basic` percent-encodes credentials before Basic base64 as RFC 6749 requires. Never retry a failed request with another authentication method or put credentials in logs/URLs.
- Do not retain old public names or compatibility aliases unless a product boundary requires them.

## Testing

```bash
cargo test -p aster_forge_oauth --features oauth2,oidc
cargo clippy -p aster_forge_oauth --all-targets --all-features -- -D warnings
```

Every validation rule needs an independent negative test. Cache scope, cache-control, no-store, concurrent coalescing, cancellation and resource boundaries need regression tests alongside JOSE, JWKS and Claim rules. The `test-support` feature exposes only strict-parser boolean entry points for the six fuzz targets under `fuzz/`; it must not expose signing or verification bypasses.
