# aster_forge_mail

Shared mail infrastructure helpers for Aster services.

This crate intentionally does not own product templates, recipients, audit
records, user context or SMTP configuration keys. With feature `store` it owns
the shared mail outbox table and its dispatcher, `MailOutboxConsumer`: a task
consumer that products run with `aster_forge_tasks::BackgroundTaskComponent::consumer`, sending
up to a bounded number of mails at once, woken when a mail is enqueued, with
idle backoff between polls; the product gives it a `MailOutboxHandler` for
rendering, delivery and audits. It also provides a product-neutral
template registry and placeholder rendering helpers for services that own
their own template codes and payloads.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.4`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_mail = "=0.1.0-alpha.4"
```

## Features

Default features: none.

Available features: `database-container-tests`, `migrations`, `openapi`, `runtime-component`, `store`. Select features according to the integration documentation.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_mail)
- [Rust API reference](https://docs.rs/aster_forge_mail/0.1.0-alpha.4)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
