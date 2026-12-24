"""Tests for re-running only runner-allocation cancellations."""

import importlib.util
import subprocess
import sys
from pathlib import Path
from unittest import mock

import pytest

spec = importlib.util.spec_from_file_location(
    "retry_infra_cancellations", Path(__file__).with_name("retry-infra-cancellations.py")
)
retry = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = retry
spec.loader.exec_module(retry)

MASTER = "a" * 40


def job(name, conclusion, **extra):
    return {
        "name": name,
        "conclusion": conclusion,
        "steps": [{"name": "run"}],
        "runner_name": "GitHub Actions 1",
        **extra,
    }


def refused(name):
    return {
        "name": name,
        "conclusion": "cancelled",
        "steps": [],
        "runner_name": "",
        "annotations": [
            "The job was not acquired by Runner of type hosted even after multiple attempts",
            "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times.",
        ],
    }


def run(**extra):
    return {
        "name": "Rust CI",
        "event": "push",
        "head_branch": "master",
        "head_sha": MASTER,
        "head_repository": {"full_name": "org/forge"},
        "run_attempt": 1,
        "status": "completed",
        "conclusion": "failure",
        **extra,
    }


def rollup():
    return job(
        "Required Rust CI", "failure", steps=[{"name": "Require all applicable checks", "conclusion": "failure"}]
    )


class TestClassification:
    def test_runner_refusal_needs_cancel_no_runner_no_steps_and_the_annotation(self):
        assert retry.runner_refusal(refused("batch/macos"))
        assert not retry.runner_refusal(job("batch/macos", "cancelled", steps=[], runner_name=""))
        assert not retry.runner_refusal(refused("x") | {"steps": [{"name": "run"}]})
        assert not retry.runner_refusal(refused("x") | {"runner_name": "GitHub Actions 1"})
        assert not retry.runner_refusal(refused("x") | {"conclusion": "failure"})

    def test_a_real_failure_wins_over_a_cancellation(self):
        jobs = [
            job("Crate tests / x/linux", "failure"),
            refused("Crate tests / batch/macos"),
            rollup(),
        ]
        real, infra = retry.classify(jobs)
        assert [item["name"] for item in real] == ["Crate tests / x/linux"]
        assert [item["name"] for item in infra] == ["Crate tests / batch/macos"]

    def test_the_aggregate_gate_alone_is_not_a_real_failure(self):
        real, infra = retry.classify([rollup(), refused("batch/macos")])
        assert real == []
        assert [item["name"] for item in infra] == ["batch/macos"]


