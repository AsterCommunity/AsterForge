#!/usr/bin/env python3
"""Re-run a master CI run whose only failures are GitHub-hosted runner cancellations.

GitHub occasionally cancels a job before any step runs because no hosted runner was acquired
("The job was not acquired by Runner of type hosted even after multiple attempts"). That is an
infrastructure failure, not a code failure: the run concludes `failure`, and release gates
that require the exact push run to be `success` wait forever unless someone re-runs it.

This script runs on `workflow_run` completion on master. It re-runs the failed jobs of a run only
when the run is for the current master commit, no real job failure occurred, and at least one job
is a runner-allocation cancellation (cancelled, no runner, no steps, annotation names the runner).
It gives up after MAX_RUN_ATTEMPTS total attempts so an unavailable runner pool cannot loop.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from collections.abc import Iterable

# Annotation GitHub attaches to a job cancelled because no hosted runner was ever acquired.
RUNNER_REFUSAL = "was not acquired by Runner of type hosted"
# Rollup jobs repeat the outcome of other jobs; classify the jobs that actually ran.
AGGREGATE_JOBS = frozenset({"Required Rust CI"})
REAL_FAILURE_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure"})
# Initial attempt plus two re-runs.
MAX_RUN_ATTEMPTS = 3


def runner_refusal(job: dict) -> bool:
    """True when the job was cancelled before any runner or step executed, by runner shortage."""
    annotations = job.get("annotations") or []
    return (
        job.get("conclusion") == "cancelled"
        and not job.get("runner_name")
        and not job.get("steps")
        and any(RUNNER_REFUSAL in str(message) for message in annotations)
    )


def classify(jobs: Iterable[dict]) -> tuple[list[dict], list[dict]]:
    """Split a run's jobs into real failures and runner-allocation cancellations."""
    jobs = list(jobs)
    real = [
        job
        for job in jobs
        if job.get("name") not in AGGREGATE_JOBS and job.get("conclusion") in REAL_FAILURE_CONCLUSIONS
    ]
    infra = [job for job in jobs if runner_refusal(job)]
    return real, infra


def should_retry(run: dict, jobs: Iterable[dict], master_sha: str) -> tuple[bool, str]:
    """Whether to re-run the failed jobs of `run`, and why."""
    if run.get("head_branch") != "master":
        return False, "not a master run"
    if run.get("head_sha") != master_sha:
        return False, "run is not the current master commit"
    attempt = run.get("run_attempt", 1)
    if attempt >= MAX_RUN_ATTEMPTS:
        return False, f"attempt {attempt} reached the retry limit ({MAX_RUN_ATTEMPTS})"
    real, infra = classify(jobs)
    if real:
        names = ", ".join(job["name"] for job in real)
        return False, f"real job failure(s): {names}"
    if not infra:
        return False, "no runner-allocation cancellations"
    names = ", ".join(job["name"] for job in infra)
    return True, f"runner-allocation cancellation(s): {names}"


def gh_api(path: str, method: str = "GET", payload: dict | None = None, paginate: bool = False) -> object:
    command = ["gh", "api", "--method", method]
    if paginate:
        command += ["--paginate", "--slurp"]
    command.append(path)
    if payload is not None:
        command += ["--input", "-"]
    completed = subprocess.run(
        command,
        input=json.dumps(payload) if payload is not None else None,
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode != 0:
        raise SystemExit(f"gh api {method} {path} failed: {completed.stderr.strip()}")
    return json.loads(completed.stdout) if completed.stdout.strip() else None


def check_run_annotations(repo: str, job: dict) -> list[str]:
    url = job.get("check_run_url")
    check_run_id = url.rstrip("/").split("/")[-1] if url else str(job["id"])
    annotations = gh_api(f"repos/{repo}/check-runs/{check_run_id}/annotations")
    return [item.get("message", "") for item in annotations or []]


def attach_annotations(repo: str, jobs: Iterable[dict]) -> list[dict]:
    """Copy jobs, attaching the check-run annotation messages to cancelled jobs."""
    attached = []
    for job in jobs:
        copied = dict(job)
        if copied.get("conclusion") == "cancelled":
            copied["annotations"] = check_run_annotations(repo, copied)
        attached.append(copied)
    return attached


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--run-id", type=int, required=True)
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    repo = os.environ["GITHUB_REPOSITORY"]
    run = gh_api(f"repos/{repo}/actions/runs/{args.run_id}")
    pages = gh_api(f"repos/{repo}/actions/runs/{args.run_id}/jobs?per_page=100", paginate=True)
    jobs = attach_annotations(repo, (job for page in pages for job in page["jobs"]))
    master = gh_api(f"repos/{repo}/commits/master")
    allowed, reason = should_retry(run, jobs, master["sha"])
    print(f"run {args.run_id}: {reason}")
    if not allowed:
        return 0
    if args.dry_run:
        print("dry run: not re-running")
        return 0
    gh_api(f"repos/{repo}/actions/runs/{args.run_id}/rerun-failed-jobs", method="POST")
    print(f"re-ran failed jobs of run {args.run_id}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
