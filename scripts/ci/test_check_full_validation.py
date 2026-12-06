"""Tests for the Full Validation release gate and the tracking issue (#268)."""

import importlib.util
import json
import subprocess
import sys
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location(
    "check_full_validation", Path(__file__).with_name("check-full-validation.py")
)
fv = importlib.util.module_from_spec(spec)
# dataclasses resolve string annotations through the module's sys.modules entry.
sys.modules[spec.name] = fv
spec.loader.exec_module(fv)

RELEASE = "r" * 40
ANCESTOR = "a" * 40
UNRELATED = "u" * 40


def run(number, conclusion="success", head=RELEASE, created="2026-12-01T00:00:00Z", **extra):
    return {
        "id": 1000 + number,
        "run_number": number,
        "status": "completed",
        "conclusion": conclusion,
        "head_sha": head,
        "head_branch": "master",
        "created_at": created,
        "html_url": f"https://github.com/o/r/actions/runs/{1000 + number}",
        **extra,
    }


def decide(runs, ancestors=(ANCESTOR,), changed=()):
    asked = []

    def changed_inputs(sha):
        asked.append(sha)
        return list(changed)

    decision = fv.decide(runs, RELEASE, lambda sha: sha in ancestors, changed_inputs)
    return decision, asked


class TestDecide:
    def test_success_on_the_release_commit_passes(self):
        decision, asked = decide([run(1)])
        assert decision.allowed
        assert "release commit" in decision.message
        assert asked == []

    def test_success_on_an_ancestor_without_input_changes_passes(self):
        decision, asked = decide([run(1, head=ANCESTOR)])
        assert decision.allowed
        assert asked == [ANCESTOR]

    def test_change_only_outside_release_inputs_passes(self):
        # The release PR itself changes release-plan.json; changed_inputs already filtered it out.
        inputs = fv.ReleaseInputs(frozenset({"crates/a"}), frozenset({"crates/a", "crates/b"}))
        changed = inputs.touched(["release-plan.json", "docs/x.md", "crates/b/src/lib.rs", ".github/CI.md"])
        decision, _ = decide([run(1, head=ANCESTOR)], changed=changed)
        assert changed == []
        assert decision.allowed

    def test_crate_change_after_the_run_blocks_and_lists_it(self):
        decision, _ = decide([run(7, head=ANCESTOR)], changed=["crates/a/src/lib.rs", "Cargo.lock"])
        assert not decision.allowed
        assert "2 release input(s) changed" in decision.message
        assert "crates/a/src/lib.rs" in decision.message
        assert "https://github.com/o/r/actions/runs/1007" in decision.message

    def test_long_change_lists_are_truncated(self):
        changed = [f"crates/a/src/{index}.rs" for index in range(fv.LISTED_PATHS + 5)]
        decision, _ = decide([run(1, head=ANCESTOR)], changed=changed)
        assert "... and 5 more" in decision.message
        assert f"crates/a/src/{fv.LISTED_PATHS}.rs" not in decision.message

    @pytest.mark.parametrize(
        "conclusion", ["failure", "cancelled", "timed_out", "skipped", "startup_failure", "action_required", None]
    )
    def test_any_other_conclusion_blocks_with_the_run_link(self, conclusion):
        decision, asked = decide([run(3, conclusion=conclusion)])
        assert not decision.allowed
        assert f"concluded {conclusion}" in decision.message
        assert "https://github.com/o/r/actions/runs/1003" in decision.message
        assert asked == []

    def test_no_run_blocks(self):
        decision, _ = decide([])
        assert not decision.allowed
        assert "No completed Rust Full Validation run on master exists" in decision.message

    def test_runs_elsewhere_or_unfinished_do_not_count(self):
        runs = [
            run(5, head_branch="feature"),
            {**run(6), "status": "in_progress", "conclusion": None},
        ]
        decision, _ = decide(runs)
        assert not decision.allowed
        assert "No completed" in decision.message

    def test_run_on_an_unrelated_commit_blocks(self):
        decision, asked = decide([run(4, head=UNRELATED)])
        assert not decision.allowed
        assert "not run on the release commit" in decision.message
        assert UNRELATED in decision.message
        assert asked == []

    def test_only_the_most_recent_completed_run_counts(self):
        older_green = run(1, created="2026-12-01T00:00:00Z")
        newer_red = run(2, conclusion="failure", created="2026-12-02T00:00:00Z")
        decision, _ = decide([older_green, newer_red])
        assert not decision.allowed
        assert "run #2" in decision.message
        decision, _ = decide(
            [run(1, conclusion="failure", created="2026-12-01T00:00:00Z"), run(2, created="2026-12-02T00:00:00Z")]
        )
        assert decision.allowed

    def test_an_in_progress_newer_run_does_not_hide_the_completed_one(self):
        running = {**run(9, created="2026-12-09T00:00:00Z"), "status": "queued", "conclusion": None}
        decision, _ = decide([running, run(8, conclusion="failure", created="2026-12-08T00:00:00Z")])
        assert not decision.allowed
        assert "run #8" in decision.message


