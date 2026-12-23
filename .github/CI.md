# CI maintenance

`workflows/rust.yml` is the push/PR entry point for Rust, template, Cargo,
toolchain, script and workflow changes. Documentation-only changes do not start
Rust CI. It creates a stable `Required Rust CI` check for matching changes. If
branch protection is enabled, require this check instead of conditional matrix
jobs. The gate fails when change detection fails, an applicable check
fails/cancels, or a selected suite is unexpectedly skipped.

`scripts/ci/changed-crates.py` uses Git changes and `cargo metadata --no-deps` to
select changed workspace members and their transitive reverse dependencies,
including optional, development, build and target-specific dependencies. PRs
use the merge base; pushes compare the exact before/after commits. Renames check
both owners. Shared manifests/lockfile/toolchains, Cargo settings and Rust
workflows conservatively select every crate. A script a crate test plan names
(`script = …`) selects the crates that name it, and the remaining feature-test
scripts and fixtures select their owning contracts; selector/policy and unknown
scripts fall back to every crate. Unknown/removed crate paths also fall back to every crate. Root
documentation changes skip Rust compilation.

Changes to `release-plan.json` select every crate, so every test set runs, including the
three-platform filesystem sets, and publication cannot rely only on package/archive compilation checks.

| Workflow | Scope |
| --- | --- |
| `rust-crate-tests.yml` | The crate test plans (see below): one `Crate tests / <package>/<os>[/<toolchain>]` job per selected crate, OS and toolchain, with one step per set, including every crate's implicit `generic` set |
| `template.yml` | Generated service checked against this checkout via a local Git-dependency patch (the template is not a workspace crate, so it keeps its own workflow) |
| `rust-full.yml` | Weekly/manual: every crate's test sets on every OS they declare, with `feature-tests` (tests per feature configuration) in place of `feature-builds`; workspace coverage over the features the plans test; format and lint attribute checks; on master, a tracking issue while it fails and a release gate (see Release automation) |

A crate's sets run when the crate is selected: the filesystem contracts of
panic, utils, tasks, test and audit run on Linux, macOS and Windows when that
crate changes or one it depends on does; a Cloud Files core change selects all
dependent platform crates and their Miri sets, a platform-only change selects
that platform. Template selection reads Forge dependencies from the template
manifest, so a panic change also verifies the generated service, while an
unrelated Cloud Files change does not.

