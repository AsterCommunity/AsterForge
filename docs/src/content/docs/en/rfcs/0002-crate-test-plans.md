---
title: "RFC 0002: Crate test plans declared in Cargo metadata"
---

| Field | Value |
| --- | --- |
| Number | RFC 0002 |
| Status | Accepted (2026-12-03) |
| Date | 2026-12-03 |
| Tracking issue | [#195](https://github.com/AsterCommunity/AsterForge/issues/195) |
| Related | RFC 0001 (#178), #171, #166, #173, #175 |
| Revision | 2026-12-03: field changes from the phase 1 implementation written back (`tests` accepts `lib`; new `test-args` and `examples`; `checks` gains `doctest`; `toolchain` accepts a pinned nightly date; `services` is Linux-only); open question 2 resolved: one job per package × OS × toolchain, with the sets as its steps; "nothing passes without running" extended to every target a set's features build when it has no `tests` (review of #200); same day: macOS jobs of a run merged into one batched job per toolchain; 2026-12-06: phase 3 written back (#266, #267): the implicit `feature-builds` set checks each crate with no default features and with each feature alone on every PR; Full Validation tests those configurations through the crate tests instead of a workspace-wide `cargo hack` run; the coverage feature list is the features of the service-free Linux test sets; 2026-12-07: phase 2 complete: the last three `aster_forge_db` container targets (`credentialed_databases`, `forge_store_backends`, `transaction_backends`) are `services` sets and the guard's `UNCOVERED` list is empty; every phase is done; 2026-12-11 (#678): the generic set also runs the doctests on the MSRV with every compatible feature, and every doctest step on the MSRV checks the error code after `compile_fail,` (rustdoc checks it only in a nightly build: `scripts/ci/rustdoc-error-codes.sh` runs rustdoc with `RUSTC_BOOTSTRAP` naming the crate, outside Windows); 2026-12-24: the implicit `feature-tests` runs in regular CI and Full Validation, removing compile-only `feature-builds` and `--full` |

## Summary

Each crate declares its CI test plan in its own `Cargo.toml`, under `[[package.metadata.aster-forge.test]]`. The plan says which feature sets to test, on which operating systems, with which database or Redis services, and which combinations must fail to compile. Mutually exclusive features are declared as `exclusive-features`. One script, `scripts/ci/crate-test-plan.py`, reads `cargo metadata`, generates the CI matrix and runs each set. A metadata-only guard fails CI when a feature-gated test target isn't covered by any declared set.

This follows the same idea as RFC 0001's layer metadata and #171's "the script finds the targets and runs them itself": **what to test lives in the crate's own manifest; workflows no longer spell out commands.**

## Background: the YAML knows what to test, the crate doesn't

Adding a dedicated test for one crate touches at least four places today:

| Place | Current state |
| --- | --- |
| `.github/workflows/rust-crate.yml` | Five `if: inputs.package == '…'` steps with hand-written features and test targets: db_migration's table migrations, webdav's actix/axum adapters, metrics' `db` recorder, and db's runtime isolation and release guard. Also `if: inputs.package != 'aster_forge_auth'`, because auth's JWT backends are exclusive, so the all-features clippy skips it. |
| Seven dedicated workflows | `rust-auth.yml` (three OSes × two JWT backends × several feature sets), `rust-http-crypto.yml`, `rust-panic.yml` (filesystem contracts on three OSes, which also tests utils, tasks, test and audit), `rust-process.yml` (three OSes plus Miri), `rust-xml.yml` (nightly fuzz build), `cloud-files.yml` (platform adapters, including macOS Swift) and `template.yml` (service template generation). Each one needs a `has_*` output in `changed-crates.py` plus registration in `rust.yml` and `check-results.py`. |
| Four feature scripts | `test-auth-features.sh`, `test-http-crypto-features.py`, `test-metrics-features.sh` and `test-middleware-features.sh`. They hard-code feature combinations. Some build in isolated consumer crates to avoid workspace feature unification, and they check that some combinations fail to compile. |
| `rust-full.yml` | It hard-codes `--exclude aster_forge_auth`, and the coverage step lists a dozen features by hand. |

As a result, **a new feature or test target goes untested whenever someone forgets the YAML**, and nothing flags it:
- webdav's axum adapter tests sat behind a feature and never ran in CI until #173;
- the database container tests never ran in CI (#171), and the first run caught a real MySQL bug;
- every new exclusive feature or special combination has to be edited into several workflows and scripts.

## Design

### 1. Test sets live in the crate's own `Cargo.toml`

```toml
[package.metadata.aster-forge]
layer = "L2"
same-layer-deps = []
# Mutually exclusive feature groups: all-features checks and cargo hack avoid them, no --exclude needed
exclusive-features = [["aws-lc-rs", "rust-crypto"]]

[[package.metadata.aster-forge.test]]
name = "jwt-aws-lc-rs"
no-default-features = true
features = ["aws-lc-rs", "password", "login-backoff", "credentials"]
os = ["linux", "macos", "windows"]

[[package.metadata.aster-forge.test]]
name = "both-backends-rejected"
features = ["aws-lc-rs", "rust-crypto"]
expect = "compile-error"
```

```toml
# Database container tests are a set with services (replacing #171's separate script)
[[package.metadata.aster-forge.test]]
name = "containers"
features = ["database-container-tests", "runtime-lease"]
services = ["postgres", "mysql"]
```

Fields:

| Field | Meaning | Default |
| --- | --- | --- |
| `name` | Set name, unique within the package; used in job names and errors | required |
| `features` / `no-default-features` / `all-features` | The set's feature selection. `all-features` means every feature that can be enabled together once the exclusive groups are respected | default features |
| `tests` | Run only these test targets (`--test`); `lib` means `--lib`; omitted means all targets | all |
| `test-args` | Arguments passed to the test binary after `--`, such as `["--ignored"]` or a test-name filter | none |
| `examples` | Examples to `cargo run`; they count as covered only when `checks` includes `test` | none |
| `os` | Any of `linux`, `macos`, `windows` | `["linux"]` |
| `services` | Any of `postgres`, `mysql`, `redis`. The tests start the service containers themselves, so the set needs Docker and is Linux-only; the guard rejects `services` with another OS. An unavailable service fails the set instead of skipping it | none |
| `expect` | `pass`, or `compile-error` (this combination must fail to build) | `pass` |
| `isolated` | Build in a generated consumer crate, away from workspace feature unification, to catch missing feature dependencies | `false` |
| `checks` | Which checks the set runs: `test`, `doctest` (`cargo test --doc`, not part of `--all-targets`), `clippy`, `doc` | `test`, `clippy`, `doc` |
| `toolchain` | `stable`, `msrv`, `nightly`, or a pinned `nightly-YYYY-MM-DD` | `stable` |
| `script` | For checks the fields can't express (Miri, fuzz builds, macOS Swift, platform crash tests), a path to a script in the repository. It is still declared in metadata, so it can be discovered and checked by the guard | none |

**Generic checks run for every crate and need no declaration:** tests and clippy with default features, clippy with all compatible features (exclusive groups respected), the MSRV check, MSRV doctests with all compatible features, and docs.rs rustdoc.

**Every doctest run on the MSRV checks `compile_fail` error codes** (#678). A release rustdoc (stable or the MSRV) does not check the code written after `compile_fail,` (`E0451`, `E0624`, …); only a nightly build does. A release rustdoc passes a `compile_fail` doctest on any compile error, a typo or a moved path included. For a doctest step on the crate's MSRV, the runner gives cargo `scripts/ci/rustdoc-error-codes.sh` as `RUSTDOC`, which runs rustdoc with `RUSTC_BOOTSTRAP` naming the crate under test, so the pinned toolchain checks the codes. It is not set on the cargo command, because build scripts that watch `RUSTC_BOOTSTRAP` would rebuild every dependency. Only the MSRV checks, because codes move between releases (1.94 folded `E0412`, a missing type, into `E0425`): a doctest's code changes with an MSRV bump, never with a new stable. Doctest steps on other toolchains, and on Windows (no `sh` for the wrapper), run without the code check.

**A crate with features also runs the implicit `feature-tests` set** (#266, #267): it tests no default features, each feature on its own (the configurations `cargo hack --each-feature` builds) and every compatible feature together; each configuration runs `cargo test --all-targets --no-fail-fast` and must run a test in every gated target its features build. A configuration enabling what the default build or an earlier configuration enables is skipped, and so is one enabling two members of an `exclusive-features` group. The set runs every configuration even after one fails and lists the failing ones. Since 2026-12-24 both regular PR/push CI and Full Validation run it; the compile-only `feature-builds` set is removed.

### 2. One script builds the matrix and runs it

- `crate-test-plan.py --list [--packages …]` reads `cargo metadata` and prints a JSON matrix for the workflow's `strategy.matrix`: one entry per package × OS × toolchain, carrying the sets that entry runs. `changed-crates.py` only reports the affected packages; it no longer has a `has_*` output per crate.
- `crate-test-plan.py --run <package> <set>` runs the declared test, clippy and doc checks. With `expect = "compile-error"` it asserts that the build fails. With `isolated = true` it generates a consumer crate and builds that. An unavailable service fails the set.
- **Nothing passes without running.** A set's run fails when any of the following ran zero tests:
  - each target listed in `tests` (`lib` counts as a target);
  - without `tests`, each test target with `required-features` that the set's features build. This applies to the implicit `generic` set with its default features too;
  - with `test-args` and without `tests`, the run as a whole: the name filter must select at least one test.

  So a file compiled empty by a file-level `cfg`, or a name filter that matches only the library, can't leave CI green (from #171 and the review of #200). Targets that aren't feature-gated may run zero tests: examples, benches, and a library without unit tests are legitimate. The check runs at execution time, not in the guard. The guard reads metadata only, and requiring `tests` on every set would drop `--all-targets` and shrink coverage. Passed tests are counted per target source file from cargo's `Running <src>` lines, after stripping the ANSI color that `CARGO_TERM_COLOR=always` adds.
- A single generic `rust-crate-tests.yml` runs the matrix. Groups exceeding 20 sets retain their previous number of parts (ceil(set count / 20)); only the first part's partition changes. It runs `generic` and `feature-tests`; remaining parts run the declared sets in order. A part over the workflow's 20 individual steps uses `--run-batch` instead. Each part shares one `target/`, continues after a failed set and fails if any set fails. `check-results.py` and the CI gate register only this one entry.
- Only when the selection exceeds 20 Linux jobs can stable Linux jobs with at most three sets, no declared services and no Rust build cache share a runner. Each batch holds at most four jobs with the same extra MSRV requirement. Every `(package, set, OS, toolchain)` combination still runs separately exactly once.

### 3. A metadata-only guard

The guard compares `cargo metadata` with the plans. It parses no YAML, bash or Rust source, as learned from #175's prover.

1. Every test target with `required-features` is covered by at least one set whose enabled features, expanded through the package's feature graph, satisfy those `required-features`.
2. Every feature a set or an `exclusive-features` group names exists in the package.
3. Set names are unique within a package, and every `script` path exists.
4. A set without `services` can't enable a service-requiring feature such as `database-container-tests`. The list of those features lives in the script.

### 4. What stays in workflows

- Repository-wide checks: fmt, the lint attribute policy, the layer check, aster-automation contracts and the docs site build.
- Service template generation (`template.yml`), because the template isn't a crate in the workspace.
- Release workflows.

## Phases

0. **This RFC is agreed** (#195).
1. **Format, runner and guard.**
   - Every crate's plan **reproduces today's coverage exactly**: the old and new command lists are compared line by line, and nothing may be lost.
   - Remove the conditional steps in `rust-crate.yml`, the dedicated workflows and feature scripts the fields can express, and the corresponding `has_*` outputs of `changed-crates.py`.
   - Checks that need special steps (Miri, fuzz, cloud-files Swift, panic platform tests) are declared as `script` sets for now.
2. **Database container tests** (#171) become `services` sets, and #171's separate discovery script is no longer needed.
3. **`rust-full.yml` and coverage** read the same plans. `exclusive-features` replaces `--exclude aster_forge_auth`, and the script computes the coverage feature list.
   - Revised 2026-12-24: `feature-tests` now runs in regular PR/push CI (`crate-test-plan.py --list --packages`); `--full` and `feature-builds` are gone, and Full Validation still runs every crate's sets. This replaces the workspace-wide `cargo hack` feature matrix, which stopped at the first failing crate (#267), and its `--exclude aster_forge_auth`. It also replaces the MSRV, Clippy and rustdoc steps that duplicated the generic set.
   - The coverage run enables the features of every set that runs tests on Linux without services, minus what an exclusive group drops (`--coverage-features`). Service-backed tests run only in the crate tests.

**Timing:** before or alongside RFC 0001 phase 2. Phases 2–3 of RFC 0001 move container tests into their domain crates. With test plans in place, a moved test only needs a declaration in its crate's `Cargo.toml`, and no workflow changes.

## Open questions

1. **Can `isolated` become fully generic?** The existing http/crypto and auth consumer scripts also check that certain crates are absent from the dependency tree. Phase 1 keeps them as `script` sets; a later field such as `forbid-deps` may replace them.
2. ~~**Matrix size.**~~ **Resolved (2026-12-03):** one job per set took a full run from 54 to 134 jobs. The matrix groups by package × OS × toolchain without dropping any command. There is no `os-full`; PR coverage stays the same. On macOS each selected toolchain uses one batched job, so stable and MSRV together can occupy two slots.
3. **Field names.** The names above are a proposal. Phase 1 may adjust them, and any change is written back to this RFC.
