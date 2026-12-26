# aster_forge_captcha

Feature-gated captcha provider drivers for Aster services.

This crate holds the protocol and the provider drivers only: a server-rendered image challenge
(`image`) and a widget-token verifier (`turnstile`), the two shapes a captcha kernel drives. It
owns no cache, no clock, no tables and no policy; the challenge kernel lives in
`aster_forge_auth`'s `captcha` feature.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

```toml
[dependencies]
aster_forge_captcha = { git = "https://github.com/AsterCommunity/AsterForge", features = ["image"] }
```

## Features

Default features: none. Available: `image` (`providers::image`, the `captcha-rs` renderer),
`turnstile` (`providers::turnstile`, Cloudflare Turnstile verification). The crate names no TLS backend: a product selects one on
`aster_forge_http`.

## Documentation

- [Crate guide and ownership boundary](https://forge.docs.astercosm.com/crates/aster_forge_captcha)

## License

Licensed under MIT OR Apache-2.0.
