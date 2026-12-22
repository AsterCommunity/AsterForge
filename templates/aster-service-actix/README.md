# {{project-name}}

This service was generated from the AsterForge `aster-service-actix` template.

## Resources

- AsterForge project: [AsterCommunity/AsterForge](https://github.com/AsterCommunity/AsterForge)
- AsterForge documentation: [forge.docs.astercosm.com](https://forge.docs.astercosm.com/)
- AsterForge crates and their API documentation on docs.rs: [forge.docs.astercosm.com/crates](https://forge.docs.astercosm.com/crates/)
- New project integration guide: [forge.docs.astercosm.com/guide/new-project-integration](https://forge.docs.astercosm.com/guide/new-project-integration)

## First Run

```bash
cargo check
cargo run
```

Debug and test builds use an isolated frontend fallback under Cargo's `OUT_DIR` when
`frontend-panel/dist` is missing, so a backend-only build does not write generated assets into the
source tree. Release builds require a real frontend bundle:

```bash
cd frontend-panel
bun install --frozen-lockfile
bun run build
cd ..
cargo build --release
```

The build script accepts an explicit single-line `ASTER_BUILD_TIME`; when it is unset, the script
uses the current UTC time. Embedded assets are selected through the build-time
`ASTER_FRONTEND_DIST_DIR` value rather than a source-tree-only path.

The generated service starts an Actix HTTP server and registers the standard Forge runtime
components:

- HTTP service component.
- Background task shutdown component.
- Mail outbox shutdown component.
- Audit lifecycle component.
- Database shutdown and health component.
- Product-owned `{{crate_name}}_migration` crate with Forge-owned infrastructure tables.
- Optional Prometheus metrics export when the `metrics` feature is enabled.
- Debug allocation tracking by default and jemalloc feature flags for production tuning.
- Debug OpenAPI document and Swagger UI when the `openapi` feature is enabled.

Runtime display names use Cargo package metadata. Rename the generated package in `Cargo.toml`
when the service name should change; the template reads `env!("CARGO_PKG_NAME")` instead of
keeping a separate service-name placeholder.

The generated `rust-toolchain.toml` installs Rust 1.95 with `rustfmt`, `clippy`, and
`llvm-tools-preview`. The development profile keeps workspace code at O0 with high codegen
parallelism while compiling third-party dependencies at O1, matching AsterDrive's local feedback
profile.

## Configuration

The generated service looks for static configuration at `data/config.toml` by default. Override the
path with `ASTER_CONFIG=/path/to/config.toml`.

If no configuration file exists, the service writes `data/config.toml` with the defaults selected
during `cargo generate`, then loads that file. Copy or edit `config.example.toml` when the service
needs deployment-specific values.
The default data layout matches AsterDrive and AsterYggdrasil:

- `data/config.toml`
- `data/{{project-name}}.db`
- `data/.tmp`

Startup creates the parent directories for the configured temp directory and SQLite database. A
file output under `[[logging.outputs]]` creates its own directory, and logging refuses to start
when the file cannot be opened.

Relative filesystem paths and relative `sqlite://` database paths in `data/config.toml` are
resolved from the configuration file directory. For example, `sqlite://service.db?mode=rwc` in
`data/config.toml` points to `data/service.db`.

## Template Parameters

The generator only asks for values that are useful at project creation time:

- `package_description`: Cargo package and container image description.
- `server_port`: Local HTTP bind port.

Server host/workers/temp dir, database pool/retry settings, cache, config sync, and logging use
conservative defaults in the generated configuration. Override them in `data/config.toml` or with
`ASTER__...` environment variables when deploying.

## Product Boundaries

Keep these in this product repository:

- Product API routes and DTOs.
- Product permissions and user-facing error mapping.
- Product entities and migrations.
- Product audit action/detail/presentation types.
- Product task kind, payload, result, and execution body.
- Product mail payloads, template rendering, URLs, and audit hooks.

Use Forge for reusable mechanics:

- `AsterRuntime` lifecycle and component graph.
- Database handles, migration schema builders, shared infrastructure stores, and shutdown.
- Background task runtime/shutdown mechanics.
- Mail outbox dispatch and DB-backed state machine.
- Audit lifecycle component and shared audit log store.
- Cache/config/middleware/metrics/panic helpers.

## Migrations

The generated workspace includes `crates/{{crate_name}}_migration`. The first migration creates
Forge-owned infrastructure tables for runtime leases, scheduled tasks, system config, mail outbox,
and audit logs. Product tables should be added as new migration modules in that crate. Run its CLI
with `cargo run -p {{crate_name}}_migration -- <command>`.

## OpenAPI

The template uses Utoipa 6 and Swagger UI 10, matching Forge's schema traits. Keep these
dependencies on compatible major versions; Utoipa 5 schemas cannot be used by Utoipa 6.
Generated documents retain OpenAPI 3.1.0 by default.

OpenAPI generation follows the same debug-only pattern used by Aster services:

```bash
cargo run --features openapi
cargo test --features openapi --test generate_openapi
```

When enabled in a debug build, the service exposes:

- `/api-docs/openapi.json`
- `/swagger-ui/`

The OpenAPI generation test writes the tracked `frontend-panel/generated/openapi.json`. Refresh
both tracked artifacts after API changes:

```bash
cargo test --features openapi --test generate_openapi
cd frontend-panel
bun run generate-api
```

The generated SDK is written to `frontend-panel/src/types/api.generated.ts`; application code
imports the stable wrapper from `frontend-panel/src/types/api.ts`.

Frontend type checking uses the stable TypeScript 7 `tsc` CLI. The generated `bunfig.toml` enforces
a 24-hour minimum package release age, so normal Bun installs and updates avoid same-day releases.

Add product route annotations with `aster_forge_api_docs_macros::path(...)`, then register those
handlers and schemas in `src/api/openapi.rs`. Release builds do not expand the route annotations
unless the product intentionally changes that policy.

## Metrics and Allocator

Prometheus metrics are available when the `metrics` feature is enabled:

```bash
cargo run --features metrics
```

The service then exposes `/health/metrics` through `aster_forge_observability::actix` once
`observability.prometheus.enabled = true` is configured (off by default, like Aster products). Setting
`[observability.prometheus.basic_auth]` protects the route with
`aster_forge_middleware::metrics_auth::actix::MetricsBasicAuthMiddleware`; the checker is built
once per process in `runtime::metrics::create_metrics_auth`, registered as app data by the HTTP
component, and health probes stay unauthenticated. Forge records
low-cardinality HTTP, database, health, background task, external-operation, allocator heap,
process RSS, CPU, and uptime metrics through shared recorder traits.

Allocator behavior follows the Aster service pattern:

- Debug builds without `jemalloc` use `aster_forge_alloc::TrackingAlloc`.
- `--features jemalloc` enables `tikv-jemallocator`.
- `--features jemalloc-stats` enables jemalloc allocator stats.
- `--features jemalloc-profiling` enables jemalloc profiling support.

## Health Checks

The template exposes:

- `/api/v1/*`: versioned product API scope. Unknown API paths return a JSON
  `endpoint_not_found` response instead of the frontend SPA fallback.
- `/health`: lightweight liveness response.
- `/health/ready`: database, cache and log-sink readiness check. The entrypoint passes the
  `LoggingGuard::sink_health()` counters into `AppState`; any dropped log line or refused write
  reports the `logging` component as degraded and the route answers 503.
- `/health/metrics`: Prometheus text export when the `metrics` feature is enabled.

## CI and Container Image

The generated project includes:

- `.github/workflows/rust.yml`: AsterDrive-aligned format/clippy, OpenAPI and TypeScript SDK drift,
  coverage summary/artifact, and PostgreSQL/MySQL integration jobs.
- `.github/workflows/audit.yml`: dependency-change, scheduled, and manual `cargo audit -D warnings`.
- `.github/workflows/docker-image.yml`: GHCR image publishing for default and `metrics` variants.

The backend integration matrix uses reusable testcontainers and runs the Forge foundation
`{{crate_name}}_migration` against PostgreSQL and MySQL. Docker must be available when running those tests locally
with `ASTER_TEST_DATABASE_BACKEND=postgres` or `mysql`.

Build the container image with:

```bash
docker build -t {{project-name}} .
```

By default the image builds with `CARGO_FEATURES=metrics`, matching the AsterDrive and
AsterYggdrasil container profile. Override it when needed:

```bash
docker build --build-arg CARGO_FEATURES=metrics,openapi -t {{project-name}} .
```

Run the generated compose file:

```bash
docker compose up --build
```

Mount `/data` for persistent runtime files. The image sets:

- `ASTER__SERVER__HOST=0.0.0.0`

The image healthcheck probes `/health/ready`.

## Local Forge Development

The workspace owns all registry versions, Git sources, and path dependencies. Member manifests
inherit them with `workspace = true` and add only consumer-specific features. Forge dependencies
therefore share one source declaration and resolve to one Git revision in `Cargo.lock`:

```toml
[workspace.dependencies]
aster_forge_runtime = { git = "https://github.com/AsterCommunity/AsterForge", package = "aster_forge_runtime" }

[dependencies]
aster_forge_runtime.workspace = true
```

When working on Forge and a generated product on the same machine, temporarily replace those Git
dependencies with local `path = "../AsterForge/crates/..."` entries or a `[patch]` section in the
generated product. Keep the generated product's public shape the same: product code should call
Forge APIs directly unless an adapter adds product error mapping, config injection, audit, metrics,
or permissions.
