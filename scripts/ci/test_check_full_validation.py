"""Tests for the Full Validation tracking issue (#268)."""

import importlib.util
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
        assert fv.run_outcome(JOBS) == "failure"
        assert fv.run_outcome([{"conclusion": "success"}, {"conclusion": "failure"}]) == "failure"
        assert fv.run_outcome([{"conclusion": "success"}, {"conclusion": "success"}]) == "success"
        assert fv.run_outcome([{"conclusion": "success"}, {"conclusion": "skipped"}]) == "success"
        # The tracking job itself is still running while it reads the job list.
        assert fv.run_outcome([{"conclusion": "success"}, {"conclusion": None}]) == "success"
        # A cancelled run (superseded by a newer one) or one with no jobs changes nothing.
        assert fv.run_outcome([{"conclusion": "success"}, {"conclusion": "cancelled"}]) is None
        assert fv.run_outcome([{"conclusion": "cancelled"}, {"conclusion": "cancelled"}]) is None
        assert fv.run_outcome([]) is None

    def test_a_failure_next_to_a_cancelled_job_is_still_a_failure(self):
        # Regression: GitHub reports the reusable-workflow caller as `abandoned` while one inner
        # job failed and another was cancelled; reading real job conclusions keeps the failure.
        jobs = [
            {"name": "Crate tests / aster_forge_api/linux", "conclusion": "failure"},
            {"name": "Crate tests / batch/macos", "conclusion": "cancelled"},
            {"name": "Coverage", "conclusion": "success"},
        ]
        assert fv.run_outcome(jobs) == "failure"
        assert [job["name"] for job in fv.failed_jobs(jobs)] == ["Crate tests / aster_forge_api/linux"]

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
