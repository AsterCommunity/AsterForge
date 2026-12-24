# forge-release

Repository-local Rust release automation, isolated from Forge's publishable
workspace. Cargo metadata owns package/dependency identities; toml_edit changes
only local dependency requirements, preserving features, comments and package
versions.

## Normal workflow

1. Change a crate's package.version in your normal feature/fix PR. This is release
   intent. Do not bump downstream package versions just because they depend on it.
2. Run `forge-release sync` in the version PR and commit its dependency-only edits
   and Cargo.lock. Forge Release Checks runs `forge-release check` on the committed
   tree and rejects a stale pin or lock entry. Rust CI still syncs local pins in its
   disposable checkout (existing local package identities only, never missing
   third-party lock entries) and tests the changed crates and their transitive
   consumers. Fix incompatible APIs in the owning repositories; bump additional
   packages when you intend to publish their changes too.
3. After main CI succeeds, Prepare Forge release PR queries crates.io and opens or
   updates automation/forge-release. Its PR records dependency-only manifest edits,
   Cargo.lock and release-plan.json (format 2, anchored to `base_commit`, the master
   commit prepare ran on). Existing versions, including yanked versions, are never
   treated as new release intent. Registry failures abort preparation. Because
   `base_commit` changes with every master commit, any later master commit while
   versions remain unpublished produces a new plan and release PR; the merged
   release PR's own commit is skipped, so preparation is not recursive.
4. Review and merge that PR. Both Rust CI and Forge Release Checks must succeed
   for the exact merge SHA. Publication verifies that this SHA belongs to a merged
   release PR from this repository's automation branch which changes the release
   plan. CI completion dispatches a separate workflow_dispatch run with that fixed
   SHA, because crates.io rejects workflow_run OIDC identities. The dispatched run
   repeats the same gates and rejects a plan that is not format 2; `validate`
   requires `base_commit` to be an ancestor of the release commit and the plan to
   equal the workspace recomputation. There is no Rust Full Validation gate
   (`.github/CI.md` "Release automation"). A transient publish failure is retried
   by rerunning Publish Forge release plan with the same release SHA. A code or
   test failure is fixed on master, which produces a fresh release PR and merge
   SHA for the same unpublished versions without bumping any version again.
5. The publisher checks the entire explicit batch, verifies normalized package
   archives, then uploads in dependency order, including versioned dev dependencies. Cargo performs its
   usual per-package build verification and registry visibility wait. The tool
   then re-queries the registry without its preflight cache before reporting
   completion. A failed
   upload stops the run; it does not infer new releases or change version numbers.
6. After the batch publishes, the release workflow tags every crate in the plan's
   `publish_order` at the release commit as `<crate>/<version>` (for example
   `aster_forge_db/0.1.0-beta.1`). These tags are the released signal. A retry
   fills missing tags and leaves an existing tag at the same commit alone; a tag
   already pointing at another commit fails the run and is never moved.

Keep source fixes in normal PRs on master; do not add hand-written source commits
to the generated release branch, which the bot refreshes. For a security fix,
maintainers choose which consumer versions to bump and release. The tool cannot
prove compatibility or force external applications to upgrade.

## One-time setup

- Repository or organization Variable/Secret ASTER_PACKAGE_PUBLISHER_APP_ID
  and Secret ASTER_PACKAGE_PUBLISHER_PRIVATE_KEY for a
  GitHub App installed on this repository with Contents and Pull requests write
  permissions. Organization settings must grant AsterForge access. App-created release PRs trigger normal CI (GITHUB_TOKEN-created
  PRs do not normally start another workflow).
- Configure each crate's crates.io Trusted Publisher for this repository, workflow
  forge-release.yml, and GitHub environment crates-io. The workflow exchanges
  GitHub OIDC for a temporary token only after the review and CI gates pass.
  Enable "Require trusted publishing for all new versions" after configuring
  the publisher to reject uploads using ordinary API tokens.
- Require the normal CI gates on master. No workflow auto-merges release PRs.

These settings are external prerequisites; adding workflow files does not set up
an App or authorize a crates.io publisher.

## Local commands

Run from the repository root:

```sh
cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- check
cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- plan \
  --changed aster_forge_http --format json
cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- prepare --auto --dry-run
cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- prepare --auto
```

check verifies the internal dependency pins and the local Cargo.lock entries, and
that no publishable crates form a dependency cycle. It counts every internal edge,
dev and build ones included, as versioned, because that is the graph prepare
produces: prepare pins every internal path dependency, and crates.io needs every
versioned dependency, dev ones too, published first. So two crates in a cycle can
never ship in one batch. prepare only notices this after merge, and only when both
crates are selected, so check rejects it on the change that adds the edge and lists
each cycle's edges with their kinds, for example
`aster_forge_db -> aster_forge_test (dev); aster_forge_test -> aster_forge_db (dev)`.
Remove one edge: when it exists only for a test, move that test into the crate that
depends on the other. Forge Release Checks runs check on the committed tree (no
sync) on every pull request that changes a manifest, Cargo.lock or the tool.

For an explicit subset, use prepare --package NAME... instead of --auto. Prepare
refuses already-published versions and regressions within the same release line;
maintenance releases on older lines remain possible. It updates inherited,
renamed, target-specific and direct local path dependencies, including dev/build
requirements. It never increments a package.version. Concurrent manifest edits
are detected before writes; Cargo resolution failures leave edits visible for
repair and do not write a fresh release plan. Apply mode records the current Git
HEAD as `base_commit` in release-plan.json; review the diff before committing.

```sh
cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- validate
cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- publish --dry-run
```

Dry-run creates .crate archives, extracts them, and compiles their normalized
contents with only other reviewed batch archives patched in. This avoids Cargo
1.95's multi-package temporary-registry checksum error without substituting
unpackaged workspace sources or uploading dependencies for a PR check.

For a rate limit or partial failure, honor the registry's retry time, then
manually rerun Publish Forge release plan with the full original merge SHA.
Already-published versions are skipped; yanked versions abort. Retrying checks the
same reviewed plan and CI evidence. No automatic busy retry loop or forced yank
is performed. Only the publish command without --dry-run can upload. `validate`
and `publish` refuse a plan whose `base_commit` is not an ancestor of the checked
out commit (fetch full history when running against a release commit).

## Validation

Tests use synthetic graphs, temporary Cargo workspaces, a local HTTP registry,
and fake publishers. They cover dependency kinds and cycles (including the
workspace-wide cycle check), renamed and
platform-specific declarations, unpublished/private/yanked versions, registry
errors, concurrent edits, archive contents, partial publication retries and
exact-commit workflow gates. Forge Release Checks runs the Rust suite on three
operating systems. No test uploads a crate or needs production credentials.
