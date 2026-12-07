# aster_forge_audit

Shared audit runtime integration for Aster services.

Product crates own audit actions, detail schemas, authorization rules and
operator-facing presentation. Forge owns the runtime lifecycle contract shared
by Aster products: record a best-effort server shutdown audit event after the
components the product names (for example the mail outbox drain), then stop/join
the caller-owned audit writer before database handles close. This crate also owns
the `aster_forge_audit_logs` table: its store, its Forge migrations and the
buffered database writer.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.7`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_audit = "=0.1.0-alpha.7"
```

## Features

Default features: none.

Available features:

- `store`: the `aster_forge_audit_logs` table through `AuditLogStore` (built from a verified `ForgeReady`), the buffered `AuditWriter`, including private recovery-file preservation, and the streaming, formula-safe CSV export `AuditLogStore::export_csv`. It selects no database TLS backend; the product selects one on `aster_forge_db`.
- `migrations`: implies `store`; the domain's Forge migration set `migrations()` and the legacy-table import `legacy`.
- `database-container-tests`: test-only PostgreSQL and MySQL tests.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_audit)
- [Rust API reference](https://docs.rs/aster_forge_audit/0.1.0-alpha.7)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
