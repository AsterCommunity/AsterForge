"""The required checks, reusable jobs and release gate share one exact matrix contract."""

import importlib.util
import json
import math
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("crate_test_plan", Path(__file__).with_name("crate-test-plan.py"))
plan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(plan)


def test_master_pushes_keep_sha_specific_ci_and_reusable_workflows_have_no_cancel_group():
    rust = (ROOT / ".github/workflows/rust.yml").read_text()
    template = (ROOT / ".github/workflows/template.yml").read_text()

    assert "group: rust-ci-${{ github.event_name == 'pull_request' && github.ref || github.sha }}" in rust
    assert "cancel-in-progress: ${{ github.event_name == 'pull_request' }}" in rust
    for reusable in (template, (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()):
        assert re.search(r"(?m)^\s*concurrency:", reusable) is None
    release = (ROOT / ".github/workflows/forge-release-checks.yml").read_text()
    assert (
        "group: forge-release-checks-${{ github.event_name == 'pull_request' && github.ref || github.sha }}" in release
    )
    assert "cancel-in-progress: ${{ github.event_name == 'pull_request' }}" in release


def test_only_a_complete_dependency_patch_is_published_between_workflow_jobs():
    action = (ROOT / ".github/actions/sync-forge-dependencies/action.yml").read_text()
    workflow = (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()
    ordinary = (ROOT / ".github/workflows/rust.yml").read_text()
    full = (ROOT / ".github/workflows/rust-full.yml").read_text()

    for producer in (ordinary, full):
        assert "share: 'true'" in producer
        assert "snapshot: ${{ steps.sync.outputs.snapshot }}" in producer
    assert "snapshot: ${{ needs.changes.outputs.snapshot }}" in ordinary
    assert "snapshot: ${{ needs.crate-test-matrix.outputs.snapshot }}" in full
    assert "!endsWith(steps.snapshot.outputs.id, '-clean')" in action
    assert "!endsWith(inputs.snapshot, '-clean')" in workflow
    assert "sync-forge-dependencies" not in workflow
    assert "name: forge-sync-${{ steps.snapshot.outputs.id }}" in action
    assert "if-no-files-found: error" in action
    assert "forge-sync-${{ inputs.snapshot }}" in workflow
    assert 'dependency_snapshot.py --restore "$SNAPSHOT"' in workflow
    assert "run: cargo run --locked --manifest-path tools/forge-release/Cargo.toml -- sync --locked" in action


def test_generated_service_and_release_checks_are_not_given_a_local_sync_patch():
    template = (ROOT / ".github/workflows/template.yml").read_text()
    release = (ROOT / ".github/workflows/forge-release-checks.yml").read_text()

    for source in (template, release):
        assert "dependency_snapshot.py" not in source
        assert "sync-forge-dependencies" not in source.split("jobs:\n", 1)[1]
    assert "--manifest-path tools/forge-release/Cargo.toml -- check" in release


@pytest.mark.parametrize("count", [19, 20, 21, 22, 23, 28, 39, 40, 41, 42, 60, 61])
def test_split_keeps_the_same_job_budget_and_order(count):
    sets = [plan.GENERIC, plan.FEATURE_TESTS, *(f"case-{index}" for index in range(count - 2))]
    job = {
        "name": "probe/linux",
        "os": "linux",
        "package": "probe",
        "toolchain": "stable",
        "components": "clippy",
        "msrv": "1.95.0",
        "services": ["mysql", "postgres"],
        "sets": sets,
    }
    jobs = plan.batched(plan.split(job))
    assert len(jobs) == math.ceil(count / plan.MAX_SETS_PER_JOB)
    assert jobs[0]["sets"] == (sets if count <= plan.MAX_SETS_PER_JOB else [plan.GENERIC, plan.FEATURE_TESTS])
    assert [part["msrv"] for part in jobs] == [job["msrv"], *([""] * (len(jobs) - 1))]
    actual = []
    for part in jobs:
        assert all(part[key] == job[key] for key in ("services", "components", "toolchain", "os"))
        assert len(part["sets"]) <= plan.MAX_SETS_PER_JOB
        assert bool(part["sets"]) != bool(part["batch"])
        actual.extend((part["package"], name) for name in part["sets"])
        actual.extend((pair["package"], pair["set"]) for pair in part["batch"])
    assert actual == [("probe", name) for name in sets]


def test_real_matrix_preserves_every_set_and_limits_cache_writers(capsys):
    assert plan.main(["--list"]) == 0
    jobs = json.loads(capsys.readouterr().out)
    assert {job["name"] for job in jobs if job["cache"]} == plan.CACHE_JOBS
    assert len(plan.CACHE_JOBS) == 6
    assert len({job["name"] for job in jobs}) == len(jobs)
    linux_batches = [job for job in jobs if job["name"].startswith("batch/linux/")]
    assert linux_batches
    for job in linux_batches:
        assert 2 <= len({pair["package"] for pair in job["batch"]}) <= 4
    expected = []
    packages, root = plan.workspace(None)
    for package in packages:
        expected.append((package["name"], plan.GENERIC, "linux", "stable"))
        if plan.feature_configs(package):
            expected.append((package["name"], plan.FEATURE_TESTS, "linux", "stable"))
        for declared in plan.plans(package, root)[0]:
            for platform in declared["os"]:
                expected.append((package["name"], declared["name"], platform, plan.toolchain(package, declared)))
    actual = []
    for job in jobs:
        assert job["runner"] == plan.RUNNERS[job["os"]]
        assert len(job["sets"]) <= plan.MAX_SETS_PER_JOB
        assert bool(job["batch"]) != bool(job["sets"])
        actual.extend((job["package"], name, job["os"], job["toolchain"]) for name in job["sets"])
        actual.extend((pair["package"], pair["set"], job["os"], job["toolchain"]) for pair in job["batch"])
    assert sorted(actual) == sorted(expected)
    source = (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()
    assert "if: ${{ matrix.cache }}" in source
    assert "save-if: ${{ github.event_name == 'push' && github.ref == 'refs/heads/master' }}" in source
    assert "shared-key: crate-${{ matrix.name }}-${{ matrix.toolchain }}" in source
    assert "cache-on-failure: true" not in source


def linux_job(index, size=1, msrv="1.95.0"):
    return {
        "name": f"probe{index}/linux",
        "package": f"probe{index}",
        "os": "linux",
        "runner": "ubuntu-latest",
        "toolchain": "stable",
        "components": "clippy",
        "msrv": msrv,
        "services": [],
        "sets": [plan.GENERIC, plan.FEATURE_TESTS, "extra", "long"][:size],
    }


def test_only_large_linux_matrices_batch_and_keep_ineligible_jobs_separate():
    windows = {**linux_job(20), "os": "windows", "runner": "windows-latest", "name": "probe20/windows"}
    independent = [
        {**linux_job(0), "services": ["mysql"]},
        {**linux_job(1), "toolchain": "nightly"},
        {**linux_job(2), "toolchain": "1.95.0"},
        linux_job(3, size=4),
        {**linux_job(4), "name": "aster_forge_auth/linux"},
        windows,
    ]
    jobs = independent + [linux_job(index) for index in range(5, 20)]
    assert plan.batched(jobs) == [{**job, "batch": []} for job in jobs]
    large = plan.batched([*jobs, linux_job(21, size=3)])
    assert [job for job in large if not job["batch"]] == [{**job, "batch": []} for job in independent]
    assert len(large) == len(independent) + 4


def test_linux_batches_bound_members_even_when_set_counts_are_skewed():
    sizes = [3, 3, 1, 3, 1, 1, 1]
    jobs = [linux_job(index, size) for index, size in enumerate(sizes)]
    jobs.extend(linux_job(index, size=4) for index in range(7, 21))
    batches = [job["batch"] for job in plan.batched(jobs) if job["batch"]]
    assert sorted(len({pair["package"] for pair in batch}) for batch in batches) == [3, 4]
    assert sorted(len(batch) for batch in batches) == [6, 7]


def test_linux_batch_names_and_toolchains_are_distinct_across_extra_msrv_versions():
    jobs = [linux_job(index, msrv=version) for index, version in enumerate(["", "1.95.0", "1.96.0"] * 7)]
    batches = plan.batched(jobs)
    assert len(batches) == len({job["name"] for job in batches}) == 6
    versions = {job["package"]: job["msrv"] for job in jobs}
    for job in batches:
        assert {versions[pair["package"]] for pair in job["batch"]} == {job["msrv"]}

    lone = linux_job(21, msrv="1.97.0")
    assert {**lone, "batch": []} in plan.batched([*jobs, lone])


def test_sharding_preserves_job_count_and_leaves_the_feature_tests_in_the_first_part():
    for count in (20, 21, 28, 39, 40, 41, 59, 60, 61):
        values = [plan.GENERIC, plan.FEATURE_TESTS, *(f"set-{index}" for index in range(count - 2))]
        group = {
            "name": "probe/linux",
            "package": "probe",
            "os": "linux",
            "toolchain": "stable",
            "runner": "ubuntu-latest",
            "msrv": "1.95.0",
            "components": "clippy",
            "services": ["mysql", "postgres"],
            "sets": values,
        }
        jobs = plan.split(group)
        assert len(jobs) == math.ceil(count / plan.MAX_SETS_PER_JOB)
        assert jobs[0]["sets"] == (values if count <= plan.MAX_SETS_PER_JOB else values[:2])
        assert jobs[0]["msrv"] == "1.95.0"
        assert all(job["msrv"] == "" for job in jobs[1:])
        normalized = plan.batched(jobs)
        actual = [name for job in normalized for name in job["sets"]]
        actual.extend(pair["set"] for job in normalized for pair in job["batch"])
        assert actual == values
        assert all(job["services"] == group["services"] for job in normalized)