class TestReleaseInputs:
    def setup_method(self):
        self.inputs = fv.ReleaseInputs(
            released_dirs=frozenset({"crates/a", "crates/files/core"}),
            package_dirs=frozenset(
                {"crates/a", "crates/a/fuzz", "crates/b", "crates/files/core", "crates/files/linux"}
            ),
            files=fv.WORKSPACE_INPUTS | {"README.md"},
        )

    def test_released_crate_files_workspace_files_and_out_of_directory_files_count(self):
        paths = ["crates/a/src/lib.rs", "crates/a/Cargo.toml", "Cargo.toml", "Cargo.lock", "README.md"]
        assert self.inputs.touched(paths) == sorted(paths)

    def test_other_crates_nested_packages_and_repository_files_do_not(self):
        paths = [
            "crates/b/src/lib.rs",
            "crates/a/fuzz/fuzz_targets/x.rs",  # its own Cargo.toml: cargo leaves it out of crates/a
            "crates/files/linux/src/lib.rs",
            "crates/aa/src/lib.rs",  # a prefix of a name is not the directory
            "release-plan.json",
            "scripts/ci/x.py",
            "crates/README.md",
        ]
        assert self.inputs.touched(paths) == []

    def test_a_nested_manifest_added_or_removed_inside_a_released_crate_counts(self):
        # Adding crates/a/data/Cargo.toml drops crates/a/data/** from crates/a's archive; removing
        # crates/a/fuzz/Cargo.toml adds crates/a/fuzz/** to it.
        before = frozenset({"crates/a", "crates/a/fuzz", "crates/b"})
        added = ["crates/a/data/Cargo.toml"]
        after = fv.ReleaseInputs(frozenset({"crates/a"}), before | {"crates/a/data"})
        assert after.touched(added, after.package_dirs) == []  # the release tree alone misses it
        assert after.touched(added, before) == added
        removed = fv.ReleaseInputs(frozenset({"crates/a"}), frozenset({"crates/a", "crates/b"}))
        assert removed.touched(["crates/a/fuzz/Cargo.toml"], before) == ["crates/a/fuzz/Cargo.toml"]
        # A change inside a nested package that exists in both trees still does not count.
        assert self.inputs.touched(["crates/a/fuzz/x.rs"], before) == []

    def test_nested_released_package(self):
        assert self.inputs.touched(["crates/files/core/src/lib.rs"]) == ["crates/files/core/src/lib.rs"]


def git(cwd, *args):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def write(root, path, text="x\n"):
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text)


