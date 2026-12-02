# `{{crate_name}}_migration`

This crate owns the database migration chain for the generated service.

## Forge Tables

The Forge-owned infrastructure tables used by the generated runtime components come from
`aster_forge_db_migration::forge_migrations()`, registered as the last line of
`Migrator::migrations()`:

- `runtime_leases`
- `scheduled_tasks` (feature `scheduled-task`)
- `system_config` (feature `system-config`)
- `mail_outbox` (feature `mail-outbox`)
- `audit_logs` (feature `audit-log`)

Upgrading Forge brings later schema changes to these tables along as new entries of that list.
Keep the enabled features once their migrations have run.

## Product Tables

Product-specific tables belong in this crate, as new migration modules registered **before** the
Forge list. Product migrations never depend on a Forge-owned table (no foreign key to it, no DDL on
it, no data backfill into it): on a fresh database every product migration runs before any Forge
entry.

Typical flow:

1. Create a new file under `src/`, for example `m20260627_000001_product_schema.rs`.
2. Declare it in `src/lib.rs`.
3. Register it in `Migrator::migrations()` before `migrations.extend(forge_migrations())`.
4. Keep product entities, repositories, permissions, and API semantics in the product crate.

Do not edit an applied migration in a real deployment. Add a new migration module for later schema
changes.

## Commands

Run all pending migrations. Export `DATABASE_URL` (and `DATABASE_SCHEMA` for a non-default
PostgreSQL schema) or pass `-u` / `-s`; the locked `up` reads no `.env` file. Every form of `up`
takes the same cross-process migration lock as service startup and then verifies the Forge entries,
so it is safe while instances start; `up -n` is refused because the locked runner applies every
pending migration:

```bash
cargo run -p {{crate_name}}_migration -- up
```

Check migration status:

```bash
cargo run -p {{crate_name}}_migration -- status
```

Rebuild a local development database from scratch:

```bash
cargo run -p {{crate_name}}_migration -- fresh
```

`status`, `fresh` and the other subcommands (`down`, `refresh`, `reset`) are passed to the `SeaORM`
CLI unchanged and keep its configuration behaviour, including reading a `.env` file. They do not
take the lock and are for local development only. `down` undoes the most recently applied
migrations first, and those are the Forge entries at the end of the list (the runtime lease
generation entry drops its column), not your product migrations; prefer `fresh` locally and a new
forward migration in deployments.

## Runtime Startup

The generated service calls `{{crate_name}}_migration::run(...)` during database preparation. It
runs pending migrations under the cross-process migration lock (`MIGRATION_LOCK_NAMESPACE`, a
persistent deployment contract) and then fails startup if a Forge migration is not registered or
not applied. Tests use the same call.

Production deployments may still run this migration crate explicitly in release pipelines before
starting the service. Rolling a binary back across an applied Forge migration fails startup; the
Forge changelog lists every release that adds one under **Migrations**.
