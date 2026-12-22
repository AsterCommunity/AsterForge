# aster_forge_external_auth

Feature-gated external authentication provider drivers for Aster services.

This crate contains the provider-neutral external authentication contract plus reusable
implementations for `OpenID` Connect, generic `OAuth2`, and selected fixed-endpoint providers. It
deliberately avoids application database models, account entities, and HTTP handler concerns:
product crates map their stored provider rows into `ExternalAuthProviderConfig` and map
`ExternalAuthError` into their own API error type. Built-in connectors are controlled by Cargo
features so each backend can compile only the providers it supports. The default feature set
enables `oidc` and generic `oauth2`; dedicated connectors such as `github`, `google`,
`microsoft`, and `qq` must be enabled explicitly.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-beta.1`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_external_auth = { git = "https://github.com/AsterCommunity/AsterForge" }
```

## Features

Default features: `oidc`, `oauth2`.

Available features: `github`, `google`, `microsoft`, `migrations`, `oauth2`, `oidc`, `openapi`, `qq`, `sea-orm`, `store`. `store` and `migrations` add the external identity and sign-in flow tables this crate owns. Select features according to the integration documentation.

The provider adapters delegate generic OAuth 2.0 and OpenID Connect mechanics to
[`aster_forge_oauth`](https://forge.docs.astercosm.com/crates/aster_forge_oauth). Provider kinds,
fixed endpoints, Google/Microsoft policies, profile trust and the public error classification stay
here. This crate chooses no TLS backend: connectors use the one the product compiles into
`aster_forge_http` (RFC 0003), while ID-token verification uses the AWS-LC facade in
`aster_forge_crypto`.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_external_auth)
- [Rust API reference](https://docs.rs/aster_forge_external_auth/0.1.0-beta.1)

This is a beta release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
