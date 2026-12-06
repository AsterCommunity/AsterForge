#!/usr/bin/env python3
"""Rust Full Validation on master as a release requirement and a tracked failure (#268).

`gate` runs in "Publish Forge release plan" before credentials are requested. It allows the
release only when the most recent completed `rust-full.yml` run on master succeeded on the
release commit, or on an ancestor of it with no change to a release input since.

`track` runs as the last job of `rust-full.yml` on master. A failed run opens (or reopens) the
single tracking issue and comments the run and its failed jobs; a passing run comments and closes
it. Every comment carries the run attempt's marker, so a rerun of the job never repeats one.
"""

from __future__ import annotations

import argparse
import json
import os
import posixpath
import subprocess
import sys
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = "rust-full.yml"
WORKFLOW_NAME = "Rust Full Validation"
BRANCH = "master"
# `cargo package` (what forge-release archives and uploads) writes the normalized manifest from
# the workspace manifest and ships the workspace lockfile, so these are inputs of every crate.
WORKSPACE_INPUTS = frozenset({"Cargo.toml", "Cargo.lock"})
RELEASE_PLAN = "release-plan.json"
LISTED_PATHS = 20

TRACKING_TITLE = "Rust Full Validation is failing on master"
TRACKING_LABEL = "CI: Failure"
TRACKING_MARKER = "<!-- asterforge-full-validation-tracking -->"
FAILED_JOB_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure"})


# --- Release gate -------------------------------------------------------------------------------


@dataclass(frozen=True)
class Decision:
    allowed: bool
    message: str


def owner(path: str, package_dirs: frozenset[str]) -> str | None:
    """The package whose manifest directory is the nearest ancestor of `path`."""
    parent = posixpath.dirname(path)
    while parent:
        if parent in package_dirs:
            return parent
        parent = posixpath.dirname(parent)
    return None


def package_dirs(manifests: Iterable[str]) -> frozenset[str]:
    """The directories holding a `Cargo.toml`, from a tree's manifest paths (the root excluded)."""
    return frozenset({posixpath.dirname(path) for path in manifests} - {""})


@dataclass(frozen=True)
class ReleaseInputs:
    """The repository files `cargo package` reads for the crates of a release plan.

    A file belongs to the package whose manifest directory is its nearest ancestor (cargo leaves a
    subdirectory with its own `Cargo.toml` out of the enclosing package), so a file is an input
    when that owner is a released package, or when it is a workspace or out-of-directory input.
    """

    released_dirs: frozenset[str]
    package_dirs: frozenset[str]
    files: frozenset[str] = field(default=WORKSPACE_INPUTS)

    def touched(self, paths: Iterable[str], base_package_dirs: frozenset[str] | None = None) -> list[str]:
        """The `paths` that are release inputs at the release commit or at the base commit.

        Ownership is checked against both trees: adding or removing a nested `Cargo.toml` inside a
        released crate moves files into or out of its archive, so the manifest counts as an input
        when either tree puts it in the released crate. Without `base_package_dirs` the base tree
        has the release tree's packages.
        """
        release_dirs = self.package_dirs | self.released_dirs
        base_dirs = (self.package_dirs if base_package_dirs is None else base_package_dirs) | self.released_dirs
        return sorted(
            {
                path
                for path in paths
                if path in self.files
                or owner(path, release_dirs) in self.released_dirs
                or owner(path, base_dirs) in self.released_dirs
            }
        )


def latest_completed_run(runs: Iterable[dict]) -> dict | None:
    completed = [run for run in runs if run.get("status") == "completed" and run.get("head_branch") == BRANCH]
    return max(completed, key=lambda run: (run["created_at"], run["id"]), default=None)


def describe_run(run: dict) -> str:
    return f"run #{run['run_number']} ({run['html_url']}) on {run['head_sha']}"


