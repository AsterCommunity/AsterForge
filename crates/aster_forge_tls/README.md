# aster_forge_tls

The product-wide rustls crypto provider of Aster services, and their shared `TlsNotCompiled` error.

Each driver crate (`aster_forge_http`, `aster_forge_mail`, `aster_forge_db`, `aster_forge_redis`) chooses its own TLS backend at compile time: at most one of `rustls-aws-lc-rs`, `rustls-ring` or `native-tls` per crate, and different crates may choose differently (the database on rustls, mail on native TLS). What must be the same across the product is the rustls crypto provider: each driver crate's `rustls-aws-lc-rs` enables `aws-lc-rs` here and `rustls-ring` enables `ring`, so two providers in one product fail to compile. aws-lc-rs is recommended; ring is supported for compatibility.

Nothing is installed at run time: rustls derives its process default from its features, and this crate checks at compile time that rustls was built with exactly the chosen provider, even when a third-party dependency enables rustls directly. rustls's `custom-provider` feature is not supported.

See the [crate guide](https://forge.docs.astercosm.com/crates/aster_forge_tls/) and RFC 0003.
