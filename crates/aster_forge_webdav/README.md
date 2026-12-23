# aster_forge_webdav

Product-neutral `WebDAV` protocol engine contracts for Aster services.

This crate owns `WebDAV` paths, request parsing, protocol preconditions, backend ports,
response models, and the values that describe a finished operation. Product repositories own
authentication, authorization, workspace scope, persistence, storage policy, quota, and audit
semantics.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.4`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_webdav = "=0.1.0-alpha.4"
```

## Features

Default features: none.

Available features: `actix`, `axum`. Select features according to the integration documentation.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_webdav)
- [Rust API reference](https://docs.rs/aster_forge_webdav/0.1.0-alpha.4)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
