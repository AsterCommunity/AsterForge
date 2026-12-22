# aster_forge_tls

The product-wide rustls crypto provider of Aster services, and their shared `TlsNotCompiled` error.

Each driver crate (`aster_forge_http`, `aster_forge_mail`, `aster_forge_db`, `aster_forge_redis`) chooses its own TLS backend at compile time: at most one of `rustls-aws-lc-rs` or `native-tls` per crate, and different crates may choose differently (the database on rustls, mail on native TLS). The rustls crypto provider is the same across the product, and it is aws-lc-rs: each driver crate's `rustls-aws-lc-rs` enables `aws-lc-rs` here. Forge supports no other provider; ring support was removed on 2026-12-08, after rustls 0.23.48 deprecated its ring provider for lacking post-quantum key exchange.

Nothing is installed at run time: rustls derives its process default from its features, and this crate checks at compile time that rustls was built with aws-lc-rs alone, even when a third-party dependency enables rustls directly. rustls's `custom-provider` feature is not supported: it disables that derivation and is an empty feature with no compile-time marker the probe can see, so a dependency enabling it makes the first `rustls::ClientConfig::builder()` (redis-rs) panic at run time. Detect it with `cargo tree -e features -i rustls` looking for `rustls feature "custom-provider"`.

See the [crate guide](https://forge.docs.astercosm.com/crates/aster_forge_tls/) and RFC 0003.
