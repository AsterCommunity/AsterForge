# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_test`. See [`../../docs/src/content/docs/crates/aster_forge_test.md`](../../docs/src/content/docs/crates/aster_forge_test.md) for the shared-service design, per-resource state, cancellation points and cleanup contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the target helper, and the crate documentation. For container changes, also inspect a real consumer integration test.
- Test support may fail fast, but first confirm that a failure means the test environment is broken rather than representing product behavior that a test should assert.

## Ownership Boundaries

- This crate owns cross-product test infrastructure: isolated temporary directories, SQLite fixtures, shared service containers (PostgreSQL, MySQL, Redis, Mailpit), per-test databases, Redis namespaces and Mailpit mailboxes, fingerprint-addressed schema templates, real subprocesses, and readiness waiting.
- Products own their migrations (run inside the template build callback through `aster_forge_db_migration::run_product_migrations`), seeds, business assertions, the schema fingerprint, key semantics inside their namespace, and CI service orchestration.
- Production crates must not depend on this crate. It belongs only in dev-dependencies and test harnesses.

## Change Constraints

These invariants are one contract; do not change one piece alone (see the crate docs for the design and state per resource):

1. A shared container is created, started or replaced only under its host-wide name lock, from a state inspected under that lock. It is deleted only if it carries the `io.astercommunity.forge-test` label and is in a deterministic unusable state (mismatched configuration labels, not running, created and never started, running without its port), or by `remove_test_containers`. One seen not running is removed without force, so a container started since it was observed is kept and observed again. A running container whose probe fails, or a paused or restarting one, is never deleted: ensure waits, then panics with a diagnosis. A dedicated container is removed by its owning guard, or reclaimed once its owner process is dead or it is older than `DEDICATED_MAX_AGE`. These rules are part of `CONTAINER_FORMAT`; bump it when they change. A same-named container without the label makes ensure panic. Containers are removed **by id**, never by name.
2. A database is dropped only if a live guard in this process owns it; it matches the per-test pattern `forge_t_<unix seconds>_<12 hex>` and the time in its name is older than the age threshold (never below `MIN_MAX_AGE`, one hour); or it is a template dropped while holding its family build lock, on one of two paths. (a) A builder of the family drops the family's unpublished templates (dead builds) before using or building one. (b) The sweep drops templates of other families of the product that are unpublished, or published with a name older than the threshold and no live process holding their in-use lock. Age comes from the name only. Publication state comes from the name on PostgreSQL (`_tpb_` → `_tpl_` rename) and from the ready marker on MySQL, which is written last and only under the family lock, so a missing marker under that lock always means a dead build.
3. A published template never changes, and no test observes an unpublished one (PostgreSQL publishes by rename with connections disallowed; MySQL by setting the ready marker last).
4. A crash at any step leaves only resources that rule 1 or 2 reclaims.

- Correctness never depends on a state file. Host-wide advisory file locks (released by the operating system when the holder dies) arbitrate shared containers, with Docker name uniqueness as the backstop; database-server locks (`pg_advisory_lock`, `GET_LOCK`) arbitrate templates.
- A guard owns its resource name before the first await that could create it. `Drop` cleans up on a separate thread with a timeout, logs through `tracing`, and never panics; the explicit async cleanup reports failures.
- The container configuration (image tag, command line, environment, ports, shm) is part of its fingerprint and name; changing it creates a new container. Treat image tags and server settings as reproducibility contracts.
- Template names include `TEMPLATE_FORMAT`; bump it when the way templates are built or published changes.
- The server lock names (reclaim protocol version 1, see the `server` module) are frozen and pinned by tests: Forge versions sharing a server decide from them whether a template is in use. Never change a derivation in place.
- Backend differences live in the `server::Backend` implementations; shared steps (guards, reclamation, the template build/publish flow) stay in `server`, not copied per backend.
- Pause points (`pause::point`) are no-ops outside this crate's tests; each one must be armed by a race test.
- The shared Redis's default user has an allowlist ACL (the categories Forge components use, minus `@dangerous`, `@admin` and script/function management); keep it a server-side mechanism, and extend the allowlist (with its test) only for a command a Forge component needs.
- Subprocess failure reports retain stdout/stderr tails without buffering unbounded output or exposing secret environment variables.
- Temporary files belong in system or explicitly supplied test directories, never fixed repository paths. SQLite sidecars are cleaned with their containing directory.

## Validation

```bash
cargo test -p aster_forge_test
cargo test -p aster_forge_test --features process
cargo test -p aster_forge_test --features postgres,redis,smtp -- --test-threads 4   # Docker; MySQL runs in CI
cargo test -p aster_forge_test --all-features -- --test-threads 4                   # CI
cargo clippy -p aster_forge_test --all-targets --all-features -- -D warnings
```

Container features require a local Docker daemon. Tests use their own service fingerprints, template product names and namespaces, so they run concurrently with each other and with other suites, and they remove what they create.