def decide(
    runs: Iterable[dict],
    release: str,
    is_ancestor: Callable[[str], bool],
    changed_inputs: Callable[[str], list[str]],
) -> Decision:
    """Whether `release` may be published, given `rust-full.yml` runs as the API lists them.

    `is_ancestor(sha)` tells whether `sha` is an ancestor of the release commit, and
    `changed_inputs(sha)` lists the release inputs that changed from `sha` to it.
    """
    run = latest_completed_run(runs)
    retry = f"Rerun this workflow with the release SHA once a {WORKFLOW_NAME} run on {BRANCH} passes."
    if run is None:
        return Decision(
            False,
            f"No completed {WORKFLOW_NAME} run on {BRANCH} exists. Dispatch {WORKFLOW} on {BRANCH}. {retry}",
        )
    if run.get("conclusion") != "success":
        return Decision(
            False,
            f"The most recent completed {WORKFLOW_NAME} run on {BRANCH}, {describe_run(run)}, "
            f"concluded {run.get('conclusion')}. Fix {BRANCH}. {retry}",
        )
    head = run["head_sha"]
    if head == release:
        return Decision(True, f"{WORKFLOW_NAME} passed on the release commit: {describe_run(run)}.")
    if not is_ancestor(head):
        return Decision(
            False,
            f"The most recent completed {WORKFLOW_NAME} run on {BRANCH}, {describe_run(run)}, did not run on "
            f"the release commit {release} or an ancestor of it. Dispatch {WORKFLOW} on {BRANCH}. {retry}",
        )
    changed = changed_inputs(head)
    if changed:
        listed = "\n".join(f"  {path}" for path in changed[:LISTED_PATHS])
        more = f"\n  ... and {len(changed) - LISTED_PATHS} more" if len(changed) > LISTED_PATHS else ""
        return Decision(
            False,
            f"The most recent completed {WORKFLOW_NAME} run on {BRANCH}, {describe_run(run)}, passed, but "
            f"{len(changed)} release input(s) changed between it and the release commit {release}:\n"
            f"{listed}{more}\nDispatch {WORKFLOW} on {BRANCH}. {retry}",
        )
    return Decision(
        True,
        f"{WORKFLOW_NAME} passed on an ancestor of the release commit, {describe_run(run)}; nothing since "
        f"changes a released crate, Cargo.toml or Cargo.lock.",
    )


def release_inputs(metadata: dict, plan: dict, manifests: Iterable[str], root: Path) -> ReleaseInputs:
    """The inputs of the plan's `publish_order` (what forge-release uploads) at the checked-out commit.

    `manifests` are the repository paths of every `Cargo.toml` in the release tree.
    """
    root = root.resolve()
    members = set(metadata["workspace_members"])
    packages = {package["name"]: package for package in metadata["packages"] if package["id"] in members}
    released_dirs = set()
    files = set(WORKSPACE_INPUTS)
    for entry in plan["plan"]["publish_order"]:
        package = packages.get(entry["name"])
        if package is None:
            raise SystemExit(f"{RELEASE_PLAN} publishes {entry['name']}, which is not a workspace member")
        directory = Path(package["manifest_path"]).resolve().parent
        relative = directory.relative_to(root).as_posix()
        released_dirs.add(relative)
        # `readme` and `license-file` may point outside the package directory; cargo packages them too.
        for key in ("readme", "license_file"):
            if package.get(key):
                path = Path(os.path.normpath(directory / package[key]))
                if not path.is_relative_to(directory):
                    files.add(path.relative_to(root).as_posix())
    return ReleaseInputs(frozenset(released_dirs), package_dirs(manifests), frozenset(files))


def git(*args: str) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, check=False)


def git_output(*args: str) -> bytes:
    completed = git(*args)
    if completed.returncode != 0:
        raise SystemExit(f"git {' '.join(args)} failed: {completed.stderr.decode().strip()}")
    return completed.stdout


def is_ancestor(commit: str, release: str) -> bool:
    # Exit status 1 means "not an ancestor"; any other failure (an unknown commit) is not one either.
    return git("merge-base", "--is-ancestor", commit, release).returncode == 0


def changed_paths(base: str, head: str) -> list[str]:
    # Without rename detection a move counts at both its old and its new path.
    output = git_output("diff", "--no-renames", "--name-only", "-z", base, head)
    return [path for path in output.decode().split("\0") if path]


