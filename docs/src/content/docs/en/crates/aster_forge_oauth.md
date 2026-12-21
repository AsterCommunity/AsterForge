---
title: "aster_forge_oauth"
---

> API reference: [docs.rs/aster_forge_oauth](https://docs.rs/aster_forge_oauth).

`aster_forge_oauth` owns Forge's OAuth 2.0 and OpenID Connect Authorization Code client mechanics: request construction, PKCE, client authentication, Discovery, JWKS caching, JOSE parsing and typed ID-token validation. Provider kinds, fixed endpoints, profiles, product errors and account linking remain above this crate.

## Boundary

- The public domains are `oauth2` and `oidc`. JOSE, JWK and Discovery parsers and cache policy are private.
- OAuth2 explicitly supports `client_secret_basic`, `client_secret_post` and public clients. It never guesses or retries another authentication method after a failed response.
- `VerifiedIdToken` has no public constructor. It can only be produced after signature verification and all mandatory time, issuer, audience, azp, nonce and `at_hash` checks pass.
- Generic OIDC uses byte-exact issuer matching. A provider adapter may implement `IssuerPolicy` for its own policy, such as Microsoft multi-tenant issuers, without weakening generic OIDC.
- Microsoft `tid`, `idp`, `acct` and `xms_edov` values are read only from `VerifiedIdToken`. The Microsoft adapter still decides email trust.

## Algorithms and protocol state

The static allow-list is RS256, PS256, ES256, ES384 and EdDSA (Ed25519 only). `none`, HMAC, unknown algorithms and other curves are rejected. Verification goes through `aster_forge_crypto::SignatureVerifier` to aws-lc-rs; ECDSA uses JOSE fixed-width signatures and PS256 uses fixed parameters.

Discovery and JWKS use `aster_forge_http`, finite timeouts, strict body bounds and duplicate-rejecting JSON parsing. JWKS caches belong to `OidcRuntime`, not global state. An unknown `kid` gets at most one cooldown-limited rotation refresh, concurrent refreshes are coalesced, and expired or failed refreshes fail closed. Without `kid`, exactly one compatible key must remain.

Loopback and private IP endpoints are accepted only when the configured issuer itself is local. Pinning resolved addresses remains the responsibility of the injected HTTP outbound policy.

ID-token wall time comes from an injected `aster_forge_utils::time::TimeSource`. The default clock skew is 60 seconds and the maximum `iat` age is 24 hours. JWKS TTL and HTTP timeouts use monotonic time.

Enable `oauth2` for generic OAuth2 plus random/SHA-256 support and `oidc` for OIDC plus SHA-384, signature verification and secure randomness. Only OIDC pulls aws-lc-rs.

The built-in OIDC driver keeps its existing default (Basic with a secret, Public Client without one). Providers that only accept `client_secret_post` can opt in with `OidcProviderDriver::with_client_authentication(ClientSecretPost)`; a failed request is never retried with another method.

Products retain one-time state/nonce storage, browser binding, callback routes, local account linking, sessions, audit, credential encryption and final error text. Forge does not implement a provider server, implicit/hybrid flows, encrypted ID tokens or dynamic client registration.