class TestRepository:
    """The git helpers and release_inputs against a real repository; cargo metadata is faked."""

    @pytest.fixture
    def repo(self, tmp_path, monkeypatch):
        git(tmp_path, "init", "-q", "-b", "master")
        git(tmp_path, "config", "user.email", "ci@example.invalid")
        git(tmp_path, "config", "user.name", "ci")
        for path in ["Cargo.toml", "Cargo.lock", "README.md", "crates/a/Cargo.toml", "crates/a/src/lib.rs"]:
            write(tmp_path, path)
        for path in ["crates/a/fuzz/Cargo.toml", "crates/a/fuzz/x.rs", "crates/b/Cargo.toml", "crates/b/src/lib.rs"]:
            write(tmp_path, path)
        plan = {"format_version": 1, "plan": {"publish_order": [{"name": "a", "version": "0.1.0"}]}}
        write(tmp_path, "release-plan.json", json.dumps(plan))
        git(tmp_path, "add", "-A")
        git(tmp_path, "commit", "-qm", "base")
        monkeypatch.setattr(fv, "ROOT", tmp_path)
        metadata = {
            "workspace_members": ["a-id", "b-id"],
            "packages": [
                {
                    "id": "a-id",
                    "name": "a",
                    "manifest_path": str(tmp_path / "crates/a/Cargo.toml"),
                    "readme": "../../README.md",
                    "license_file": None,
                },
                {"id": "b-id", "name": "b", "manifest_path": str(tmp_path / "crates/b/Cargo.toml"), "readme": None},
            ],
        }
        monkeypatch.setattr(fv, "cargo_metadata", lambda: metadata)
        return tmp_path

    def commit(self, repo, *paths):
        for path in paths:
            write(repo, path, f"{path} changed\n")
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "change")
        return git(repo, "rev-parse", "HEAD")

    def gate(self, repo, runs, capsys):
        release = git(repo, "rev-parse", "HEAD")
        runs_file = repo.parent / "runs.json"
        runs_file.write_text(json.dumps({"workflow_runs": runs}))
        status = fv.gate(runs_file, release)
        return status, capsys.readouterr()

    def test_release_inputs_follow_the_plan_and_the_tree(self, repo):
        head = git(repo, "rev-parse", "HEAD")
        inputs = fv.release_inputs(
            fv.cargo_metadata(), json.loads((repo / "release-plan.json").read_text()), fv.tree_manifests(head), repo
        )
        assert inputs.released_dirs == {"crates/a"}
        assert inputs.package_dirs == {"crates/a", "crates/a/fuzz", "crates/b"}
        assert inputs.files == {"Cargo.toml", "Cargo.lock", "README.md"}

    def test_unknown_plan_package_fails_closed(self, repo):
        plan = {"plan": {"publish_order": [{"name": "gone", "version": "1.0.0"}]}}
        with pytest.raises(SystemExit, match="gone"):
            fv.release_inputs(fv.cargo_metadata(), plan, [], repo)

    def test_gate_passes_when_only_unreleased_files_changed(self, repo, capsys):
        base = git(repo, "rev-parse", "HEAD")
        plan = json.loads((repo / "release-plan.json").read_text())
        plan["plan"]["publish_order"][0]["version"] = "0.2.0"
        write(repo, "release-plan.json", json.dumps(plan))
        self.commit(repo, "crates/b/src/lib.rs", "crates/a/fuzz/x.rs", "docs/x.md")
        status, out = self.gate(repo, [run(1, head=base)], capsys)
        assert status == 0, out
        assert "ancestor" in out.out

    def test_gate_blocks_a_released_crate_change(self, repo, capsys):
        base = git(repo, "rev-parse", "HEAD")
        self.commit(repo, "crates/a/src/lib.rs")
        status, out = self.gate(repo, [run(1, head=base)], capsys)
        assert status == 1
        assert "crates/a/src/lib.rs" in out.err
        assert out.out.startswith("::error title=Release blocked by Rust Full Validation::")

    def test_gate_blocks_a_deleted_or_renamed_released_file(self, repo, capsys):
        base = git(repo, "rev-parse", "HEAD")
        git(repo, "mv", "crates/a/src/lib.rs", "crates/b/src/moved.rs")
        git(repo, "commit", "-qm", "move")
        status, out = self.gate(repo, [run(1, head=base)], capsys)
        assert status == 1
        assert "crates/a/src/lib.rs" in out.err

    def test_gate_blocks_a_new_nested_package_inside_a_released_crate(self, repo, capsys):
        write(repo, "crates/a/data/sample.txt")
        base = self.commit(repo)
        self.commit(repo, "crates/a/data/Cargo.toml")
        status, out = self.gate(repo, [run(1, head=base)], capsys)
        assert status == 1
        assert "crates/a/data/Cargo.toml" in out.err

    def test_gate_blocks_a_run_on_a_later_commit(self, repo, capsys):
        release = git(repo, "rev-parse", "HEAD")
        later = self.commit(repo, "docs/x.md")
        git(repo, "checkout", "-q", release)
        status, out = self.gate(repo, [run(1, head=later)], capsys)
        assert status == 1
        assert "not run on the release commit" in out.err

    def test_gate_blocks_an_unknown_commit(self, repo, capsys):
        status, out = self.gate(repo, [run(1, head="0" * 40)], capsys)
        assert status == 1
        assert "not run on the release commit" in out.err

    def test_gate_requires_the_release_checkout(self, repo, tmp_path):
        runs_file = tmp_path / "runs.json"
        runs_file.write_text("[]")
        with pytest.raises(SystemExit, match="check out the release commit"):
            fv.gate(runs_file, "f" * 40)

    def test_gate_writes_the_step_summary(self, repo, capsys, tmp_path, monkeypatch):
        summary = tmp_path / "summary.md"
        monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
        status, _ = self.gate(repo, [], capsys)
        assert status == 1
        assert summary.read_text().startswith("### Release blocked")


