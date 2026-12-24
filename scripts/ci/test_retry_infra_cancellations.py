"""Tests for re-running only runner-allocation cancellations."""

import importlib.util
import sys
from pathlib import Path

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
    return {"head_branch": "master", "head_sha": MASTER, "run_attempt": 1, "conclusion": "failure", **extra}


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
            job("Required Rust CI", "failure"),
        ]
        real, infra = retry.classify(jobs)
        assert [item["name"] for item in real] == ["Crate tests / x/linux"]
        assert [item["name"] for item in infra] == ["Crate tests / batch/macos"]

    def test_the_aggregate_gate_alone_is_not_a_real_failure(self):
        real, infra = retry.classify([job("Required Rust CI", "failure"), refused("batch/macos")])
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
