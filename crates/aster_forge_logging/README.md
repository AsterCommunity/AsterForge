# aster_forge_logging

The logging facade, outputs and `LoggingConfig` for Aster services.

This crate is the only logging API Forge crates use: five level macros with structured fields, spans
for units of work, a redacting `Sensitive<T>` and shared field names, with field names on the
redaction denylist, aliases of the shared names and placeholders in messages refused at compile
time. A product installs it once from its `[logging]` section: one level filter (`RUST_LOG` replaces
it), and text or JSON output to the console or a rotating file (feature `fmt`, default), or
forwarding to a `log::Log` such as `fast_log` (feature `log`). Startup fails on an invalid section,
an invalid `RUST_LOG` or a file that cannot be opened.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

```toml
[dependencies]
aster_forge_logging = "=0.1.0-alpha.3"
```

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_logging)
- [Rust API reference](https://docs.rs/aster_forge_logging/0.1.0-alpha.3)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
