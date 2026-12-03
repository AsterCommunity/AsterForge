# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_panic`. See [`../../docs/src/content/docs/crates/aster_forge_panic.md`](../../docs/src/content/docs/crates/aster_forge_panic.md) for hook installation and crash-report contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, and the crate documentation. Separate pure report-rendering tests from real global-hook tests that contaminate process state.

## Ownership Boundaries

- This crate owns the process-wide panic hook, crash log, backtrace, stderr notice, and issue-target construction.
- Products own application metadata and path configuration, supervisors, telemetry reporting, recovery policy, and issue-creation workflows.

## Change Constraints

- The panic path should minimize allocation, locking, and dependencies. File-write failure must never expose the writer error on public output, or trigger another panic inside the hook.
- What stderr gets when the private report was not written is the application's `StderrFallback` choice; never widen it inside Forge. `Summary` stays the default. `Locatable` is rendered from `LocatableContext`, which by construction has no payload or thread name; keep runtime input out of that type. Only `FullReport` may put the full report on stderr. `Silent` and `Sink` never get a fallback. The backtrace is captured once and shared by the report and the fallback; the summary and its fallback go out in one write whose errors are ignored.
- Hook and configuration follow a process-global first-install contract. Do not add mutable global behavior that silently changes targets at runtime.
- Full reports can contain arbitrary panic payloads and sensitive backtraces: keep them private. Public sinks must never receive those fields. Products own redaction/custom report writer policy.
- Issue URLs and paths come from explicit configuration only. This crate does not perform network requests or submit issues.
- Tests must not write to the repository's `data/` directory. Use isolated temporary paths or subprocesses.

## Validation

```bash
cargo test -p aster_forge_panic
cargo clippy -p aster_forge_panic --all-targets -- -D warnings
```

Cover string and non-string payloads, missing thread names and locations, log-directory failure, report rendering, first-configuration retention, and a real hook in a subprocess. `tests/fallback.rs` owns the stderr fallback contract: every fallback policy against a written, pre-open-failed and mid-run-failed report, a multi-line marker payload that must stay out of `Summary` and `Locatable`, silent and JSON output, concurrent panics, a closed or broken stderr, and the backtrace frame bound at and over its limit. Its default-writer case is platform-aware (Linux writes, macOS and Windows fall back), so the `platform` test set runs it on every OS. Do not let concurrent unit tests overwrite shared global state.
