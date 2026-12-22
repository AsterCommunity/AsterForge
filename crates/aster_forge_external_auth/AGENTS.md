# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_external_auth`. See [`../../docs/src/content/docs/crates/aster_forge_external_auth.md`](../../docs/src/content/docs/crates/aster_forge_external_auth.md) for provider contracts, features, profile trust semantics, and the product integration boundary.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/provider/driver.rs`, `src/provider/kind.rs`, `src/flow.rs`, the target provider, the registry, and `tests/registry.rs`.
- Shape (RFC 0004): a crate with several domains. The public paths are the domain modules `provider` (kinds, options, the driver trait, the registry; `provider::normalize`; the built-in drivers as feature-gated submodules `provider::{oidc, oauth2, github, google, microsoft, qq}`, RFC 0004 rule 3), `flow` (the values a sign-in passes to and from a driver, and how much its claims vouch for an address: `Evidence`, `Authority`). Their other files are private and re-exported by the domain module; the root keeps only the crate-wide error types.
- Provider protocols and endpoints can drift. Check official provider, OIDC, or OAuth specifications before implementation, and keep product account-binding logic out of this crate.

## Ownership Boundaries

- This crate owns the provider-neutral driver, OIDC and OAuth2 mechanics, built-in connectors, registry, configuration normalization, and generic profile and result types.
- Protocol only (#230): no tables, no sign-in decisions, no dependency on `aster_forge_auth`. The sign-in kernel and its tables (identities, login and pending flows, domain `com.astercosm.forge.external_auth`) are `aster_forge_auth`'s `external` feature. A claim the kernel trusts (`ExternalAuthProfile::tenant`, `domain_owner_verified`) is crate-private here and set only by a built-in driver.
- Products own provider tables and migrations, credential encryption, local-user creation, sessions, audit, callback routes, return-URL policy, and final error text.
- The `sea-orm` feature adds persistence mappings for stable kinds and protocols only; it does not take ownership of product entities.

## Change Constraints

- Keep explicit validation boundaries for state, PKCE/verifiers, nonce, return paths, issuers and endpoints, and outbound HTTP failures.
- A provider profile's `email_verification` is a trust contract. Set it to `EmailVerification::Verified` only when the upstream provider supplies evidence the product can rely on, not merely because an email field exists.
- Provider kind and protocol wire and DB string values are compatibility contracts. Adding a connector requires checking its feature, descriptor, registry entry, and round-trip behavior together.
- The default registry exposes only connectors enabled by features. Consumer code injects a product-specific User-Agent.
- Shared errors must remain classifiable. Do not include access tokens, client secrets, raw callbacks, or sensitive provider responses in Display output or logs.
- `microsoft.rs` reads the Microsoft-specific claims (`tid`, `idp`, `acct`, `xms_edov`) from `JsonWebToken`'s `Display` (`{signing_input}.{signature}` in openidconnect 4.1) and parses the second segment as JSON. That is an internal-shape dependency (A07-N2): on every `openidconnect` upgrade, re-check its `JsonWebToken` `Display`/`serialize` shape and run the Microsoft tests (`a_token_reports_the_tenant_that_issued_it`, `only_a_member_with_a_verified_domain_vouches`, `a_trusted_tenant_vouches_only_for_its_own_tokens`). If the shape changes, `tenant` and `domain_owner_verified` silently become `None` (fail closed: trusted-tenant authority stops); update `verified_payload` and record the upgrade in the CHANGELOG.

## Validation

```bash
cargo test -p aster_forge_external_auth --no-default-features
cargo test -p aster_forge_external_auth
cargo test -p aster_forge_external_auth --all-features
cargo clippy -p aster_forge_external_auth --all-targets --all-features -- -D warnings
```

For each provider, cover feature presence, missing fields, option parsing, state/nonce/PKCE, profile normalization, verified-email semantics, and secret redaction.