class TestShouldRetry:
    def test_retries_only_a_refusal_on_the_current_master_commit(self):
        assert retry.should_retry(run(), [refused("batch/macos")], MASTER)[0]
        assert not retry.should_retry(run(head_branch="pull/1"), [refused("batch/macos")], MASTER)[0]
        assert not retry.should_retry(run(head_sha="b" * 40), [refused("batch/macos")], MASTER)[0]
        assert not retry.should_retry(run(run_attempt=3), [refused("batch/macos")], MASTER)[0]

    def test_never_retries_a_real_failure_or_a_plain_cancellation(self):
        assert not retry.should_retry(run(), [job("Crate tests / x/linux", "failure"), refused("batch/macos")], MASTER)[
            0
        ]
        assert not retry.should_retry(run(), [job("Crate tests / x/linux", "cancelled")], MASTER)[0]
        assert not retry.should_retry(run(), [job("Coverage", "success")], MASTER)[0]

    def test_only_a_verified_release_sha_can_be_retried_after_master_moves(self):
        release = "b" * 40
        jobs = [refused("batch/macos"), rollup()]
        for name in ("Rust CI", "Forge Release Checks"):
            source = run(head_sha=release, name=name, run_attempt=2)
            assert retry.should_retry(source, jobs, MASTER, release)[0]
            assert not retry.should_retry(source, jobs, MASTER, "c" * 40)[0]
            assert not retry.should_retry(source | {"event": "pull_request"}, jobs, MASTER, release)[0]
            assert not retry.should_retry(source | {"run_attempt": 3}, jobs, MASTER, release)[0]
        full = run(name="Rust Full Validation", event="schedule")
        assert retry.should_retry(full, jobs, MASTER)[0]
        assert not retry.should_retry(full | {"head_sha": release}, jobs, MASTER, release)[0]

    @pytest.mark.parametrize("other", ["cancelled", "timed_out", "failure", "startup_failure", "action_required", None])
    def test_mixed_cancellations_and_unknown_results_block_retry(self, other):
        assert not retry.should_retry(run(), [refused("mac"), job("linux", other)], MASTER)[0]
        assert not retry.should_retry(run(), [refused("mac"), job("Required Rust CI", other)], MASTER)[0]

    @pytest.mark.parametrize(
        "mode", ["retry", "dry-run", "advanced", "stale", "foreign", "exhausted", "pending", "superseded"]
    )
    def test_only_the_original_failed_attempt_can_be_retried(self, mode, monkeypatch):
        monkeypatch.setenv("GITHUB_REPOSITORY", "org/forge")
        monkeypatch.setenv("SOURCE_ATTEMPT", "1")
        monkeypatch.setattr(sys, "argv", ["retry", "--run-id", "42"] + (["--dry-run"] if mode == "dry-run" else []))
        source = run()
        if mode in ("pending", "superseded"):
            source["head_sha"] = "d" * 40
            monkeypatch.setenv("PENDING_RELEASE_SHA", source["head_sha"])
            monkeypatch.setenv("REVIEWED_MASTER", MASTER if mode == "pending" else "b" * 40)
        if mode == "foreign":
            source["head_repository"] = {"full_name": "fork/forge"}
        if mode in ("stale", "exhausted"):
            source["run_attempt"] = 2 if mode == "stale" else 3
            if mode == "exhausted":
                monkeypatch.setenv("SOURCE_ATTEMPT", "3")
        leaf = refused("mac") | {"id": 7}
        notes = [{"message": note} for note in leaf.pop("annotations")]
        latest = run(run_attempt=2) if mode == "advanced" else source
        responses = [source, [{"jobs": [rollup()]}, {"jobs": [leaf]}], notes, {"sha": MASTER}, latest, None]
        with mock.patch.object(retry, "gh_api", side_effect=responses) as api:
            assert retry.main() == 0
        writes = [call for call in api.call_args_list if call.kwargs.get("method") == "POST"]
        expected = mock.call("repos/org/forge/actions/runs/42/rerun-failed-jobs", method="POST")
        assert writes == ([expected] if mode in ("retry", "pending") else [])
        if mode in ("foreign", "stale", "exhausted"):
            api.assert_called_once_with("repos/org/forge/actions/runs/42")


class TestGitHubApiRetry:
    @pytest.mark.parametrize("status,attempts", [(403, 1), (404, 1), (429, 3), (500, 3), (502, 3), (503, 3), (504, 3)])
    def test_get_retry_budget(self, status, attempts):
        failed = mock.Mock(returncode=1, stderr=f"gh: failed (HTTP {status})")
        with (
            mock.patch.object(retry.subprocess, "run", return_value=failed) as request,
            mock.patch.object(retry.time, "sleep") as sleep,
            pytest.raises(SystemExit, match=str(status)),
        ):
            retry.gh_api("repos/org/forge/commits/master")
        assert request.call_count == attempts
        assert sleep.call_args_list == [mock.call(1), mock.call(2)][: attempts - 1]

    @pytest.mark.parametrize("method,attempts", [("GET", 3), ("POST", 1)])
    def test_timeout_never_replays_a_write(self, method, attempts):
        with (
            mock.patch.object(retry.subprocess, "run", side_effect=subprocess.TimeoutExpired("gh", 30)) as request,
            mock.patch.object(retry.time, "sleep"),
            pytest.raises(subprocess.TimeoutExpired),
        ):
            retry.gh_api("repos/org/forge/actions/runs/42", method=method)
        assert request.call_count == attempts

    def test_retries_a_transient_get_once(self):
        good = mock.Mock(returncode=0, stdout='{"ok": true}', stderr="")
        bad = mock.Mock(returncode=1, stdout="", stderr="gh: Server Error (HTTP 502)")
        with (
            mock.patch.object(retry.subprocess, "run", side_effect=[bad, good]) as request,
            mock.patch.object(retry.time, "sleep") as sleep,
        ):
            assert retry.gh_api("repos/org/forge/commits/master") == {"ok": True}
        assert request.call_count == 2
        sleep.assert_called_once_with(1)

    def test_never_retries_a_github_write(self):
        failed = mock.Mock(returncode=1, stdout="", stderr="gh: Server Error (HTTP 502)")
        with (
            mock.patch.object(retry.subprocess, "run", return_value=failed) as request,
            mock.patch.object(retry.time, "sleep") as sleep,
        ):
            with pytest.raises(SystemExit):
                retry.gh_api("repos/org/forge/actions/runs/42/rerun-failed-jobs", method="POST")
        request.assert_called_once()
        sleep.assert_not_called()
