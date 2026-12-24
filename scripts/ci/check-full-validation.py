#!/usr/bin/env python3
"""Track Rust Full Validation failures on master in one issue (#268).

Rust Full Validation is a periodic/manual health check, not a release gate: publication requires
only the release commit's push CI. This script keeps a red Full Validation visible in the single
tracking issue "Rust Full Validation is failing on master": a failed run opens (or reopens) the
issue and comments the run and its failed jobs; a passing run comments and closes it. Every
comment carries the run attempt's marker, so a rerun of the job never repeats one. A run with no
real failure (cancelled or skipped) leaves the issue unchanged.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
from collections.abc import Iterable
from dataclasses import dataclass
from urllib.parse import quote

WORKFLOW = "rust-full.yml"
WORKFLOW_NAME = "Rust Full Validation"
BRANCH = "master"

TRACKING_TITLE = "Rust Full Validation is failing on master"
TRACKING_LABEL = "CI: Failure"
TRACKING_MARKER = "<!-- asterforge-full-validation-tracking -->"
FAILED_JOB_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure"})


@dataclass(frozen=True)
class RunRef:
    id: int
    attempt: int
    url: str
    sha: str

    @property
    def marker(self) -> str:
        return f"<!-- full-validation-run:{self.id}/{self.attempt} -->"

    def describe(self) -> str:
        return f"[run {self.id}, attempt {self.attempt}]({self.url}) on `{self.sha}`"


@dataclass(frozen=True)
class Action:
    kind: str  # "create", "reopen", "comment" or "close"
    body: str = ""


def run_outcome(jobs: Iterable[dict]) -> str | None:
    """`failure` when any job failed, `success` when every job succeeded, otherwise None.

    A real failure wins over cancelled jobs: a run with one failed crate test and a cancelled
    runner-allocation job is a failure, not a cancelled run.
    """
    # The tracking job itself is still running when it reads the list; ignore unfinished jobs.
    conclusions = [job.get("conclusion") for job in jobs if job.get("conclusion") is not None]
    if any(conclusion in FAILED_JOB_CONCLUSIONS for conclusion in conclusions):
        return "failure"
    if conclusions and all(conclusion in {"success", "skipped"} for conclusion in conclusions):
        return "success"
    return None


def failed_jobs(jobs: Iterable[dict]) -> list[dict]:
    return [job for job in jobs if job.get("conclusion") in FAILED_JOB_CONCLUSIONS]


def tracking_issue(issues: Iterable[dict]) -> dict | None:
    """The one tracking issue, open or closed: the oldest with the marker or the title."""
    candidates = [
        issue
        for issue in issues
        if "pull_request" not in issue
        and (TRACKING_MARKER in (issue.get("body") or "") or issue.get("title") == TRACKING_TITLE)
    ]
    return min(candidates, key=lambda issue: issue["number"], default=None)


def failure_text(run: RunRef, jobs: list[dict]) -> str:
    listed = "\n".join(f"- [{job['name']}]({job['html_url']}): {job['conclusion']}" for job in jobs)
    return f"{WORKFLOW_NAME} failed: {run.describe()}.\n\nFailed jobs:\n\n{listed or '- (none reported)'}"


def tracking_actions(
    outcome: str | None, issue: dict | None, seen: Iterable[str], run: RunRef, jobs: list[dict]
) -> list[Action]:
    """What to do with the tracking issue; `seen` are the issue's body and comment bodies."""
    if outcome is None or any(run.marker in text for text in seen):
        return []
    if outcome == "failure":
        if issue is None:
            body = (
                f"{TRACKING_MARKER}\n{run.marker}\n"
                f"The scheduled or dispatched `{WORKFLOW}` run on `{BRANCH}` failed. The workflow "
                f"comments here on every failed run and closes this issue when a run passes; it reuses "
                f"this issue, so keep the title or the marker and the `{TRACKING_LABEL}` label.\n\n"
                f"{failure_text(run, jobs)}\n"
            )
            return [Action("create", body)]
        reopen = [Action("reopen")] if issue.get("state") != "open" else []
        return [*reopen, Action("comment", f"{run.marker}\n{failure_text(run, jobs)}\n")]
    if issue is not None and issue.get("state") == "open":
        return [
            Action("comment", f"{run.marker}\n{WORKFLOW_NAME} passed: {run.describe()}. Closing.\n"),
            Action("close"),
        ]
    return []


def gh_api(path: str, method: str = "GET", payload: dict | None = None) -> object:
    command = ["gh", "api", "--method", method, path]
    if method == "GET":
        command[2:2] = ["--paginate", "--slurp"]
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


def track(run_id: int, attempt: int) -> int:
    repo = os.environ["GITHUB_REPOSITORY"]
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    run = RunRef(run_id, attempt, f"{server}/{repo}/actions/runs/{run_id}/attempts/{attempt}", os.environ["GITHUB_SHA"])
    pages = gh_api(f"repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
    jobs = [job for page in pages for job in page["jobs"]]
    outcome = run_outcome(jobs)
    if outcome is None:
        print("The run was cancelled or skipped jobs; the tracking issue is left unchanged.")
        return 0
    failed = failed_jobs(jobs)
    pages = gh_api(f"repos/{repo}/issues?state=all&per_page=100&labels={quote(TRACKING_LABEL)}")
    issue = tracking_issue(item for page in pages for item in page)
    seen = []
    if issue is not None:
        pages = gh_api(f"repos/{repo}/issues/{issue['number']}/comments?per_page=100")
        seen = [issue.get("body") or "", *(comment.get("body") or "" for page in pages for comment in page)]
    for action in tracking_actions(outcome, issue, seen, run, failed):
        if action.kind == "create":
            created = gh_api(
                f"repos/{repo}/issues",
                "POST",
                {"title": TRACKING_TITLE, "body": action.body, "labels": [TRACKING_LABEL]},
            )
            print(f"Opened {created['html_url']}")
            continue
        number = issue["number"]
        if action.kind == "comment":
            gh_api(f"repos/{repo}/issues/{number}/comments", "POST", {"body": action.body})
        else:
            state = {"reopen": {"state": "open"}, "close": {"state": "closed", "state_reason": "completed"}}
            gh_api(f"repos/{repo}/issues/{number}", "PATCH", state[action.kind])
        print(f"{action.kind}: {issue['html_url']}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    track_parser = commands.add_parser("track", help="update the tracking issue from the run's jobs")
    track_parser.add_argument("--run-id", type=int, required=True)
    track_parser.add_argument("--run-attempt", type=int, required=True)
    args = parser.parse_args()
    return track(args.run_id, args.run_attempt)


if __name__ == "__main__":
    raise SystemExit(main())