def tree_manifests(commit: str) -> list[str]:
    output = git_output("ls-tree", "-r", "-z", "--name-only", commit)
    return [path for path in output.decode().split("\0") if posixpath.basename(path) == "Cargo.toml"]


def cargo_metadata() -> dict:
    completed = subprocess.run(
        ["cargo", "metadata", "--offline", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode != 0:
        raise SystemExit(f"cargo metadata failed: {completed.stderr.strip()}")
    return json.loads(completed.stdout)


def gate(runs_path: Path, release: str) -> int:
    head = git_output("rev-parse", "HEAD").decode().strip()
    if head != release:
        raise SystemExit(f"check out the release commit {release} first (HEAD is {head})")
    payload = json.loads(runs_path.read_text())
    runs = payload["workflow_runs"] if isinstance(payload, dict) else payload
    plan = json.loads(git_output("show", f"{release}:{RELEASE_PLAN}"))
    inputs = release_inputs(cargo_metadata(), plan, tree_manifests(release), ROOT)
    decision = decide(
        runs,
        release,
        lambda sha: is_ancestor(sha, release),
        lambda sha: inputs.touched(changed_paths(sha, release), package_dirs(tree_manifests(sha))),
    )
    report(decision)
    return 0 if decision.allowed else 1


def report(decision: Decision) -> None:
    if decision.allowed:
        print(decision.message)
    else:
        # A workflow command's message keeps only its first line in the annotation; the log has all.
        print(f"::error title=Release blocked by {WORKFLOW_NAME}::{decision.message.splitlines()[0]}")
        print(decision.message, file=sys.stderr)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        heading = "Release allowed" if decision.allowed else "Release blocked"
        with open(summary, "a", encoding="utf-8") as handle:
            handle.write(f"### {heading}\n\n```text\n{decision.message}\n```\n")


# --- Tracking issue -----------------------------------------------------------------------------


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


def run_outcome(needs: dict) -> str | None:
    """`failure` when a job failed, `success` when every job succeeded, otherwise None (cancelled)."""
    results = [job.get("result") for job in needs.values()]
    if "failure" in results:
        return "failure"
    if results and all(result == "success" for result in results):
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
                f"The scheduled or dispatched `{WORKFLOW}` run on `{BRANCH}` failed. Releases are blocked "
                f"until a run on `{BRANCH}` passes (.github/CI.md, Release automation). The workflow "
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
    outcome = run_outcome(json.loads(os.environ["NEEDS_JSON"]))
    if outcome is None:
        print("The run was cancelled or skipped jobs; the tracking issue is left unchanged.")
        return 0
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    run = RunRef(run_id, attempt, f"{server}/{repo}/actions/runs/{run_id}/attempts/{attempt}", os.environ["GITHUB_SHA"])
    pages = gh_api(f"repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
    jobs = failed_jobs(job for page in pages for job in page["jobs"])
    pages = gh_api(f"repos/{repo}/issues?state=all&per_page=100&labels={quote(TRACKING_LABEL)}")
    issue = tracking_issue(item for page in pages for item in page)
    seen = []
    if issue is not None:
        pages = gh_api(f"repos/{repo}/issues/{issue['number']}/comments?per_page=100")
        seen = [issue.get("body") or "", *(comment.get("body") or "" for page in pages for comment in page)]
    for action in tracking_actions(outcome, issue, seen, run, jobs):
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
    gate_parser = commands.add_parser("gate", help="allow or block publishing the checked-out release commit")
    gate_parser.add_argument("--runs", type=Path, required=True, help=f"the API's {WORKFLOW} runs on {BRANCH}")
    gate_parser.add_argument("--release", required=True, help="full SHA of the release commit (HEAD)")
    track_parser = commands.add_parser("track", help="update the tracking issue from NEEDS_JSON")
    track_parser.add_argument("--run-id", type=int, required=True)
    track_parser.add_argument("--run-attempt", type=int, required=True)
    args = parser.parse_args()
    if args.command == "gate":
        return gate(args.runs, args.release)
    return track(args.run_id, args.run_attempt)


if __name__ == "__main__":
    raise SystemExit(main())
