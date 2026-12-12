# `{{crate_name}}_migration`

This crate owns the database migration chain for the generated service.

## Forge Tables

Forge creates the infrastructure tables used by the generated runtime components from the
migration sets this crate extends in `forge_migrations()` (one per domain, named by its
reverse-DNS domain), and records them as `<domain>/<entry>` in its own history table,
`aster_forge_migrations`:

- `aster_forge_runtime_leases` (`aster_forge_runtime::migrations()`, feature `migrations`)
- `aster_forge_scheduled_tasks`, `aster_forge_tasks` and `aster_forge_task_lanes` (`aster_forge_tasks::migrations()`, feature `migrations`)
- `aster_forge_system_config` (`aster_forge_config::system::migrations()`, feature `migrations`)
- `aster_forge_mail_outbox` (`aster_forge_mail::migrations()`, feature `migrations`)
- `aster_forge_audit_logs` (`aster_forge_audit::migrations()`, feature `migrations` of
  `aster_forge_audit`, which owns the table)

They are not part of `Migrator::migrations()`. Upgrading Forge brings later changes to these
tables as new Forge entries. Keep every extended domain once its migrations have run: a history
with entries this build does not know is refused at startup. `run` returns the verified
`ForgeReady` that Forge stores are built from; it carries the process's `Clock` passed to `run`.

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

The other subcommands are passed to the `SeaORM` CLI unchanged and keep its configuration
behaviour, including reading a `.env` file. They do not take the lock and are for local development
only; prefer a new forward migration in deployments.

- `down`, `refresh` and `reset` act on this crate's migrations only, not Forge's.
- `fresh` drops **every** table in the database, the Forge tables and `aster_forge_migrations`
  included, and then reapplies this crate's migrations only. Run `up` right after it to recreate
  the Forge tables. A migration of this crate that uses a Forge store fails during `fresh` itself,
  so for a full rebuild prefer recreating the database and running `up`, as above.

## Runtime Startup

The generated service calls `{{crate_name}}_migration::run(...)` during database preparation. It
runs the pending Forge migrations, then this crate's, under the cross-process migration lock
(`MIGRATION_LOCK_NAMESPACE`, a persistent deployment contract), and fails startup if a Forge
migration is not applied or the Forge history comes from another release line. Tests use the same call.

Production deployments may still run this migration crate explicitly in release pipelines before
starting the service. Rolling a binary back across an applied Forge migration fails startup; the
Forge changelog lists every release that adds one under **Migrations**.
