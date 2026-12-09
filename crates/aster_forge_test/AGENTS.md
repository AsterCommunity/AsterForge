# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_test`. See [`../../docs/src/content/docs/crates/aster_forge_test.md`](../../docs/src/content/docs/crates/aster_forge_test.md) for fixture, container reuse, process guard, and resource-cleanup contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the target helper, and the crate documentation. For container changes, also inspect a real consumer integration test.
- Test support may fail fast, but first confirm that a failure means the test environment is broken rather than representing product behavior that a test should assert.

## Ownership Boundaries

- This crate owns cross-product test infrastructure: isolated temporary directories, SQLite fixtures, shared container state, locks and leases, Redis/PostgreSQL/MySQL/Mailpit helpers, real subprocesses, and readiness waiting.
- Products own fixtures and seeds, migrations, business assertions, resource-naming semantics, and CI service orchestration.
- Production crates must not depend on this crate. It belongs only in dev-dependencies and test harnesses.

## Change Constraints

- Multi-checkout isolation, process-unique resource names, file-locked read-modify-write, and stale-PID pruning form one contract. Do not change only one piece.
- `ReuseDirective::Always` means data survives across test runs. Helpers must not assume every reused container starts empty.
- A test that changes what every session of a server sees (it turns the server read-only) starts a server of its own through `TestContainerSuite::disposable_container`: a unique `aster-test-<suite>-<instance>-<service>-<process>-<n>` name, never reused, the same labels, so the reaper and the build agents' cleanup cover it. Never start an unlabelled container.
- Every reusable container is built through `TestContainerSuite::reusable_container`, which names it and records the checkout directory and suite in the `com.astercosm.forge.test.checkout` and `com.astercosm.forge.test.suite` labels. Each shared container's `start` first calls `reap::reap_orphaned_containers`, which removes, with their anonymous volumes, the labelled `aster-test-*` containers whose checkout path is reported missing. It never touches an unlabelled container, a checkout that exists or can't be checked, or a name that doesn't parse for its suite label; "no such container" and "removal in progress" count as removed so concurrent suites never fail. Keep these rules together, and keep the reaper to one Docker list call.
- Guard `Drop` performs best-effort cleanup; explicit `shutdown` or `destroy` reports failures. Both paths must be idempotent.
- Subprocess failure reports retain stdout/stderr tails without buffering unbounded output or exposing secret environment variables.
- Temporary files belong in system or explicitly supplied test directories, never fixed repository paths. SQLite sidecars are cleaned with their containing directory.
- Container image tags and readiness conditions are reproducibility contracts; version changes require explicit validation.

## Validation

```bash
cargo test -p aster_forge_test
cargo test -p aster_forge_test --features process
cargo test -p aster_forge_test --all-features
cargo clippy -p aster_forge_test --all-targets --all-features -- -D warnings
```

Container features require a real Docker environment; `uv run scripts/ci/crate-test-plan.py --run aster_forge_test containers` runs the container tests against PostgreSQL, MySQL and Redis. Cover parallel checkouts, lock-file round trips and corruption, stale-process pruning, orphan cleanup after abnormal exit, port allocation, timeout diagnostics, and idempotent drop behavior.
