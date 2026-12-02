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
workflows conservatively select every crate. Known feature-test scripts select
their owning contracts; selector/policy and unknown scripts fall back to every
crate. Unknown/removed crate paths also fall back to every crate. Root
documentation changes skip Rust compilation.

Changes to `release-plan.json` select workspace validation, including the three-platform
filesystem suite, so publication cannot rely only on package/archive compilation checks.

| Workflow | Scope |
| --- | --- |
| `rust-crate.yml` | Reusable per-crate MSRV check, default-feature tests, and stable Clippy with default and with all features (`aster_forge_auth` excluded: its exclusive JWT backends are linted per backend in `rust-auth.yml`); `aster_forge_db_migration` also runs its feature-gated Forge table migration, adoption and schema-equals-entity tests, `aster_forge_db` checks that each table feature builds without the migration crate or `aster_forge_metrics` (`scripts/ci/check-db-runtime-isolation.py`), and `aster_forge_metrics` runs its `db`-feature recorder and `db.client.*` contract tests; rustdoc as docs.rs builds it (see below). Other feature test matrices stay in dedicated contracts or full validation |
| `rust-panic.yml` | Filesystem behavior on Linux/macOS/Windows: panic install/private files, utils/task cleanup, fixture locks/publication, and audit recovery |
| `rust-process.yml` | Process contract on three OSes, plus nonzero-test Miri gate |
| `rust-auth.yml` | Exclusive JWT backends, platform tests and isolated consumers |
| `rust-http-crypto.yml` | Isolated HTTP/crypto consumer feature contracts |
| `rust-xml.yml` | XML fuzz harness build |
| `cloud-files.yml` | Selected Cloud Files packages, native platform fixtures and Miri |
| `template.yml` | Generated service checked against this checkout via a local Git-dependency patch |
| `rust-full.yml` | Weekly/manual workspace MSRV, coverage, complete feature matrix, rustdoc of every crate with docs.rs features, and all specialized workflows |

Template selection reads Forge dependencies from the template manifest, so a
panic change also verifies the generated service, while an unrelated Cloud Files
change does not. A Cloud Files core change selects all dependent platform crates;
a platform-only change selects that platform and its Miri tests.

## Rustdoc as docs.rs builds it

The API reference is published by docs.rs, so every selected crate's rustdoc is
built the way docs.rs will build it, with `RUSTDOCFLAGS=-D warnings`:
`scripts/ci/docs-rs-rustdoc.py <package>` runs `cargo doc --no-deps` with the
features, `no-default-features` and `default-target` from the crate's
`[package.metadata.docs.rs]` (default features when it has none). Generic crates
run it in `rust-crate.yml`; crates routed to dedicated workflows run it there on
one runner: auth (Ubuntu, AWS-LC, next to the per-backend rustdoc builds that stay
in `rust-auth.yml`), panic and process (Ubuntu), and each Cloud Files package in
its own `cloud-files.yml` job. `aster_forge_cloud_files_windows` documents
`x86_64-pc-windows-msvc`, so it runs natively on the Windows job; full
validation cross-builds it with `--all`. All of these jobs already feed
`Required Rust CI`. `test_docs_rs_rustdoc.py` fails when a dedicated package has
no rustdoc step. docs.rs itself uses nightly and `--cfg docsrs`; this check uses
the CI toolchain.

## Documentation site

`docs-check.yml` (`Docs Check`) runs `bun install --frozen-lockfile` and
`bun run docs:build` on pull requests that touch `docs/**`, the workspace or
crate manifests (the build checks `docs/src/lib/crates.ts` against the
workspace) or the docs workflows. The build validates links and runs
`docs/scripts/check-routes.mjs`; no Rust toolchain is installed. It is listed
under `workflows` in `.github/aster-automation.json` and subscribed by
`ci-diagnostics.yml`, so PR Gate waits for it on matching pull requests.
`docs-deploy.yml` runs the same build on master and publishes it.

Workspace coverage/Codecov reports run in full validation, not on every PR.
Scheduled dependency auditing retains its own workflow. New workspace members automatically join selection and generic crate
checks; add a dedicated workflow only for additional platform or feature rules.

SQLx 0.9.1 resolves libsqlite3-sys 0.40.0, so the old SQLite advisory
exception has been removed. The `[advisories] ignore` list in `deny.toml`
records the remaining upstream exceptions and removal conditions. Public APIs
and database timestamp encoding continue to use chrono; RUSTSEC-2026-0543 is
temporarily accepted through a scoped exception tracked in #75, not marked
remediated.

Validate changes locally:

```sh
python3 -m unittest discover -s scripts/ci -p 'test_*.py' -v
python3 scripts/ci/docs-rs-rustdoc.py --all   # needs the x86_64-pc-windows-msvc target
(cd docs && bun install --frozen-lockfile && bun run docs:build)
actionlint -ignore 'unexpected key "queue" for "concurrency" section'
git diff --check
```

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
Forge Release Checks validates the tool on Linux/macOS/Windows and verifies a
changed release plan against normalized package archives. Publication requires
both Rust CI and Forge Release Checks to succeed for the exact merge SHA, plus
a same-repository, merged automation/forge-release PR that changes the plan.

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
cancelled. This applies to reusable workflows too (`cloud-files.yml`,
`template.yml`): inside a call, `github.workflow` and `github.ref` are the
caller's, so a group keyed only on them let a newer master push cancel the
previous push's job and fail its Required Rust CI gate. Preparation and publication share a queue with queue: max so pending
releases are retained. GitHub supports this field; actionlint 1.7.12 does not yet
recognize it, so the local command exempts only that exact schema diagnostic.
