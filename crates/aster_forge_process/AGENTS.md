# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_process`. See [`../../docs/src/content/docs/crates/aster_forge_process.md`](../../docs/src/content/docs/crates/aster_forge_process.md) for the process-runner contract.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/platform.rs` and the target platform module (`platform/unix.rs` or `platform/windows.rs`) before touching cleanup paths.
- Decide whether the change is process mechanics (here) or product policy: retries, protocol error mapping, logging policy and whether a side effect is safe to repeat stay with the caller.

## Ownership Boundaries

- This crate is L0 and owns shell-free direct execution (`ProcessSpec`), bounded stdin/stdout/stderr capture, cancellation and deadlines, direct-child status, and owned process-tree cleanup: Unix process groups and Windows Job Objects.
- It owns `ProcessOutcome`, `ProcessFailure`, `CapturedOutput` and the shared two-second cleanup budget (`CLEANUP_BUDGET`).
- It does not own product adapters, product error mapping, retry policy or output presentation.
- A Unix child that deliberately leaves its process group is outside the cleanup guarantee; keep that boundary documented.

## Change Constraints

- Never spawn through a shell; `program` is an absolute executable path and arguments are passed exactly. Keep `ProcessSpec`'s default capture bounds (64 KiB per stream).
- Capture stays bounded by `stdout_limit` / `stderr_limit`: excess bytes are drained but not retained, and `truncated` records it.
- Cancellation or deadline cleanup shares one budget: reaping the immediate child and waiting for the owned tree must both finish within `CLEANUP_BUDGET`; on expiry return `TimedOut` in `cleanup_error` instead of blocking. Keep the cleanup order (reap the direct child when unreaped, then wait for the tree).
- Debug output and errors never include stdin, environment values or captured output bytes.
- Platform-specific unsafe needs a `SAFETY:` explanation; keep Unix and Windows behaviour aligned, and do not use test-only code in production paths (#490).
- Process-group / Job Object setup, termination and reaping stay in `platform/`; `lib.rs` stays the public contract.

## Validation

```bash
cargo test -p aster_forge_process --locked
cargo clippy -p aster_forge_process --all-targets --locked -- -D warnings
uv run scripts/ci/crate-test-plan.py --run aster_forge_process
```

The `platform` set runs on Linux, macOS and Windows; the `miri` set covers the pure in-memory path (native process fixtures stay in `platform`). Cover cleanup budget boundaries (unit tests on a paused clock and real subprocesses) and update both platform backends together.
