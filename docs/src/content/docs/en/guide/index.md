---
title: "AsterForge Guide"
---

AsterForge is the shared runtime foundation and infrastructure kernel for Aster services. It collects product-neutral Rust crates for lifecycle management, runtime components, Forge-owned tables and their stores, background task mechanics, mail outbox dispatch, audit log mechanics, config sync, cache backends, middleware, and validation.

Forge does not own product business semantics. Product repositories still own API routes, permissions, business entities, migrations, audit action/detail schemas, presentation, task payload/result types, and product-specific repositories. Forge owns the reusable mechanics that should not diverge between Aster products.

Forge's own tables (`aster_forge_*`) belong to the domain crates that own them ([RFC 0001](/en/rfcs/0001-crate-layers-and-domain-owned-tables/)). Each such crate ships its table's migration set (`aster_forge_audit::migrations()`, `aster_forge_mail::migrations()`, …). At startup the product lists the domains it uses with `ForgeMigrations::new().extend(...)` and passes them to `aster_forge_db_migration::run_product_migrations`, which, under the migration lock, runs those Forge entries, then the product's own `Migrator`, then verifies the Forge history; after the run commits and the lock is released it checks every table and column of each extended domain and returns the `ForgeReady` proof the stores are built from. The product reaches those tables only through the owning crate's store: it does not create them, add migrations for them or write SQL against them. `aster_forge_db` and `aster_forge_db_migration` own no tables.

New services should aim for a thin entrypoint:

```rust
aster_forge_runtime::AsterRuntime::builder()
    .component(http_component(...))
    .component(DatabaseRuntimeComponent::new(db_handles, &[..]))
    .component(BackgroundTaskComponent::new(..).spawn(..).consumer(..))
    .component(mail_consumer.component(config, &[BACKGROUND_TASKS_COMPONENT]))
    .component(AuditComponent::new(writer, &[..], state, lifecycle_entry))
    .run()
    .await?;
```

The Chinese crate pages are the complete reference for now:

- [Integration principles](/guide/integration-principles/)
- [Reference projects](/en/guide/reference-projects/)
- [Crate overview](/en/crates/)