RUN = fv.RunRef(42, 1, "https://github.com/o/r/actions/runs/42/attempts/1", "c" * 40)
JOBS = [
    {"name": "Coverage", "conclusion": "success", "html_url": "u1"},
    {"name": "Crate tests / x/linux", "conclusion": "failure", "html_url": "u2"},
    {"name": "Service template", "conclusion": "timed_out", "html_url": "u3"},
    {"name": "Crate tests / y/macos", "conclusion": "cancelled", "html_url": "u4"},
]


def issue(number, state="open", title=fv.TRACKING_TITLE, body="", **extra):
    return {"number": number, "state": state, "title": title, "body": body, **extra}


class TestTracking:
    def test_run_outcome(self):
        assert fv.run_outcome({"a": {"result": "success"}, "b": {"result": "failure"}}) == "failure"
        assert fv.run_outcome({"a": {"result": "success"}, "b": {"result": "success"}}) == "success"
        # A cancelled run (superseded by a newer one) or one with skipped jobs changes nothing.
        assert fv.run_outcome({"a": {"result": "success"}, "b": {"result": "cancelled"}}) is None
        assert fv.run_outcome({"a": {"result": "skipped"}}) is None
        assert fv.run_outcome({}) is None

    def test_failed_jobs_are_failures_and_timeouts(self):
        assert [job["name"] for job in fv.failed_jobs(JOBS)] == ["Crate tests / x/linux", "Service template"]

    def test_tracking_issue_is_the_oldest_by_marker_or_title(self):
        issues = [
            issue(9),
            issue(5, state="closed", title="renamed", body=fv.TRACKING_MARKER),
            issue(3, title="something else"),
            issue(2, pull_request={}),
        ]
        assert fv.tracking_issue(issues)["number"] == 5
        assert fv.tracking_issue([issue(3, title="other")]) is None

    def test_first_failure_opens_the_issue_with_the_run_and_jobs(self):
        actions = fv.tracking_actions("failure", None, [], RUN, fv.failed_jobs(JOBS))
        assert [action.kind for action in actions] == ["create"]
        body = actions[0].body
        assert fv.TRACKING_MARKER in body
        assert RUN.marker in body
        assert RUN.url in body
        assert "[Crate tests / x/linux](u2): failure" in body
        assert "[Service template](u3): timed_out" in body
        assert "Coverage" not in body

    def test_later_failure_comments_on_the_open_issue(self):
        actions = fv.tracking_actions("failure", issue(5), ["body"], RUN, fv.failed_jobs(JOBS))
        assert [action.kind for action in actions] == ["comment"]
        assert RUN.marker in actions[0].body
        assert "u2" in actions[0].body

    def test_failure_reopens_the_closed_issue_instead_of_opening_another(self):
        actions = fv.tracking_actions("failure", issue(5, state="closed"), [], RUN, [])
        assert [action.kind for action in actions] == ["reopen", "comment"]
        assert "(none reported)" in actions[1].body

    def test_success_comments_and_closes_the_open_issue(self):
        actions = fv.tracking_actions("success", issue(5), [], RUN, [])
        assert [action.kind for action in actions] == ["comment", "close"]
        assert "passed" in actions[0].body
        assert RUN.marker in actions[0].body

    @pytest.mark.parametrize("tracked", [None, issue(5, state="closed")])
    def test_success_without_an_open_issue_does_nothing(self, tracked):
        assert fv.tracking_actions("success", tracked, [], RUN, []) == []

    @pytest.mark.parametrize("outcome", ["failure", "success"])
    def test_a_rerun_of_the_job_for_the_same_attempt_does_nothing(self, outcome):
        seen = ["body", f"{RUN.marker}\nalready reported"]
        assert fv.tracking_actions(outcome, issue(5), seen, RUN, []) == []

    def test_cancelled_run_does_nothing(self):
        assert fv.tracking_actions(None, issue(5), [], RUN, fv.failed_jobs(JOBS)) == []
        assert fv.tracking_actions(None, None, [], RUN, []) == []

    def test_another_attempt_of_the_same_run_is_reported(self):
        retry = fv.RunRef(42, 2, "https://github.com/o/r/actions/runs/42/attempts/2", RUN.sha)
        actions = fv.tracking_actions("failure", issue(5), [RUN.marker], retry, [])
        assert [action.kind for action in actions] == ["comment"]
