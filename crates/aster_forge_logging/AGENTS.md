# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_logging`. See [`../../docs/src/content/docs/crates/aster_forge_logging.md`](../../docs/src/content/docs/crates/aster_forge_logging.md) for the API, configuration, outputs and the level and field policy.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/macros.rs` and the crate documentation. Inspect how the global subscriber, the `log` bridge, the file writers and the test capture are isolated.
- Before adding product lifecycle logs, check whether Actix or the runtime already emits the same information. Duplicate startup slogans only pollute logs.

## Ownership Boundaries

- This crate is L0 (RFC 0001) and depends on no Forge crate. `aster_forge_config` validates `LoggingConfig` through its `logging` feature, calling `LoggingConfig::validate`; the rules live only here.
- It owns the only logging API of Forge (#295): the five level macros, `span!`, `record!`, `enabled!`, `Span`, `Instrument`, `Sensitive` and the shared field names in `fields`. `tracing` is its internal event bus; it does not re-export `tracing` or `log`, and the macros reach `tracing` only through the hidden `__private` module.
- It owns `StartupNotes` (#495): the operator's notes from startup work that runs before logging (`aster_forge_config`'s generated secrets and migrations, the product's own). `Logging::init` takes it as a required argument and emits each note at its level after the subscriber is installed; notes that never reach logging are printed to stderr on drop. Keep it the only way such work reports: no second `init` without notes, no operator-text channels in the helpers. The notes flow by value from the work that writes them to `init` (#613): it is `must_use`, has no `new` or `Default`, and only `aster_forge_config`'s file loaders start one (`__from_config_loader`, doc-hidden); `without_config_file()` is for programs that do no configuration file work. Do not add a `&mut StartupNotes` parameter or a public empty constructor.
- It owns subscriber installation: the level filter (`target=level` semantics, from config or `RUST_LOG`), the outputs selected by cargo feature (`fmt`, `log`), the `tracing-log` bridge, the non-blocking writers and their guard.
- Products own deployment configuration sources, which outputs they compile, their own events, request/user/task context, and audit events. Forge crates choose no output: they depend with `default-features = false`.

## Change Constraints

- Keep the macro grammar narrow: fields (`name = value`, `%`, `?`, shorthand, `name = _` in spans), then a plain string-literal message. No `target:`, `parent:` or `name:` overrides, no `#[instrument]`. The denylist and the message check stay compile-time `const _` assertions with no run-time code. So do the vocabulary checks (#294): `fields::ALIASES` (the error names the canonical field), `fields::REFUSED_DURATION_SUFFIXES` and `?` on `fields::CLASSIFICATIONS`. They apply to every caller, Forge and products alike: there are no exemptions (the per-crate list of #294's migration is gone). A new shared name goes into the `fields` table; a new alias into `ALIASES` with its canonical name, after the workspace compiles without it.
- A disabled level must evaluate no field expression and allocate nothing, for events, spans and `record!`. Keep the laziness test passing.
- `Sensitive` has no `Display`, no `Serialize` and no `tracing::Value`; do not add them.
- Startup fails fast: an invalid section, an invalid `RUST_LOG`, an unopenable file, an already-installed subscriber or `log` logger, and a `log` target that does not match the section all return `LoggingInitError` before anything is installed where possible. Nothing degrades to a warning.
- Run-time sink failures are observable (#900): the non-blocking `fmt` worker swallows write errors upstream (`Err(_) => {}`), so `src/output/fmt/sink.rs` wraps the writer (`ReportingWriter`: counts `write_errors`, reports the first failure of a run on stderr through `sink::report`, and its recovery on the first successful write only (a file's `flush` is a no-op on Unix, so a successful flush ends no run)) and the layer's writer (`Queue`: watches the queue's own `ErrorCounter::dropped_lines` and only sets an atomic flag for the shared `DropWatch`; the worker reports the first drop ever on stderr on its next write or flush). Never write to stderr on the thread calling the logging macros: only the worker thread does I/O. `LoggingGuard::sink_health()` sums both counters over the outputs. Keep the stderr reports at the edge (one line per failure run / recovery, one drop line ever) and keep `sink_health` the cumulative reading; `report` is the one stderr path (rotation reports share it). File outputs have no byte cap by decision (D1, #900): time rotation and file-count retention only; do not add size-based rotation without a new decision.
- The `LoggingGuard` lifetime is a correctness requirement. Do not design an API that encourages immediate drop.
- JSON logs must remain machine-parseable. Do not hard-code ANSI, duplicate timestamps, or product-specific fields into the shared formatter. `src/output/fmt/json.rs` writes the object tracing-subscriber's `json()` writes, key for key (a test compares the two), plus `<field>.sources` for an error field with a cause; the text format, the `log` output and the test capture render the chain as `<field>.sources=[..]` in the value (`src/visit.rs`).
- Every Forge crate logs only through this crate (root AGENTS.md, `scripts/ci/check-logging-deps.py`). `clippy.toml` cannot list `tracing::event`, `tracing::span` or `tracing::enabled`, which the macros expand to: clippy reports a disallowed macro inside this crate's expansion at the caller. This crate's own tests that emit through `log` or a direct `tracing` span carry `#[expect(clippy::disallowed_macros, reason)]`.
- Retention cleanup may remove only files explicitly matched as this crate's log files, never neighboring data. `src/output/fmt/cleanup.rs` is the only cleanup path: it deletes regular files named exactly `<stem>.<date>.<ext>` whose date parses in the rotation's format, in the output's own directory, oldest first, never the open file, which it excludes by the exact name `src/output/fmt/rotating.rs` recorded when it opened it. The name patterns live in `src/output/fmt/file_names.rs`. A section has at most one file output, so no other output's files share the directory by design. tracing-appender's rolling appender is not used: `RotatingFile` opens each period's file itself (names byte-identical to tracing-appender 0.2.5's, pinned by tests), keeps writing the open file when the next one cannot be opened, and retries on later writes. tracing-appender stays for the non-blocking writer only.
- A new output (OTLP, journald) is one feature, one `OutputConfig` variant, one module under `src/output/` and one arm in `Outputs::add`.

## Validation

```bash
cargo +stable test -p aster_forge_logging --all-features
cargo +stable test -p aster_forge_logging --no-default-features --features log
cargo +stable clippy -p aster_forge_logging --all-targets --all-features -- -D warnings
uv run scripts/ci/crate-test-plan.py --run aster_forge_logging
```

Tests that install the global subscriber or `log` logger run in a child process each (`init/tests.rs`); everything else uses the scoped `test_support::CapturedLogs`. Cover every output feature alone, valid and invalid `RUST_LOG`, file failures, rotation naming, retention boundaries, repeated initialization, and the compile-fail doctests in `fields`.