`workflows/public-api.yml` (`Public API Count`, #691) is report-only: on a pull request that
changes a crate's `src/` or `Cargo.toml`, it runs `scripts/ci/public-api-count.py <crate> --base
<merge base>` for each such crate and writes the tables to the job summary. It never fails the
run, and PR Gate does not wait for it (it is not in `.github/aster-automation.json`). The nightly
and the rustdoc JSON format it reads are pinned in one place, `NIGHTLY` and `FORMAT_VERSION` at the
top of the script; the job reads `NIGHTLY` from there. Bump both together when rustdoc's format
changes: the script refuses any other format.

## Crate test plans (RFC 0002)

What CI tests for a crate lives in that crate's `Cargo.toml`, not in a workflow
([RFC 0002](../docs/src/content/docs/rfcs/0002-crate-test-plans.md)). Every crate
runs the implicit `generic` set on Linux: `cargo +<rust-version> check
--all-targets` (MSRV), stable tests and Clippy with default features, stable
Clippy and MSRV doctests with every compatible feature, and rustdoc as docs.rs
builds it. A doctest step on the MSRV (the generic one, or a `msrv` set's `doctest`
check) also checks the error code after `compile_fail,` (#678). A release rustdoc
does not check it; only a nightly build does. So the runner sets `RUSTDOC` to
`scripts/ci/rustdoc-error-codes.sh`, which runs rustdoc with `RUSTC_BOOTSTRAP`
naming the crate (outside Windows). Only the pinned MSRV checks, because codes
move between releases. Locally, `--run <crate> generic` does the same; a plain
`cargo test --doc` does not check the codes. A crate
with features also runs the implicit `feature-builds` set in the same job (#266):
`cargo check --all-targets` with `--no-default-features` and with each feature on
its own (`--no-default-features --features <f>`), the configurations
`cargo hack --each-feature` builds. A configuration that enables what the default
build or an earlier configuration enables is skipped, and so is one that enables
two members of an `exclusive-features` group. The set checks every configuration
even after one fails, then fails listing the failing ones, also in the job
summary. Full Validation (`--list --full`) runs `feature-tests` instead: the same
configurations, plus every compatible feature together, with `cargo test
--no-fail-fast` (#267). Anything else is a declared set:

```toml
[package.metadata.aster-forge]
layer = "L2"
same-layer-deps = []
exclusive-features = [["aws-lc-rs", "rust-crypto"]]   # "all features" keeps the first of each group

[[package.metadata.aster-forge.test]]
name = "redis"
features = ["redis"]
tests = ["redis_container"]
services = ["redis"]
checks = ["test"]
```

| Field | Meaning | Default |
| --- | --- | --- |
| `name` | Unique within the crate; the set's step name in its job. `generic`, `feature-builds` and `feature-tests` are reserved | required |
| `features`, `no-default-features`, `all-features` | Feature selection; `all-features` respects `exclusive-features` | default features |
| `tests` | Run only these test targets; `lib` means the library's unit tests. Each listed target must run at least one test; without `tests`, so must each feature-gated test target the set's features build (the generic set included), and a `test-args` filter must select at least one test | all targets |
| `test-args` | Arguments after `--` for the test run, e.g. `["--ignored"]` | none |
| `examples` | Examples to `cargo run` after the tests | none |
| `os` | `linux`, `macos`, `windows` | `["linux"]` |
| `services` | `postgres`, `mysql`, `redis`: the tests start these containers, so the set needs Docker (Linux only); without Docker the set fails | none |
| `expect` | `pass`, or `compile-error`: `cargo check` must fail to compile | `pass` |
| `isolated` | Build in a generated consumer crate outside the workspace, so feature unification can't hide a missing feature dependency | `false` |
| `checks` | Any of `test`, `doctest`, `clippy`, `doc` (`-D warnings`) | `test`, `clippy`, `doc` |
| `toolchain` | `stable`, `msrv` (the crate's `rust-version`), `nightly`, or a pinned `nightly-YYYY-MM-DD` | `stable` |
| `script` | A repository script for what the fields can't express (Miri, fuzz builds, Swift, dependency-tree checks). It runs with the package name as its argument and `RUSTUP_TOOLCHAIN` set; a script set takes only `name`, `os`, `toolchain`, `services` | none |

`compile-error` and `isolated` sets only build, so they take no `tests`,
`test-args`, `examples` or `checks`.

`scripts/ci/crate-test-plan.py` reads `cargo metadata` only:

```sh
uv run scripts/ci/crate-test-plan.py --check                      # the guard (Rust CI's quality job)
uv run scripts/ci/crate-test-plan.py --list --packages <crate>... # the JSON matrix (--full: Full Validation's)
uv run scripts/ci/crate-test-plan.py --run <crate> [<set>...]     # run sets locally (default: generic + this OS)
uv run scripts/ci/crate-test-plan.py --run <crate> <set> --dry-run
uv run scripts/ci/crate-test-plan.py --run-batch '<json pairs>' --dry-run  # what a batched job runs
uv run scripts/ci/crate-test-plan.py --coverage-features        # the coverage run's --features: what Linux test sets without services enable
```

The change-detection job turns `changed-crates.py`'s `packages` into the matrix
with `--list`. It groups the sets into one job per package, OS and toolchain,
named `<package>/<os>`, with the toolchain appended when it is not `stable`
(`aster_forge_auth/macos/msrv`); `generic` and the feature set join the package's
Linux stable job.
On macOS, whose hosted runners allow only 5 concurrent jobs per account, those
jobs are merged into one batched job per toolchain (`batch/macos/msrv`): its
"Batched sets" step runs `--run-batch` over every (package, set) pair in turn,
keeps going after a failure, and fails if any pair failed (`BATCHED_OS` in the
script). A CI run then takes one macOS slot instead of one per crate.
In `rust-crate-tests.yml` each set is a step running `--run <package> <set>`,
in declared order and in one `target/`. Every set step runs even when an
earlier one failed, and a failed set fails the job, so one failure never hides
the sets after it. A job holds at most `MAX_SETS_PER_JOB` sets, the number of
set steps in the workflow; a job with more is split into numbered parts
(`aster_forge_auth/linux/msrv/part-2`) in set order, and only the part with
`generic` installs the extra MSRV toolchain. The guard fails when a test, example or bench
target with `required-features` is not run (or, for examples and benches,
built) by any set whose features, expanded through the feature graph, enable
those features; the generic set counts. It also rejects unknown fields,
features, targets and exclusive-feature members, duplicate names, missing
scripts, and a set that enables a service-requiring feature
(`database-container-tests`, `login-backoff-redis-tests`) without `services`.
`UNCOVERED` in the script lists the targets whose set a later phase adds; it only
shrinks, and an entry whose target is covered fails the guard.

## Rustdoc as docs.rs builds it

The API reference is published by docs.rs, so every selected crate's rustdoc is
built the way docs.rs will build it, with `RUSTDOCFLAGS=-D warnings`:
`scripts/ci/docs-rs-rustdoc.py <package>` runs `cargo doc --no-deps` with the
features, `no-default-features` and `default-target` from the crate's
`[package.metadata.docs.rs]` (default features when it has none). Every crate's
generic set runs it on Linux with stable; for a crate whose docs.rs
`default-target` is another platform (`aster_forge_cloud_files_windows`,
`x86_64-pc-windows-msvc`) the runner first adds that target and cross-builds the
documentation. `test_docs_rs_rustdoc.py` checks that the generic set runs it for
every crate. docs.rs itself uses nightly and `--cfg docsrs`; this check uses the
CI toolchain.

## Documentation site

`docs-check.yml` (`Docs Check`) runs `bun install --frozen-lockfile` and
`bun run docs:build` on pull requests that touch `docs/**`, the workspace or
crate manifests (the build checks `docs/src/lib/crates.ts` against the
workspace) or the docs workflows. The build validates links and runs
`docs/scripts/check-routes.mjs`; no Rust toolchain is installed. It is listed
under `workflows` in `.github/aster-automation.json` and subscribed by
`ci-diagnostics.yml`, so PR Gate waits for it on matching pull requests.
`docs-deploy.yml` runs the same build on master and publishes it.

Workspace coverage/Codecov reports run in full validation, not on every PR. The
coverage run enables, workspace-wide, the features of every set that runs tests on
Linux without services (`--coverage-features`), leaving out what an exclusive
group drops; service-backed tests run only in the crate tests.
Scheduled dependency auditing retains its own workflow. New workspace members automatically join selection and the generic
set; additional platform or feature rules are test sets in the crate's manifest, not workflows.

SQLx 0.9.1 resolves libsqlite3-sys 0.40.0, so the old SQLite advisory
exception has been removed. The `[advisories] ignore` list in `deny.toml`
records the remaining upstream exceptions and removal conditions. Public APIs
and database timestamp encoding continue to use chrono; RUSTSEC-2026-0543 is
temporarily accepted through a scoped exception tracked in #75, not marked
remediated.

Validate changes locally:

```sh
uv run pytest                      # the scripts' unit tests
uv run ruff check && uv run ruff format --check
uv run scripts/ci/docs-rs-rustdoc.py --all   # needs the x86_64-pc-windows-msvc target
(cd docs && bun install --frozen-lockfile && bun run docs:build)
actionlint -ignore 'unexpected key "queue" for "concurrency" section'
git diff --check
```

## Python scripts

The scripts under `scripts/` (guards, crate test plans, release helpers) run with
[uv](https://docs.astral.sh/uv/) in one environment: the root `pyproject.toml`
pins the Python version (`requires-python`) and declares the libraries, and
`uv.lock` pins every package. Run any script as `uv run scripts/<path>.py`; uv
creates `.venv/` and installs the locked packages on first use, so no manual
environment is needed. Workflows install uv with `astral-sh/setup-uv` (pinned by
SHA) and run every Python step as `uv run --locked ...`, which fails instead of
updating a lock that no longer matches `pyproject.toml`. After changing a
dependency, run `uv lock` and commit `uv.lock`. A change to either file selects
every crate, as a change under `scripts/ci/` does.

```sh
uv run pytest                                   # every test_*.py under scripts/
uv run pytest scripts/ci/test_check_error_types.py -k r4
uv run ruff check --fix && uv run ruff format   # "Format and workspace policies" checks both
uv run scripts/ci/check-error-types.py --root .  # any script, with its usual arguments
```

The guards parse rather than pattern-match: Rust sources through `tree-sitter`
with the `tree-sitter-rust` grammar (`scripts/ci/rust_syntax.py`), manifests
through `tomllib` (comments through `tree-sitter-toml`), and the service
template through `python-liquid` with its `cargo-generate.toml` defaults
(`scripts/ci/service_template.py`). A Rust file the grammar cannot parse fails
the guard that reads it, rather than being skipped. Tests use `pytest`; the
dependency group `dev` (installed by default) holds `pytest` and `ruff`.

## Release automation

The standalone tool and workflow contract is documented in
[tools/forge-release/README.md](../tools/forge-release/README.md). Each manually
changed, unpublished member version is release intent. Dependency pins sync
without bumping downstream package versions; affected consumers still undergo
normal Rust CI.

Cargo validation jobs use the local sync-forge-dependencies composite action
before dependency resolution. Its sync --locked mode normalizes only existing
local package version identities, then validates the committed lock using Cargo
--locked. Missing third-party entries remain failures. These edits exist only
in the runner checkout.
The release bot records the corresponding changes in a separate reviewable PR.
Prepare Forge release PR and Publish Forge release plan share the `forge-release`
concurrency group and queue in order, so they subscribe only to completions on
`master` (`workflow_run.branches`), and Publish's gate job is skipped, without a
runner, unless that completion succeeded. Pull request CI therefore never queues
release runs ahead of the one a master merge needs.
Forge Release Checks validates the tool on Linux/macOS/Windows and verifies a
changed release plan against normalized package archives. Its `release-graph`
job syncs the pins as Rust CI does, then runs `forge-release check`. That
check fails on a dependency cycle among publishable crates, counting dev and
build edges as versioned, because no release could publish both crates of a
cycle together. The job runs on every pull request that changes a manifest,
`Cargo.lock` or the tool. Publication requires
both Rust CI and Forge Release Checks to succeed for the exact merge SHA, plus
a same-repository, merged automation/forge-release PR that changes the plan.

Pin every remote `uses:` in `forge-release.yml` to a full commit SHA and
record the upstream tag beside it (`# v…`). When updating a pin, check
`git ls-remote --tags https://github.com/OWNER/REPO.git 'refs/tags/TAG' 'refs/tags/TAG^{}'`;
use the peeled `^{}` commit for an annotated tag, not the tag object. Forge
Release Checks tests the single-line pin format offline, not tag provenance.
Keep `publish`'s explicit Rust toolchain aligned with the release tool tests.

Update every `AsterCommunity/aster-automation` caller in `.github/workflows/`
together, including the adoption step. `validate-repository` compares the refs
verbatim: a tag and its current commit SHA count as two different pins.

After the batch publishes, the `tag` job of `forge-release.yml` creates one git
tag per crate in the plan's `publish_order` at the release commit, named
`<crate>/<version>` (for example `aster_forge_db/0.1.0-beta.1`). These tags are
the machine-checkable released signal: RFC 0001 revision 4's append-only rule
for migration entries keys on them. A retry fills tags that are missing and
leaves an existing tag at the same commit alone; a tag that already points at
another commit fails the run and is never moved. The schema snapshots'
`(released)` stamps prepared in the release PR remain the mechanical guard for
released migration entries; the tag marks the release itself.

Publication also requires a green Rust Full Validation (#268). Before credentials
are requested, the `Require a green Rust Full Validation` job of
forge-release.yml (`contents: read`, `actions: read`) passes the `rust-full.yml`
runs on master from the API to `scripts/ci/check-full-validation.py gate`, which
takes the most recent completed run and allows the release only when:

| Most recent completed run on master | Changes since its commit | Result |
| --- | --- | --- |
| none | | blocked |
| `failure`, `cancelled`, `timed_out` or any other conclusion | | blocked, with the run link |
| `success` on the release commit | | allowed |
| `success` on an ancestor of the release commit | none to a release input | allowed |
| `success` on an ancestor of the release commit | a release input | blocked, listing the changed inputs |
| `success` on a commit that is not the release commit or an ancestor | | blocked |

Release inputs are what `cargo package` reads for the crates in the plan's
`publish_order` (what forge-release uploads): every file whose nearest
`Cargo.toml` directory is a released crate's (a subdirectory with its own
`Cargo.toml`, such as a fuzz crate, is not part of it), a `readme` or
`license-file` outside that directory, and the root `Cargo.toml` and
`Cargo.lock`. Released directories come from `cargo metadata --no-deps` at the
release commit; nested package boundaries are read from both trees, so adding or
removing a `Cargo.toml` inside a released crate counts. A rename counts at both
paths. A release PR that changes
only `release-plan.json` therefore keeps an earlier green run valid; one that
also syncs pins or the lockfile needs a run on the release commit. A blocked
release skips publish: dispatch `rust-full.yml` on master, then, once it passes,
rerun Publish Forge release plan with the release SHA.

A red Full Validation is tracked in one issue. The last job of `rust-full.yml`,
`Track master failures` (`if: always()`, on master only, the only job with
`issues: write`), runs `check-full-validation.py track`: a failed run opens the
issue "Rust Full Validation is failing on master" with the `CI: Failure` label,
or comments on it (reopening it when closed), with the run link and its failed
jobs; a passing run comments and closes it; a cancelled run changes nothing.
The issue is found by its label and its marker or title, and the oldest one is
reused, so every run updates the same issue. Each comment carries the run
attempt's marker, so rerunning the job never repeats it. Keep the label: without
it the next failure opens a new issue. The issue carries no aster-automation
incident marker, so CI Diagnostics leaves it alone.

After a successful publish, the adoption job runs aster-automation's
forge-adoption-issues mode on the release commit. Each repository listed in
forgeAdoption.subscribers of .github/aster-automation.json whose default-branch
Cargo.lock locks an older version of a published crate gets one adoption issue
(updated on reruns) with the crates, the upgrade command, breaking changes and
the clippy contract entries the update starts to require. To subscribe a
repository, add it to that list and to the job's App token repositories; the
AsterCommunity Automation App must be installed on it with issues write. The
subscriber must already have the forgeAdoption.label label (Dependencies);
reruns find the issue through that label, so removing it from an adoption issue
makes the next run open a duplicate.

One-time setup: configure ASTER_PACKAGE_PUBLISHER_APP_ID (Variable or Secret),
ASTER_PACKAGE_PUBLISHER_PRIVATE_KEY (Secret), and each
crate's trusted publisher for forge-release.yml with environment crates-io.
The App needs repository contents and pull requests write permissions; its
commits trigger ordinary CI. No long-lived crates.io token is required.
Security releases remain explicitly selected through maintainer version bumps.

Local checks:

```sh
cargo test --locked --manifest-path tools/forge-release/Cargo.toml --all-targets
cargo clippy --locked --manifest-path tools/forge-release/Cargo.toml --all-targets -- -D warnings
node --test .github/scripts/forge-release.test.cjs
actionlint -ignore 'unexpected key "queue" for "concurrency" section'
```

Push CI concurrency groups include the commit SHA; only superseded PR runs are
cancelled. This applies to reusable workflows too (`template.yml`): inside a call, `github.workflow` and `github.ref` are the
caller's, so a group keyed only on them let a newer master push cancel the
previous push's job and fail its Required Rust CI gate. Preparation and publication share a queue with queue: max so pending
releases are retained. GitHub supports this field; actionlint 1.7.12 does not yet
recognize it, so the local command exempts only that exact schema diagnostic.
