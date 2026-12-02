# `{{crate_name}}_migration`

This crate owns the database migration chain for the generated service.

## Forge Tables

Forge creates the infrastructure tables used by the generated runtime components with its own
migrator, `aster_forge_db_migration::ForgeMigrator`, and records them in its own history table,
`aster_forge_migrations`:

- `aster_forge_runtime_leases`
- `aster_forge_scheduled_tasks` (feature `scheduled-task`)
- `aster_forge_system_config` (feature `system-config`)
- `aster_forge_mail_outbox` (feature `mail-outbox`)
- `aster_forge_audit_logs` (feature `audit-log`)

They are not part of `Migrator::migrations()`. Upgrading Forge brings later changes to these
tables as new Forge entries. Keep the enabled features once their migrations have run: a history
with entries this build does not know is refused at startup.

## Product Tables

Product-specific tables belong in this crate, as new migration modules in
`Migrator::migrations()`. They run after the Forge migrations, so they may rely on the Forge
tables existing, but use them only through Forge's APIs: no foreign key to them, no DDL on them,
no direct writes.

Typical flow:

1. Create a new file under `src/`, for example `m20260627_000001_product_schema.rs`.
2. Declare it in `src/lib.rs`.
3. Append it to `Migrator::migrations()`.
4. Keep product entities, repositories, permissions, and API semantics in the product crate.

Do not edit an applied migration in a real deployment. Add a new migration module for later schema
changes.

## Commands

Run all pending migrations. Export `DATABASE_URL` (and `DATABASE_SCHEMA` for a non-default
PostgreSQL schema) or pass `-u` / `-s`; `up` and `status` read no `.env` file. Every form of `up`
runs the Forge migrations, then this crate's, under the same cross-process migration lock as
service startup, and then verifies the Forge entries, so it is safe while instances start; `up -n`
is refused because the locked runner applies every pending migration:

```bash
cargo run -p {{crate_name}}_migration -- up
```

Check migration status (both histories: `aster_forge_migrations`, then `seaql_migrations`):

```bash
cargo run -p {{crate_name}}_migration -- status
```

To rebuild a local development database, drop and recreate the (empty) database, then run `up`:
it creates the Forge tables first and then this crate's, the same as on a new deployment.

The other subcommands (`fresh`, `down`, `refresh`, `reset`) are passed to the `SeaORM` CLI
unchanged and keep its configuration behaviour, including reading a `.env` file. They do not take
the lock, act on this crate's migrations only (not Forge's), and are for local development only.
Prefer a new forward migration in deployments.

## Runtime Startup

The generated service calls `{{crate_name}}_migration::run(...)` during database preparation. It
runs the pending Forge migrations, then this crate's, under the cross-process migration lock
(`MIGRATION_LOCK_NAMESPACE`, a persistent deployment contract), and fails startup if a Forge
migration is not applied or the Forge history comes from another release line. Tests use the same call.

Production deployments may still run this migration crate explicitly in release pipelines before
starting the service. Rolling a binary back across an applied Forge migration fails startup; the
Forge changelog lists every release that adds one under **Migrations**.
