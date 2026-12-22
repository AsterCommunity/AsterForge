# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_metrics`. See [`../../docs/src/content/docs/crates/aster_forge_metrics.md`](../../docs/src/content/docs/crates/aster_forge_metrics.md) for recorder, catalog, Prometheus backend, and health-bridge behavior.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `src/provider.rs`, `src/instruments.rs`, `src/infrastructure.rs` and `src/otlp.rs` when relevant. Also read allocator, health and adapter documentation.
- Before adding a metric, write down the cardinality bound for every label. If the bound is unknowable, the label is probably tomorrow's monitoring incident.

## Ownership Boundaries

- This crate owns product-neutral recorder traits, noop implementations, metric descriptors and catalogs, reader composition (Prometheus pull and optional OTLP push on one provider), and the optional system updater.
- The Actix `/metrics` route belongs to `aster_forge_observability`; HTTP middleware belongs to `aster_forge_middleware`.
- Products own the decision to record business metrics, dashboards, alerts, and product label semantics.

## Change Constraints

- Prometheus/OTLP readers may coexist on one provider; no reader remains Noop. Keep the versioned profile and actual wire fixtures synchronized.
- Never put raw SQL, URLs, user/file/configuration keys, topics, endpoints, runtime IDs, error text, or other high-cardinality or sensitive values into labels. Label values stay arbitrary UTF-8 up to `max_label_bytes`; the Prometheus text encoder escapes newlines, quotes and backslashes in them, pinned by an export test (`tests/provider_contract.rs`).
- Descriptor registration must be atomic and retryable. A failed batch rolls back registrations from that batch so it does not leave phantom duplicates.
- Validate handle kind and label count before reaching a backend panic.
- Observations resolve labels through `MetricHandle::series`, a per-instrument `Mutex` over the series table (#454). Hot paths bind once (`Product*::bind`) and record through the `Bound*` handles: the bound path must stay lock-free (atomics and, for counters/up-down counters/histograms, the OTel bound instrument; gauges and snapshots register as observable instruments and `Series::value` holds their value as atomic `f64` bits read by the collection callback, so there is no synchronous SDK gauge write to converge; gauge `set` stores Release and `add` accumulates with CAS, snapshot cumulative checks use CAS). Do not reintroduce a lock or label lookup in a bound `inc`/`set`/`add`/`observe`; the typed handles record only through `bind` (there is no label-argument recording method). `bind` validates and skips what the removed unbound path did: disabled instances validate nothing and allocate no series, and a refused bind stays on the handle so its `try_*` returns the error and `inc`/`set`/`add`/`observe` count it as an observation failure, with `Closed` checked first.
- Updaters must respond to cancellation, and one collection failure must not kill the entire update loop.
- OTLP diagnostics retain `last_request_bytes` and `consecutive_failures` on `OtlpExportSnapshot`. A snapshot over `max_request_bytes` is still refused as a whole and retried on the next interval (no splitting), but it records its encoded size and the first failure of a run names `request_bytes` and `max_request_bytes` at WARN. A failure run that reaches `FAILURE_ESCALATION_AFTER` (10) consecutive failures logs one escalation WARN; `consecutive_failures` keeps growing for health until a success resets it. `partial_success` replies stay whole-export failures. Failure edges have no hysteresis, so the validated 1 s minimum interval bounds an alternating run. Do not move this back to DEBUG-only or change the reject-and-retry semantics.
- Allocator and health bridges translate shared facts only; they do not invent product readiness or alerting policy.

## Validation

```bash
cargo test -p aster_forge_metrics
cargo test -p aster_forge_metrics --all-features
cargo clippy -p aster_forge_metrics --all-targets --all-features -- -D warnings
```

Cover noop behavior, duplicate registration, batch rollback, label counts, wrong kinds, histogram buckets, concurrent recording, updater cancellation, and exporter output. Run Actix observability tests when route glue changes.
