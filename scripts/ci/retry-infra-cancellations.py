#!/usr/bin/env python3
"""Re-run a master CI run whose only failures are GitHub-hosted runner cancellations.

GitHub occasionally cancels a job before any step runs because no hosted runner was acquired
("The job was not acquired by Runner of type hosted even after multiple attempts"). That is an
infrastructure failure, not a code failure: the run concludes `failure`, and release gates
that require the exact push run to be `success` wait forever unless someone re-runs it.

Only the current master or the exact pending release identified by the trusted workflow is
eligible. Every failed leaf must be a confirmed pre-execution allocation refusal.
It gives up after MAX_RUN_ATTEMPTS total attempts so an unavailable runner pool cannot loop.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from collections.abc import Iterable

# Annotation GitHub attaches to a job cancelled because no hosted runner was ever acquired.
RUNNER_REFUSAL = "was not acquired by Runner of type hosted"
# Rollup jobs repeat the outcome of other jobs; classify the jobs that actually ran.
AGGREGATE_JOBS = frozenset({"Required Rust CI"})
# Initial attempt plus two re-runs.
MAX_RUN_ATTEMPTS = 3
MAX_GET_ATTEMPTS = 3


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
    blockers, infra = [], []
    for job in jobs:
        conclusion = job.get("conclusion")
        if conclusion in ("success", "skipped"):
            continue
        if job.get("name") in AGGREGATE_JOBS and conclusion == "failure":
            failed = [step["name"] for step in job["steps"] if step.get("conclusion") == "failure"]
            if failed == ["Require all applicable checks"]:
                continue
        if runner_refusal(job):
            infra.append(job)
        else:
            blockers.append(job)
    return blockers, infra


def should_retry(run: dict, jobs: Iterable[dict], master_sha: str, pending_sha: str = "") -> tuple[bool, str]:
    """Whether to re-run the failed jobs of `run`, and why."""
    if run.get("head_branch") != "master":
        return False, "not a master run"
    sha = run.get("head_sha") or ""
    if not re.fullmatch(r"[0-9a-f]{40}", sha) or run.get("conclusion") not in ("failure", "cancelled"):
        return False, "not a failed or cancelled commit"
    if run.get("name") == "Rust Full Validation":
        if run.get("event") not in ("workflow_dispatch", "schedule") or sha != master_sha:
            return False, "not a current full validation"
    elif run.get("name") not in ("Rust CI", "Forge Release Checks") or run.get("event") != "push":
        return False, "not a release-gating push"
    elif sha not in (master_sha, pending_sha):
        return False, "not the current master or the pending release commit"
    attempt = run["run_attempt"]
    if not 1 <= attempt < MAX_RUN_ATTEMPTS:
        return False, f"attempt {attempt} reached the retry limit ({MAX_RUN_ATTEMPTS})"
    blockers, infra = classify(jobs)
    if blockers:
        names = ", ".join(job["name"] for job in blockers)
        return False, f"failure or unconfirmed cancellation: {names}"
    if not infra:
        return False, "no runner-allocation cancellations"
    names = ", ".join(job["name"] for job in infra)
    return True, f"runner-allocation cancellation(s): {names}"


def gh_api(path: str, method: str = "GET", paginate: bool = False) -> object:
    command = ["gh", "api", "--method", method]
    if paginate:
        command += ["--paginate", "--slurp"]
    command.append(path)
    attempts = MAX_GET_ATTEMPTS if method == "GET" else 1
    for attempt in range(attempts):
        try:
            completed = subprocess.run(command, capture_output=True, text=True, timeout=30)
        except subprocess.TimeoutExpired:
            if attempt + 1 == attempts:
                raise
        else:
            if completed.returncode == 0:
                return json.loads(completed.stdout) if completed.stdout.strip() else None
            if attempt + 1 == attempts or not re.search(r"HTTP (?:429|500|502|503|504)\b", completed.stderr):
                raise SystemExit(f"gh api {method} {path} failed: {completed.stderr.strip()}")
        time.sleep(2**attempt)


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
        if copied.get("conclusion") == "cancelled" and not copied.get("runner_name") and not copied.get("steps"):
            copied["annotations"] = check_run_annotations(repo, copied)
        attached.append(copied)
    return attached


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--run-id", type=int, required=True)
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    repo = os.environ["GITHUB_REPOSITORY"]
    route = f"repos/{repo}/actions/runs/{args.run_id}"
    run = gh_api(route)
    attempt = run["run_attempt"]
    if (
        run["status"] != "completed"
        or (run.get("head_repository") or {}).get("full_name") != repo
        or not 1 <= attempt < MAX_RUN_ATTEMPTS
        or os.environ.get("SOURCE_ATTEMPT", str(attempt)) != str(attempt)
    ):
        print(f"run {args.run_id}: ineligible run or stale completion")
        return 0
    pages = gh_api(f"{route}/jobs?per_page=100", paginate=True)
    jobs = attach_annotations(repo, (job for page in pages for job in page["jobs"]))
    master = gh_api(f"repos/{repo}/commits/master")
    pending = os.environ.get("PENDING_RELEASE_SHA", "") if os.environ.get("REVIEWED_MASTER") == master["sha"] else ""
    allowed, reason = should_retry(run, jobs, master["sha"], pending)
    print(f"run {args.run_id}: {reason}")
    if not allowed:
        return 0
    if args.dry_run:
        print("dry run: not re-running")
        return 0
    latest = gh_api(route)
    if latest["status"] != "completed" or latest["run_attempt"] != attempt:
        print(f"run {args.run_id}: already retried")
        return 0
    gh_api(f"{route}/rerun-failed-jobs", method="POST")
    print(f"re-ran failed jobs of run {args.run_id}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
