"""Tests for the crate test plans (RFC 0002): fields, guard, matrix and runner.

Metadata fixtures cover the rules; small throwaway workspaces check what cargo really reports
and does (compile errors, isolated consumers, zero-test targets).
"""

import contextlib
import importlib.util
import io
import json
import os
import re
import subprocess
import tempfile
import tomllib
from pathlib import Path
from unittest import mock

import pytest

# The caller's CARGO_TARGET_DIR, which every test must leave as it found it.
TARGET_DIR_AT_IMPORT = os.environ.get("CARGO_TARGET_DIR")

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("crate_test_plan", HERE / "crate-test-plan.py")
plan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(plan)

UNSET = object()


def pkg(name="a", features=None, targets=(), sets=UNSET, exclusive=UNSET, metadata=UNSET, rust_version="1.95.0"):
    """A cargo-metadata package; `targets` holds (name, kind, required-features) tuples, plus a lib."""
    config = {}
    if sets is not UNSET:
        config["test"] = sets
    if exclusive is not UNSET:
        config["exclusive-features"] = exclusive
    entries = [{"name": name, "kind": ["lib"]}]
    for target, kind, required in targets:
        entries.append({"name": target, "kind": [kind], **({"required-features": required} if required else {})})
    return {
        "name": name,
        "features": {} if features is None else features,
        "targets": entries,
        "rust_version": rust_version,
        "manifest_path": str(ROOT / "crates" / name / "Cargo.toml"),
        "metadata": {"aster-forge": config} if metadata is UNSET else metadata,
    }


def errors(*packages, uncovered=None):
    return plan.guard(list(packages), ROOT, {} if uncovered is None else uncovered)


def declared(package):
    sets, problems = plan.plans(package, ROOT)
    assert not problems, problems
    return {s["name"]: s for s in sets}


def argv(package, name):
    return [step["argv"] for step in plan.steps(package, declared(package)[name], ROOT, Path("/consumer"))]


class TestField:
    def test_defaults(self):
        only = declared(pkg(sets=[{"name": "only"}]))["only"]
        assert only["os"] == ["linux"]
        assert only["checks"] == ["test", "clippy", "doc"]
        assert (only["toolchain"], only["expect"], only["isolated"], only["script"]) == ("stable", "pass", False, None)
        assert argv(pkg(sets=[{"name": "only"}]), "only") == [
            ["cargo", "+stable", "test", "--locked", "-p", "a", "--no-fail-fast", "--all-targets"],
            ["cargo", "+stable", "clippy", "--locked", "-p", "a", "--all-targets", "--", "-D", "warnings"],
            ["cargo", "+stable", "doc", "--locked", "-p", "a", "--no-deps"],
        ]

    def test_doc_check_denies_rustdoc_warnings(self):
        package = pkg(sets=[{"name": "d", "checks": ["doc"]}])
        assert plan.steps(package, declared(package)["d"], ROOT, Path())[0]["env"] == {"RUSTDOCFLAGS": "-D warnings"}

    def test_features_and_no_default_features(self):
        package = pkg(
            features={"x": [], "y": []},
            sets=[{"name": "s", "no-default-features": True, "features": ["x", "y"], "checks": ["clippy"]}],
        )
        assert argv(package, "s") == [
            [
                "cargo",
                "+stable",
                "clippy",
                "--locked",
                "-p",
                "a",
                "--no-default-features",
                "--features",
                "x,y",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ]
        ]

    def test_all_features_without_exclusive_groups(self):
        package = pkg(features={"x": []}, sets=[{"name": "s", "all-features": True, "checks": ["test"]}])
        assert "--all-features" in argv(package, "s")[0]

    def test_all_features_respects_exclusive_groups(self):
        package = pkg(
            features={"default": ["aws"], "aws": ["jwt"], "rc": ["jwt"], "jwt": [], "pw": []},
            exclusive=[["aws", "rc"]],
            sets=[{"name": "s", "all-features": True, "checks": ["test"]}],
        )
        command = argv(package, "s")[0]
        assert command[6:9] == ["--no-default-features", "--features", "aws,default,jwt,pw"]

    def test_tests_lib_and_test_args(self):
        package = pkg(
            targets=[("t1", "test", None), ("t2", "test", None)],
            sets=[{"name": "s", "tests": ["t1", "lib", "t2"], "test-args": ["--ignored"], "checks": ["test"]}],
        )
        assert argv(package, "s") == [
            [
                "cargo",
                "+stable",
                "test",
                "--locked",
                "-p",
                "a",
                "--no-fail-fast",
                "--test",
                "t1",
                "--lib",
                "--test",
                "t2",
                "--",
                "--ignored",
            ]
        ]

    def test_a_test_target_sharing_its_name_with_a_bench(self):
        package = pkg(
            targets=[("cache", "test", None), ("cache", "bench", None)],
            sets=[{"name": "s", "tests": ["cache"], "checks": ["test"]}],
        )
        assert argv(package, "s")[0][-2:] == ["--test", "cache"]

    def test_examples_and_doctests(self):
        package = pkg(
            features={"x": []},
            targets=[("flow", "example", None)],
            sets=[{"name": "s", "features": ["x"], "examples": ["flow"], "checks": ["test", "doctest"]}],
        )
        assert argv(package, "s")[1:] == [
            ["cargo", "+stable", "run", "--locked", "-p", "a", "--features", "x", "--example", "flow"],
            ["cargo", "+stable", "test", "--locked", "-p", "a", "--features", "x", "--doc"],
        ]

    def test_only_msrv_doctests_check_error_codes(self, subtests):
        # Codes move between releases, so only the pinned MSRV checks them (#678).
        package = pkg(
            sets=[{"name": "m", "toolchain": "msrv", "checks": ["doctest"]}, {"name": "s", "checks": ["doctest"]}]
        )
        checked = {"RUSTDOC": str(HERE / "rustdoc-error-codes.sh"), "ASTER_FORGE_DOCTEST_CRATE": "a"}
        for host, name, env in [("linux", "m", checked), ("linux", "s", None), ("windows", "m", None)]:
            with subtests.test(host=host, set=name), mock.patch.object(plan, "HOST", host):
                step = plan.steps(package, declared(package)[name], ROOT, Path())[0]
                assert step.get("env") == env

    def test_the_checked_crate_is_the_library_name(self):
        # rustdoc reads RUSTC_BOOTSTRAP per crate name: the library target's, not the package's.
        package = pkg(name="doc-codes", sets=[{"name": "m", "toolchain": "msrv", "checks": ["doctest"]}])
        package["targets"][0]["name"] = "renamed_codes"
        with mock.patch.object(plan, "HOST", "linux"):
            step = plan.steps(package, declared(package)["m"], ROOT, Path())[0]
        assert step["env"]["ASTER_FORGE_DOCTEST_CRATE"] == "renamed_codes"

    def test_jobs_group_sets_by_package_os_and_toolchain(self):
        package = pkg(
            sets=[
                {"name": "everywhere", "os": ["linux", "macos", "windows"], "toolchain": "msrv", "checks": ["test"]},
                {"name": "pinned", "toolchain": "nightly-2026-04-12", "checks": ["clippy"]},
                {"name": "redis", "services": ["redis"], "checks": ["test"]},
                {"name": "mac-only", "os": ["macos"], "toolchain": "msrv", "checks": ["clippy"]},
                {"name": "linux-msrv", "toolchain": "msrv", "checks": ["test"]},
            ]
        )
        jobs = {job["name"]: job for job in plan.matrix([package], ROOT)}
        assert {name: job["sets"] for name, job in jobs.items()} == {
            "a/linux": ["generic", "redis"],
            "a/linux/msrv": ["everywhere", "linux-msrv"],
            "a/macos/msrv": ["everywhere", "mac-only"],
            "a/windows/msrv": ["everywhere"],
            "a/linux/nightly-2026-04-12": ["pinned"],
        }
        assert jobs["a/linux"] == {
            "name": "a/linux",
            "package": "a",
            "os": "linux",
            "runner": "ubuntu-latest",
            "toolchain": "stable",
            "msrv": "1.95.0",
            "components": "clippy",
            "services": ["redis"],
            "sets": ["generic", "redis"],
        }
        assert (jobs["a/windows/msrv"]["runner"], jobs["a/windows/msrv"]["toolchain"]) == ("windows-latest", "1.95.0")
        # Clippy only where a set lints; the MSRV extra toolchain only with the generic set.
        assert (jobs["a/windows/msrv"]["components"], jobs["a/macos/msrv"]["components"]) == ("", "clippy")
        assert {jobs[name]["msrv"] for name in jobs if name != "a/linux"} == {""}
        assert (jobs["a/linux/nightly-2026-04-12"]["toolchain"], jobs["a/linux/nightly-2026-04-12"]["components"]) == (
            "nightly-2026-04-12",
            "clippy",
        )

    def test_services_stay_in_linux_jobs(self):
        package = pkg(
            sets=[
                {"name": "redis", "services": ["redis"], "toolchain": "msrv", "checks": ["test"]},
                {"name": "platform", "os": ["linux", "macos", "windows"], "toolchain": "msrv", "checks": ["test"]},
            ]
        )
        services = {job["name"]: job["services"] for job in plan.matrix([package], ROOT)}
        assert services == {"a/linux": [], "a/linux/msrv": ["redis"], "a/macos/msrv": [], "a/windows/msrv": []}
        self.assert_no_services_off_linux(plan.matrix([package], ROOT))
        assert errors(pkg(sets=[{"name": "redis", "services": ["redis"], "os": ["macos"]}]))

    def assert_no_services_off_linux(self, jobs):
        assert [job["name"] for job in jobs if job["services"] and job["os"] != "linux"] == []

    def test_a_job_with_more_sets_than_steps_splits_into_parts(self):
        many = [{"name": f"s{index}", "checks": ["test"]} for index in range(plan.MAX_SETS_PER_JOB - 1)]
        assert [job["name"] for job in plan.matrix([pkg(sets=many)], ROOT)] == ["a/linux"]
        more = [{"name": f"s{index}", "checks": ["test"]} for index in range(2 * plan.MAX_SETS_PER_JOB)]
        jobs = plan.matrix([pkg(sets=more)], ROOT)
        assert [job["name"] for job in jobs] == ["a/linux/part-1", "a/linux/part-2", "a/linux/part-3"]
        assert all(len(job["sets"]) <= plan.MAX_SETS_PER_JOB for job in jobs)
        # Every set runs exactly once, in declared order, generic first.
        assert [name for job in jobs for name in job["sets"]] == ["generic", *(s["name"] for s in more)]
        # Only the part with the generic set installs the extra MSRV toolchain.
        assert [job["msrv"] for job in jobs] == ["1.95.0", "", ""]
        assert {job["components"] for job in jobs} == {"clippy"}

    def test_workflow_runs_every_set_step_after_a_failure(self, subtests):
        # The matrix carries each job's sets; rust-crate-tests.yml runs them as steps that do not
        # stop at a failed set (a failed step still fails the job).
        workflow = (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()
        conditions = re.findall(r"if: \$\{\{ (.*matrix\.sets\[(\d+)\].*) \}\}", workflow)
        assert [int(index) for _, index in conditions] == list(range(plan.MAX_SETS_PER_JOB))
        for condition, index in conditions:
            with subtests.test(step=index):
                assert condition == f"!cancelled() && steps.setup.outcome == 'success' && matrix.sets[{index}]"
        assert workflow.count('--run "$PACKAGE" "$SET"') == plan.MAX_SETS_PER_JOB
        assert "name: ${{ matrix.name }}" in workflow

    def test_macos_jobs_collapse_into_one_batched_job_per_toolchain(self):
        a = pkg(
            name="a",
            sets=[
                {"name": "everywhere", "os": ["linux", "macos", "windows"], "toolchain": "msrv", "checks": ["test"]},
                {"name": "mac-lint", "os": ["macos"], "toolchain": "msrv", "checks": ["clippy"]},
            ],
        )
        b = pkg(
            name="b", sets=[{"name": "platform", "os": ["linux", "macos"], "toolchain": "msrv", "checks": ["test"]}]
        )
        jobs = plan.batched(plan.matrix([a, b], ROOT))
        mac = [job for job in jobs if job["os"] == "macos"]
        assert len(mac) == 1
        assert mac[0] == {
            "name": "batch/macos/msrv",
            "package": "",
            "os": "macos",
            "runner": "macos-latest",
            "toolchain": "1.95.0",
            "msrv": "",
            "components": "clippy",
            "services": [],
            "sets": [],
            "batch": [
                {"package": "a", "set": "everywhere"},
                {"package": "a", "set": "mac-lint"},
                {"package": "b", "set": "platform"},
            ],
        }
        # Other OSes keep one job per package x OS x toolchain, with an empty batch.
        others = {
            job["name"]: job for job in jobs if job["os"] != "macos" and not job["name"].startswith("batch/linux/")
        }
        assert set(others) == {"a/linux/msrv", "a/windows/msrv", "b/linux/msrv"}
        assert {len(job["batch"]) for job in others.values()} == {0}
        assert others["a/windows/msrv"]["sets"] == ["everywhere"]

    def test_batched_jobs_keep_toolchains_apart_and_share_one_msrv(self):
        stable = pkg(name="a", sets=[{"name": "mac-stable", "os": ["macos"], "checks": ["test"]}])
        msrv = pkg(name="b", sets=[{"name": "mac-msrv", "os": ["macos"], "toolchain": "msrv", "checks": ["test"]}])
        names = sorted(job["name"] for job in plan.batched(plan.matrix([stable, msrv], ROOT)) if job["os"] == "macos")
        assert names == ["batch/macos", "batch/macos/msrv"]
        jobs = [
            {
                "name": f"{n}/macos",
                "package": n,
                "os": "macos",
                "toolchain": "stable",
                "msrv": v,
                "components": "",
                "sets": ["generic"],
            }
            for n, v in (("a", "1.95.0"), ("b", "1.96.0"))
        ]
        with pytest.raises(SystemExit) as raised:
            plan.batched(jobs)
        assert "1.95.0, 1.96.0" in str(raised.value)

    def test_short_linux_jobs_are_batched_without_services_or_cache(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        jobs = plan.batched(plan.matrix(packages, root))
        linux_batches = [job for job in jobs if job["name"].startswith("batch/linux/")]
        assert linux_batches
        assert all(job["toolchain"] == "stable" for job in linux_batches)
        assert all(job["services"] == [] for job in linux_batches)
        assert all(
            len(job["batch"]) <= plan.LINUX_BATCH_MAX_MEMBERS * plan.LINUX_BATCH_MAX_SETS for job in linux_batches
        )
        expected = sorted(
            (job["package"], name)
            for job in plan.matrix(packages, root)
            for name in job["sets"]
            if (
                job["os"] == "linux"
                and job["toolchain"] == "stable"
                and not job["services"]
                and job["name"] not in plan.CACHE_JOBS
                and len(job["sets"]) <= plan.LINUX_BATCH_MAX_SETS
            )
        )
        actual = sorted((pair["package"], pair["set"]) for job in linux_batches for pair in job["batch"])
        assert actual == expected

    def test_run_batch_runs_every_pair_after_a_failure(self):
        calls = []

        def fake_run(package, names, root, dry_run):
            calls.append((package["name"], names))
            return 1 if names == ["bad"] else 0

        pairs = [{"package": "a", "set": "bad"}, {"package": "b", "set": "good"}]
        packages = {"a": {"name": "a"}, "b": {"name": "b"}}
        with (
            mock.patch.object(plan, "run", fake_run),
            mock.patch.dict(os.environ, {}, clear=True),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()) as err,
        ):
            assert plan.run_batch(pairs, packages, ROOT, False) == 1
        assert calls == [("a", ["bad"]), ("b", ["good"])]
        assert "1 of 2 batched set(s) failed: a/bad" in err.getvalue()
        with (
            mock.patch.object(plan, "run", fake_run),
            mock.patch.dict(os.environ, {}, clear=True),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            assert plan.run_batch(pairs[1:], packages, ROOT, False) == 0
        with contextlib.redirect_stderr(io.StringIO()):
            assert plan.run_batch([{"package": "zz", "set": "x"}], packages, ROOT, False) == 1

    def test_workflow_runs_the_batch_step(self):
        workflow = (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()
        assert "if: ${{ !cancelled() && steps.setup.outcome == 'success' && matrix.batch[0] }}" in workflow
        assert workflow.count('--run-batch "$BATCH"') == 1
        assert "BATCH: ${{ toJson(matrix.batch) }}" in workflow

    def test_compile_error_builds_without_tests(self):
        package = pkg(
            features={"x": [], "y": []}, sets=[{"name": "s", "features": ["x", "y"], "expect": "compile-error"}]
        )
        step = plan.steps(package, declared(package)["s"], ROOT, Path())[0]
        assert (step["argv"], step["expect"]) == (
            ["cargo", "+stable", "check", "--locked", "-p", "a", "--features", "x,y"],
            "fail",
        )

    def test_isolated_builds_the_consumer(self):
        package = pkg(
            features={"x": []}, sets=[{"name": "s", "isolated": True, "no-default-features": True, "features": ["x"]}]
        )
        assert argv(package, "s") == [
            ["cargo", "+stable", "check", "--manifest-path", str(Path("/consumer/Cargo.toml"))]
        ]
        with tempfile.TemporaryDirectory() as tmp:
            plan.write_consumer(package, declared(package)["s"], Path(tmp), Path(tmp))
            manifest = (Path(tmp) / "Cargo.toml").read_text()
        assert 'default-features = false, features = ["x"]' in manifest
        assert "[workspace]" in manifest

    def test_script_runs_with_the_package_and_toolchain(self):
        package = pkg(sets=[{"name": "s", "script": "scripts/ci/check-results.py", "toolchain": "msrv"}])
        step = plan.steps(package, declared(package)["s"], ROOT, Path())[0]
        assert step["argv"][1:] == [str(ROOT / "scripts/ci/check-results.py"), "a"]
        assert step["env"] == {"RUSTUP_TOOLCHAIN": "1.95.0"}
        shell = pkg(sets=[{"name": "s", "script": "scripts/test-auth-features.sh"}])
        assert plan.steps(shell, declared(shell)["s"], ROOT, Path())[0]["argv"][0] == "bash"
        assert plan.matrix([package], ROOT)[1]["components"] == ""  # a/linux/msrv: script only

    def test_generic_set(self):
        commands = [
            step["argv"] for step in plan.generic_steps(pkg(exclusive=[["x", "y"]], features={"x": [], "y": []}))
        ]
        assert commands[0] == ["cargo", "+1.95.0", "check", "--locked", "-p", "a", "--all-targets"]
        # Doctests on the MSRV, with every compatible feature, checking `compile_fail` codes (#678).
        assert commands[2] == [
            "cargo",
            "+1.95.0",
            "test",
            "--locked",
            "-p",
            "a",
            "--no-default-features",
            "--features",
            "x",
            "--doc",
        ]
        assert commands[4][6:9] == ["--all-targets", "--no-default-features", "--features"]
        assert commands[4][9] == "x"
        windows = pkg(metadata={"docs": {"rs": {"default-target": "x86_64-pc-windows-msvc"}}})
        assert ["rustup", "target", "add", "--toolchain", "stable", "x86_64-pc-windows-msvc"] in [
            step["argv"] for step in plan.generic_steps(windows)
        ]

    def test_the_generic_doctest_step_checks_codes_on_the_msrv_outside_windows(self, subtests):
        def doctest(package, host):
            with mock.patch.object(plan, "HOST", host):
                return next(step for step in plan.generic_steps(package) if "--doc" in step["argv"])

        wrapper = {"RUSTDOC": str(HERE / "rustdoc-error-codes.sh"), "ASTER_FORGE_DOCTEST_CRATE": "a"}
        for host, env in [("linux", wrapper), ("macos", wrapper), ("windows", None)]:
            with subtests.test(host=host):
                step = doctest(pkg(), host)
                assert step["argv"][1] == "+1.95.0"
                assert step.get("env") == env
        with subtests.test("no rust-version: stable, unchecked"):
            step = doctest(pkg(rust_version=None), "linux")
            assert step["argv"][1] == "+stable"
            assert "env" not in step
        with subtests.test("no library: no doctest step"):
            binary = pkg()
            binary["targets"] = [{"name": "a", "kind": ["bin"]}]
            assert not [step for step in plan.generic_steps(binary) if "--doc" in step["argv"]]


class TestFeatureConfiguration:
    """The implicit feature-tests set, #266/#267."""

    def configs(self, package):
        return [" ".join(plan.feature_args(package, config)) for config in plan.feature_configs(package)]

    def test_no_default_features_then_each_feature_alone(self):
        package = pkg(features={"default": ["x"], "x": [], "y": [], "z": ["y"]})
        # `x` alone differs from the default build: that one also enables `default`.
        assert self.configs(package) == [
            "--no-default-features",
            "--no-default-features --features x",
            "--no-default-features --features y",
            "--no-default-features --features z",
            "--all-features",
        ]
        # A feature enabling exactly what the default build enables is skipped (generic covers it).
        assert "--no-default-features --features default" not in self.configs(pkg(features={"default": ["x"], "x": []}))

    def test_without_default_features_the_generic_set_already_builds_no_features(self):
        assert self.configs(pkg(features={"x": [], "y": ["x"]})) == [
            "--no-default-features --features x",
            "--no-default-features --features y",
        ]

    def test_a_crate_without_features_has_no_configuration_and_no_set(self):
        package = pkg(features={})
        assert plan.feature_configs(package) == []
        assert [job["sets"] for job in plan.matrix([package], ROOT)] == [["generic"]]
        # An empty `default` still differs from no default features: `cfg(feature = "default")`.
        assert self.configs(pkg(features={"default": []})) == ["--no-default-features"]

    def test_a_feature_enabling_two_exclusive_members_is_skipped(self):
        package = pkg(
            features={"aws": [], "native": [], "both": ["aws", "native"], "x": []}, exclusive=[["aws", "native"]]
        )
        assert self.configs(package) == [
            "--no-default-features --features aws",
            "--no-default-features --features native",
            "--no-default-features --features x",
            "--no-default-features --features aws,x",
        ]

    def test_every_compatible_feature_is_tested_too(self):
        package = pkg(features={"default": ["aws"], "aws": [], "native": [], "x": []}, exclusive=[["aws", "native"]])
        assert self.configs(package)[-1] == "--no-default-features --features aws,default,x"
        # Without exclusive groups the compatible build is --all-features, unless an earlier
        # configuration already enables everything.
        assert self.configs(pkg(features={"x": [], "y": []}))[-1] == "--all-features"
        assert self.configs(pkg(features={"x": []})) == ["--no-default-features --features x"]

    def test_feature_tests_are_cargo_test_for_every_configuration(self):
        package = pkg(features={"default": ["x"], "x": [], "y": []})
        steps = plan.feature_steps(package)
        assert [step["argv"] for step in steps] == [
            [
                "cargo",
                "+stable",
                "test",
                "--locked",
                "-p",
                "a",
                "--all-targets",
                "--no-default-features",
                "--no-fail-fast",
            ],
            [
                "cargo",
                "+stable",
                "test",
                "--locked",
                "-p",
                "a",
                "--all-targets",
                "--no-default-features",
                "--features",
                "x",
                "--no-fail-fast",
            ],
            [
                "cargo",
                "+stable",
                "test",
                "--locked",
                "-p",
                "a",
                "--all-targets",
                "--no-default-features",
                "--features",
                "y",
                "--no-fail-fast",
            ],
            ["cargo", "+stable", "test", "--locked", "-p", "a", "--all-targets", "--all-features", "--no-fail-fast"],
        ]
        assert [step["features"] for step in steps] == [
            "--no-default-features",
            "--no-default-features --features x",
            "--no-default-features --features y",
            "--all-features",
        ]

    def test_feature_tests_must_run_a_test_in_each_gated_target_they_build(self):
        package = pkg(features={"x": [], "y": []}, targets=[("on-x", "test", ["x"]), ("on-xy", "test", ["x", "y"])])
        assert [step.get("count") for step in plan.feature_steps(package)] == [["on-x"], [], ["on-x", "on-xy"]]

    def test_the_feature_set_joins_the_linux_stable_job_after_generic(self):
        package = pkg(features={"x": []}, sets=[{"name": "mac", "os": ["macos"], "checks": ["test"]}])
        assert {job["name"]: job["sets"] for job in plan.matrix([package], ROOT)} == {
            "a/linux": ["generic", "feature-tests"],
            "a/macos": ["mac"],
        }

    def test_implicit_set_names_are_reserved(self, subtests):
        for name in plan.IMPLICIT:
            with subtests.test(name=name):
                assert errors(pkg(sets=[{"name": name}]))

    def test_every_configuration_runs_after_a_failure_and_the_summary_lists_the_failures(self):
        package = pkg(features={"x": [], "y": []})
        ran = []

        def fake_execute(step, package, root):
            ran.append(step["features"])
            return "exited with 101" if step["features"].endswith("x") else None

        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(plan, "execute", fake_execute),
            mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(Path(tmp) / "summary.md")}, clear=True),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()) as err,
        ):
            assert plan.run_feature_set(package, ROOT, False) == 1
            summary = (Path(tmp) / "summary.md").read_text()
        assert ran == [
            "--no-default-features --features x",
            "--no-default-features --features y",
            "--all-features",
        ]
        assert "1 of 3 feature configuration(s) of a failed: --no-default-features --features x" in err.getvalue()
        assert "| `--no-default-features --features x` | failed |" in summary
        assert "| `--no-default-features --features y` | passed |" in summary
        with mock.patch.object(plan, "execute", return_value=None), mock.patch.dict(os.environ, {}, clear=True):
            assert plan.run_feature_set(package, ROOT, False) == 0

    def test_coverage_takes_the_features_of_linux_test_sets_without_services(self):
        db = pkg(
            "db",
            features={
                "default": ["aws"],
                "aws": [],
                "native": [],
                "pool": [],
                "cli": [],
                "mac": [],
                "lint": [],
                "containers": ["pool"],
                "broken": [],
            },
            exclusive=[["aws", "native"]],
            sets=[
                {"name": "pool", "no-default-features": True, "features": ["pool", "native"], "checks": ["test"]},
                {"name": "cli", "features": ["cli"]},
                {"name": "mac", "features": ["mac"], "os": ["macos"], "checks": ["test"]},
                {"name": "lint", "features": ["lint"], "checks": ["clippy"]},
                {"name": "containers", "features": ["containers"], "services": ["postgres"], "checks": ["test"]},
                {"name": "broken", "features": ["broken"], "expect": "compile-error"},
            ],
        )
        everything = pkg(
            "all", features={"default": ["x"], "x": [], "y": []}, sets=[{"name": "all", "all-features": True}]
        )
        # `native` is dropped by its exclusive group; macOS-only, Clippy-only, service and
        # compile-error sets add nothing.
        assert plan.coverage_features([db, everything], ROOT) == ["all/x", "all/y", "db/cli", "db/pool"]


class TestExclusiveFeature:
    def test_compatible_features_drop_later_members_and_what_implies_them(self):
        package = pkg(
            features={"default": ["b"], "a": [], "b": [], "c": ["b"], "d": ["dep:x", "x/b"], "e": ["a"]},
            exclusive=[["a", "b"]],
        )
        assert plan.compatible(package) == ["a", "d", "e"]

    def test_group_naming_a_missing_feature_fails(self):
        found = errors(pkg(features={"a": []}, exclusive=[["a", "ghost"]]))
        assert found == ["a: exclusive-features names unknown feature 'ghost'"]

    def test_malformed_groups_fail(self, subtests):
        for value in ("a", [["a"]], ["a", "b"], [[1, 2]], {"a": "b"}):
            with subtests.test(value=value):
                found = errors(pkg(features={"a": [], "b": []}, exclusive=value))
                assert len(found) == 1, found
                assert "exclusive-features must be a list" in found[0]


class TestGuard:
    def assert_one_error(self, found, *fragments):
        assert len(found) == 1, found
        for fragment in fragments:
            assert fragment in found[0]

    def test_uncovered_required_features_target_fails(self):
        self.assert_one_error(
            errors(pkg(features={"x": []}, targets=[("gated", "test", ["x"])])),
            "a: test target gated needs features ['x']",
            "declare a [[package.metadata.aster-forge.test]] set",
        )

    def test_set_enabling_the_features_covers_the_target(self):
        assert (
            errors(pkg(features={"x": []}, targets=[("gated", "test", ["x"])], sets=[{"name": "x", "features": ["x"]}]))
            == []
        )

    def test_default_features_cover_the_target(self):
        assert errors(pkg(features={"default": ["x"], "x": []}, targets=[("gated", "test", ["x"])])) == []

    def test_feature_reached_only_through_an_implied_feature(self):
        package = pkg(
            features={"full": ["mid"], "mid": ["x", "dep:serde"], "x": []},
            targets=[("gated", "test", ["x"])],
            sets=[{"name": "full", "no-default-features": True, "features": ["full"], "checks": ["test"]}],
        )
        assert errors(package) == []

    def test_set_that_does_not_run_the_target_does_not_cover_it(self, subtests):
        for extra in ({"checks": ["clippy"]}, {"tests": ["other"]}, {"expect": "compile-error"}, {"isolated": True}):
            with subtests.test(extra=extra):
                package = pkg(
                    features={"x": []},
                    targets=[("gated", "test", ["x"]), ("other", "test", None)],
                    sets=[{"name": "x", "features": ["x"], **extra}],
                )
                self.assert_one_error(errors(package), "test target gated")

    def test_examples_and_benches_are_covered_by_the_all_features_clippy(self):
        package = pkg(features={"x": []}, targets=[("demo", "example", ["x"]), ("speed", "bench", ["x"])])
        assert errors(package) == []

    def test_listed_examples_count_only_when_the_tests_run(self, subtests):
        targets = [("demo", "example", ["y"])]
        for checks, covered in ((["doc"], False), (["test"], True)):
            with subtests.test(checks=checks):
                package = pkg(
                    features={"x": [], "y": []},
                    exclusive=[["x", "y"]],
                    targets=targets,
                    sets=[{"name": "y", "features": ["y"], "tests": ["lib"], "examples": ["demo"], "checks": checks}],
                )
                assert (errors(package) == []) == covered, errors(package)

    def test_examples_behind_an_excluded_feature_need_a_set(self):
        package = pkg(features={"x": [], "y": []}, exclusive=[["x", "y"]], targets=[("demo", "example", ["y"])])
        self.assert_one_error(errors(package), "example target demo")
        package["metadata"]["aster-forge"]["test"] = [{"name": "y", "features": ["y"], "checks": ["clippy"]}]
        assert errors(package) == []

    def test_uncovered_entry_excuses_its_target_and_goes_stale(self):
        gated = pkg(features={"x": []}, targets=[("gated", "test", ["x"])])
        assert errors(gated, uncovered={("a", "gated"): "TODO(RFC-0002 phase 2)"}) == []
        covered = pkg(features={"x": []}, targets=[("gated", "test", ["x"])], sets=[{"name": "x", "features": ["x"]}])
        self.assert_one_error(errors(covered, uncovered={("a", "gated"): "TODO(RFC-0002 phase 2)"}), "no longer needed")
        self.assert_one_error(errors(pkg(), uncovered={("a", "gone"): "TODO"}), "a -> gone")

    def test_every_uncovered_entry_names_its_phase_or_issue(self, subtests):
        for key, reason in plan.UNCOVERED.items():
            with subtests.test(key=key):
                assert re.search(r"^TODO\(RFC-0002 phase \d+(, #\d+)?\): \S", reason)

    def test_duplicate_reserved_and_malformed_names_fail(self, subtests):
        self.assert_one_error(errors(pkg(sets=[{"name": "s"}, {"name": "s"}])), "a/s", "duplicate set name")
        for name in ("generic", "Upper", "-x", "", None):
            with subtests.test(name=name):
                assert errors(pkg(sets=[{"name": name} if name is not None else {}]))

    def test_missing_script_fails(self, subtests):
        for path in ("scripts/ghost.sh", "scripts", "../outside.sh", "/bin/sh"):
            with subtests.test(path=path):
                self.assert_one_error(
                    errors(pkg(sets=[{"name": "s", "script": path}])), "a/s", "does not exist in the repository"
                )

    def test_script_sets_take_no_cargo_fields(self):
        found = errors(
            pkg(features={"x": []}, sets=[{"name": "s", "script": "scripts/ci/check-results.py", "features": ["x"]}])
        )
        self.assert_one_error(found, "script sets take only", "remove features")

    def test_build_only_sets_take_no_test_fields(self, subtests):
        for extra in ({"expect": "compile-error"}, {"isolated": True}):
            with subtests.test(extra=extra):
                self.assert_one_error(
                    errors(pkg(sets=[{"name": "s", "checks": ["test"], **extra}])), "only build; remove checks"
                )

    def test_service_features_need_services(self, subtests):
        features = {
            "database-container-tests": ["test-support"],
            "test-support": [],
            "wide": ["database-container-tests"],
        }
        for selection in ({"features": ["wide"]}, {"all-features": True}):
            with subtests.test(selection=selection):
                found = errors(pkg(features=features, sets=[{"name": "s", **selection}]))
                self.assert_one_error(found, "service-requiring database-container-tests without services")
        assert (
            errors(pkg(features=features, sets=[{"name": "s", "features": ["wide"], "services": ["postgres"]}])) == []
        )

    def test_services_run_on_linux_only(self):
        self.assert_one_error(
            errors(pkg(sets=[{"name": "s", "services": ["redis"], "os": ["linux", "macos"]}])), 'os = ["linux"]'
        )

    def test_malformed_metadata_fails_with_a_clear_error(self, subtests):
        cases = [
            ({"name": "s", "feature": ["x"]}, "unknown field 'feature'"),
            ({"name": "s", "features": "x"}, "features must be a list of strings, got 'x'"),
            ({"name": "s", "features": [1]}, "features must be a list of strings"),
            ({"name": "s", "isolated": "yes"}, "isolated must be a bool"),
            ({"name": "s", "features": ["ghost"]}, "unknown feature 'ghost'"),
            ({"name": "s", "os": ["freebsd"]}, "unknown os 'freebsd'"),
            ({"name": "s", "os": []}, "must not be empty"),
            ({"name": "s", "services": ["kafka"]}, "unknown service 'kafka'"),
            ({"name": "s", "checks": ["bench"]}, "unknown check 'bench'"),
            ({"name": "s", "expect": "fail"}, "expect must be 'pass' or 'compile-error'"),
            ({"name": "s", "toolchain": "beta"}, "toolchain must be"),
            ({"name": "s", "all-features": True, "features": ["x"]}, "all-features excludes"),
            ({"name": "s", "tests": ["ghost"]}, "not a test target"),
            ({"name": "s", "tests": ["demo"]}, "not a test target"),
            ({"name": "s", "examples": ["ghost"]}, "not an example target"),
        ]
        for raw, fragment in cases:
            with subtests.test(raw=raw):
                found = errors(pkg(features={"x": []}, targets=[("demo", "example", None)], sets=[raw]))
                self.assert_one_error(found, "a/s:", fragment)
        for sets in ({"name": "s"}, ["s"], "s"):
            with subtests.test(sets=sets):
                self.assert_one_error(errors(pkg(sets=sets)), "must be [[package.metadata.aster-forge.test]] tables")
        self.assert_one_error(
            errors(pkg(sets=[{"name": "s", "toolchain": "msrv"}], rust_version=None)),
            "needs the package's rust-version",
        )

    def test_packages_without_metadata_get_only_the_generic_set(self, subtests):
        for metadata in (None, {}):
            with subtests.test(metadata=metadata):
                package = pkg(metadata=metadata)
                assert errors(package) == []
                assert [job["sets"] for job in plan.matrix([package], ROOT)] == [["generic"]]


class TestOutputParsing:
    def test_passed_tests_per_binary(self):
        output = """   Compiling a v0.1.0
     Running unittests src/lib.rs (target/debug/deps/my_crate-0123abcd)
running 2 tests
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running tests/empty.rs (target/debug/deps/empty-89ab)
running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running tests\\win-dash.rs (target\\debug\\deps\\win_dash-77.exe)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
"""
        assert plan.passed_per_target(output) == {"src/lib.rs": 2, "tests/empty.rs": 0, "tests/win-dash.rs": 1}

    def test_colored_output(self):
        # Rust CI sets CARGO_TERM_COLOR=always, so cargo and libtest color their status words.
        output = (
            "\x1b[1m\x1b[92m     Running\x1b[0m tests/real.rs (target/debug/deps/real-0123)\n"
            "test result: \x1b[32mok\x1b[0m. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
        )
        assert plan.passed_per_target(output) == {"tests/real.rs": 1}


class TestDoctestErrorCodes:
    """Real cargo and rustdoc: a `compile_fail` doctest failing with another error than its code."""

    WRONG = "```compile_fail,E0308\nlet _ = not_defined;\n```"

    # The package name, and its `[lib]` section: the crate rustdoc checks is the library's name,
    # which a `[lib] name` makes different from the package name.
    @pytest.fixture(autouse=True, params=[("codes", ""), ("doc-codes", '[lib]\nname = "renamed_codes"\n\n')])
    def codes_crate(self, request, tmp_path, monkeypatch):
        self.root = tmp_path
        self.package, lib = request.param
        monkeypatch.setenv("CARGO_TARGET_DIR", str(self.root / "target"))
        # The workspace's pinned MSRV, which CI installs for the generic set.
        self.msrv = msrv = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["rust-version"]
        sets = "".join(
            f'[[package.metadata.aster-forge.test]]\nname = "{name}"\n{extra}toolchain = "msrv"\nchecks = ["doctest"]\n\n'
            for name, extra in [("right", ""), ("wrong", 'features = ["wrong"]\n')]
        )
        write_crate(
            self.root,
            self.package,
            f"{lib}[features]\nwrong = []\n\n{sets}",
            {
                "src/lib.rs": '//! ```compile_fail,E0308\n//! let _: u8 = "text";\n//! ```\n'
                f'#![cfg_attr(feature = "wrong", doc = {json.dumps(self.WRONG)})]\n',
            },
        )
        manifest = self.root / self.package / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace('rust-version = "1.85"', f'rust-version = "{msrv}"'))

    def run_set(self, name):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO()):
            code = plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--run", self.package, name])
        return code, stdout.getvalue()

    def test_rust_ci_installs_the_msrv_this_canary_runs(self):
        workflow = (ROOT / ".github/workflows/rust.yml").read_text()
        assert f"toolchain: {self.msrv}\n" in workflow
        assert f"RUSTUP_TOOLCHAIN: {self.msrv}\n" in workflow

    @pytest.mark.skipif(plan.HOST == "windows", reason="the rustdoc wrapper needs sh")
    def test_the_msrv_doctest_step_fails_on_another_error_code(self):
        assert self.run_set("right")[0] == 0
        code, output = self.run_set("wrong")
        assert code == 1
        assert 'Some expected error codes were not found: ["E0308"]' in output
        # A plain release rustdoc passes it: what the wrapper is for. If this starts failing,
        # rustdoc checks codes on its own and the wrapper can go.
        plain = subprocess.run(
            ["cargo", f"+{self.msrv}", "test", "--locked", "--features", "wrong", "--doc"],
            cwd=self.root,
            capture_output=True,
            text=True,
        )
        assert plain.returncode == 0, plain.stdout + plain.stderr


def write_crate(root, name, manifest_extra="", files=None):
    (root / "Cargo.toml").write_text(f'[workspace]\nmembers = ["{name}"]\nresolver = "3"\n')
    crate = root / name
    for path, text in {"src/lib.rs": "", **(files or {})}.items():
        (crate / path).parent.mkdir(parents=True, exist_ok=True)
        (crate / path).write_text(text)
    (crate / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\nrust-version = "1.85"\n\n{manifest_extra}'
    )
    subprocess.run(
        ["cargo", "generate-lockfile", "--offline", "--manifest-path", str(root / "Cargo.toml")],
        check=True,
        capture_output=True,
    )


class TestRunner:
    """Real cargo on throwaway crates without dependencies."""

    def run_sets(self, root, *args):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = plan.main(["--manifest-path", str(root / "Cargo.toml"), "--run", "probe", *args])
        return code, stderr.getvalue()

    @pytest.fixture(autouse=True)
    def probe_crate(self, tmp_path, monkeypatch):
        """A probe crate in its own directory, built into its own target directory; pytest
        restores the environment and removes the directory after each test."""
        self.root = tmp_path
        monkeypatch.setenv("CARGO_TARGET_DIR", str(self.root / "target"))
        sets = [
            {"name": "both", "features": ["a", "b"], "expect": "compile-error"},
            {"name": "one", "features": ["a"], "expect": "compile-error"},
            {"name": "both-isolated", "features": ["a", "b"], "expect": "compile-error", "isolated": True},
            {"name": "one-isolated", "no-default-features": True, "features": ["a"], "isolated": True},
            {"name": "real", "tests": ["real", "lib"], "checks": ["test"]},
            {"name": "empty", "tests": ["empty"], "checks": ["test"]},
            {"name": "ignored", "tests": ["real"], "test-args": ["--ignored"], "checks": ["test"]},
            {"name": "redis", "tests": ["real"], "services": ["redis"], "checks": ["test"]},
            {"name": "same-name", "tests": ["lib", "probe"], "checks": ["test"]},
            {"name": "filter-none", "test-args": ["renamed_case", "--exact"], "checks": ["test"]},
            {"name": "filter-some", "test-args": ["runs"], "checks": ["test"]},
            {"name": "gated", "features": ["g"], "checks": ["test"]},
            {
                "name": "gated-filter-lib-only",
                "features": ["g"],
                "test-args": ["--exact", "tests::unit"],
                "checks": ["test"],
            },
            {"name": "gated-filter-all", "features": ["g"], "test-args": ["unit"], "checks": ["test"]},
            {"name": "hollow", "features": ["h"], "checks": ["test"]},
        ]
        toml = (
            "[features]\na = []\nb = []\ng = []\nh = []\n\n"
            + "".join(
                "[[package.metadata.aster-forge.test]]\n"
                + "".join(f"{k} = {json.dumps(v)}\n" for k, v in s.items())
                + "\n"
                for s in sets
            )
            + '[[test]]\nname = "gated"\nrequired-features = ["g"]\n\n[[test]]\nname = "hollow"\nrequired-features = ["h"]\n\n'
        )
        write_crate(
            self.root,
            "probe",
            toml,
            {
                "src/lib.rs": '#[cfg(all(feature = "a", feature = "b"))]\ncompile_error!("a and b are exclusive");\n'
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() {}\n}\n",
                "tests/real.rs": "#[test]\nfn runs() {}\n",
                "tests/empty.rs": '#![cfg(feature = "never")]\n',
                # An integration test named like the library, compiled empty.
                "tests/probe.rs": '#![cfg(feature = "never")]\n',
                "tests/gated.rs": "#[test]\nfn unit_in_gated() {}\n",
                # Built once `h` is on (its required feature), but compiled empty.
                "tests/hollow.rs": '#![cfg(feature = "never")]\n',
            },
        )

    def test_compile_error_that_fails_passes_and_one_that_builds_fails(self):
        assert self.run_sets(self.root, "both")[0] == 0
        code, stderr = self.run_sets(self.root, "one")
        assert code == 1
        assert "expected a compile error, but it built" in stderr

    def test_isolated_consumer(self):
        assert self.run_sets(self.root, "both-isolated")[0] == 0
        assert self.run_sets(self.root, "one-isolated")[0] == 0

    def test_listed_targets_must_run_tests(self):
        assert self.run_sets(self.root, "real")[0] == 0
        code, stderr = self.run_sets(self.root, "empty")
        assert code == 1
        assert "no test ran in empty" in stderr
        # `--ignored` runs only ignored tests: none here, so the target ran nothing.
        assert "no test ran in real" in self.run_sets(self.root, "ignored")[1]

    def test_a_target_named_like_the_library_is_counted_on_its_own(self):
        # The library's unit test must not count for the empty integration test `probe`.
        code, stderr = self.run_sets(self.root, "same-name")
        assert code == 1
        assert "no test ran in probe" in stderr
        assert "lib" not in stderr.split("no test ran in", 1)[1]

    def test_every_feature_gated_target_built_without_tests_must_run_a_test(self):
        # Without `tests`, the guard counts a set as covering each gated target its features build,
        # so each such target must run a test even though the lib runs some.
        assert self.run_sets(self.root, "gated")[0] == 0
        code, stderr = self.run_sets(self.root, "gated-filter-lib-only")
        assert code == 1
        assert "no test ran in gated" in stderr
        assert self.run_sets(self.root, "gated-filter-all")[0] == 0
        code, stderr = self.run_sets(self.root, "hollow")
        assert code == 1
        assert "no test ran in hollow" in stderr

    def test_the_generic_test_run_checks_the_gated_targets_default_features_build(self):
        package = pkg(
            features={"default": ["x"], "x": [], "y": []},
            targets=[("on", "test", ["x"]), ("off", "test", ["y"]), ("plain", "test", None)],
        )
        test_step = next(step for step in plan.generic_steps(package) if step["argv"][2] == "test")
        assert test_step["count"] == ["on"]
        assert plan.gated_tests(package, {**plan.DEFAULTS, "features": ["y"], "no-default-features": True}) == ["off"]

    def test_a_name_filter_over_all_targets_must_run_a_test(self):
        code, stderr = self.run_sets(self.root, "filter-none")
        assert code == 1
        assert "the test-args filter must select at least one test" in stderr
        assert self.run_sets(self.root, "filter-some")[0] == 0

    def test_missing_service_fails_the_set(self):
        with mock.patch.object(plan, "docker_ready", return_value=False):
            code, stderr = self.run_sets(self.root, "redis")
        assert code == 1
        assert "probe/redis needs redis, but Docker is unavailable" in stderr

    def test_unknown_set_fails(self):
        code, stderr = self.run_sets(self.root, "ghost")
        assert code == 1
        assert "no test set named ghost" in stderr

    def test_feature_tests_test_each_configuration_with_cargo(self):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = plan.main(
                ["--manifest-path", str(self.root / "Cargo.toml"), "--run", "probe", "feature-tests", "--dry-run"]
            )
        assert code == 0
        # The probe has no default features: the generic set already builds none.
        assert stdout.getvalue().splitlines() == [
            *(
                f"cargo +stable test --locked -p probe --all-targets --no-default-features --features {f} --no-fail-fast"
                for f in "abgh"
            ),
            "cargo +stable test --locked -p probe --all-targets --all-features --no-fail-fast",
        ]

    def test_feature_tests_fail_on_a_gated_target_that_runs_nothing_and_keep_going(self):
        # `hollow` needs `h` but compiles empty: the `h` configuration fails, the others still run.
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("GITHUB_STEP_SUMMARY", None)
            code, stderr = self.run_sets(self.root, "feature-tests")
        assert code == 1
        assert "no test ran in hollow" in stderr
        # The probe's `a` and `b` are exclusive without declaring it, so --all-features fails to build too.
        assert (
            "2 of 5 feature configuration(s) of probe failed: --no-default-features --features h; --all-features"
            in stderr
        )

    def test_dry_run_prints_without_running(self):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout), mock.patch.object(plan, "docker_ready", side_effect=AssertionError):
            code = plan.main(
                ["--manifest-path", str(self.root / "Cargo.toml"), "--run", "probe", "both", "redis", "--dry-run"]
            )
        assert code == 0
        assert stdout.getvalue().splitlines() == [
            "! cargo +stable check --locked -p probe --features a,b",
            "cargo +stable test --locked -p probe --no-fail-fast --test real",
        ]

    def test_check_and_list_from_cargo_metadata(self):
        stale = {("ghost", "gone"): "TODO(RFC-0002 phase 2): a target of a crate outside the fixture"}
        with (
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()) as stderr,
            mock.patch.object(plan, "UNCOVERED", stale),
        ):
            assert plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--check"]) == 1
        assert "UNCOVERED entry no longer needed" in stderr.getvalue()
        with contextlib.redirect_stdout(io.StringIO()) as stdout, mock.patch.object(plan, "UNCOVERED", {}):
            assert plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--list", "--packages", "probe"]) == 0
        jobs = json.loads(stdout.getvalue())
        # The implicit feature-tests set follows generic.
        assert [(job["name"], job["sets"]) for job in jobs] == [
            (
                "probe/linux",
                [
                    "generic",
                    "feature-tests",
                    "both",
                    "one",
                    "both-isolated",
                    "one-isolated",
                    "real",
                    "empty",
                    "ignored",
                    "redis",
                    "same-name",
                    "filter-none",
                    "filter-some",
                    "gated",
                    "gated-filter-lib-only",
                    "gated-filter-all",
                    "hollow",
                ],
            )
        ]
        assert (jobs[0]["msrv"], jobs[0]["services"]) == ("1.85", ["redis"])
        with contextlib.redirect_stderr(io.StringIO()), mock.patch.object(plan, "UNCOVERED", {}):
            with pytest.raises(SystemExit):
                plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--list", "--packages", "ghost"])


class TestWorkspace:
    def test_platform_contracts_run_on_every_os(self, subtests):
        # Formerly rust-panic.yml, rust-process.yml and rust-auth.yml's three-OS matrices.
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        oses = {}
        for job in plan.matrix(packages, root):
            for name in job["sets"]:
                oses.setdefault((job["package"], name), set()).add(job["os"])
        for key in [
            ("aster_forge_panic", "platform"),
            ("aster_forge_utils", "platform"),
            ("aster_forge_tasks", "platform"),
            ("aster_forge_test", "fixture-platform"),
            ("aster_forge_audit", "writer-platform"),
            ("aster_forge_process", "platform"),
            ("aster_forge_auth", "password"),
            ("aster_forge_auth", "accounts"),
        ]:
            with subtests.test(key=key):
                assert oses[key] == {"linux", "macos", "windows"}

    def test_real_repository_passes(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        assert plan.guard(packages, root) == []

    def test_real_matrix_is_unique_and_covers_every_crate(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        jobs = plan.matrix(packages, root)
        names = [job["name"] for job in jobs]
        assert len(names) == len(set(names))
        runs = [(job["package"], name, job["os"]) for job in jobs for name in job["sets"]]
        assert len(runs) == len(set(runs))
        assert {p["name"] for p in packages} == {job["package"] for job in jobs if "generic" in job["sets"]}
        assert [job["name"] for job in jobs if job["services"] and job["os"] != "linux"] == []

    def test_real_crates_with_features_test_every_configuration_in_ci(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        with_features = {p["name"] for p in packages if plan.feature_configs(p)}
        assert "aster_forge_auth" in with_features
        jobs = plan.matrix(packages, root)
        assert {job["package"] for job in jobs if plan.FEATURE_TESTS in job["sets"]} == with_features
        assert {job["os"] for job in jobs if plan.FEATURE_TESTS in job["sets"]} == {"linux"}

    def test_real_coverage_features_keep_what_coverage_enabled_by_hand(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        features = plan.coverage_features(packages, root)
        # The list rust-full.yml spelled out before the plans computed it (RFC 0002 phase 3); its
        # `aster_forge_crypto/hmac-sha256` had since been renamed `hmac`.
        assert {
            "aster_forge_metrics/backend-prometheus",
            "aster_forge_metrics/db",
            "aster_forge_metrics/otlp",
            "aster_forge_metrics/runtime-health",
            "aster_forge_metrics/allocator-metrics",
            "aster_forge_middleware/axum",
            "aster_forge_middleware/metrics",
            "aster_forge_crypto/password",
            "aster_forge_crypto/hmac",
            "aster_forge_crypto/secret-envelope",
            "aster_forge_config/generated-secrets",
        } <= set(features)
        assert [f for f in features if f.split("/")[1] in plan.SERVICE_FEATURES] == []

    def test_ci_reads_the_plans(self):
        rust = (ROOT / ".github/workflows/rust.yml").read_text()
        assert "crate-test-plan.py --list --packages" in rust
        assert "--full" not in rust
        workflow = (ROOT / ".github/workflows/rust-full.yml").read_text()
        assert "--exclude" not in workflow
        assert "cargo hack" not in workflow
        assert "crate-test-plan.py --list)" in workflow
        assert "crate-test-plan.py --coverage-features" in workflow

    def test_real_batched_matrix_runs_every_macos_set_once(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        jobs = plan.matrix(packages, root)
        on_batched_os = [job for job in jobs if job["os"] in plan.BATCHED_OS]
        expected = sorted((job["package"], name) for job in on_batched_os for name in job["sets"])
        batched = plan.batched(jobs)
        mac = [job for job in batched if job["os"] in plan.BATCHED_OS]
        assert len(mac) == len({job["toolchain"] for job in on_batched_os})
        assert sorted((pair["package"], pair["set"]) for job in mac for pair in job["batch"]) == expected
        linux_originals = [
            job
            for job in jobs
            if job["os"] == "linux"
            and job["toolchain"] == "stable"
            and not job["services"]
            and job["name"] not in plan.CACHE_JOBS
            and len(job["sets"]) <= plan.LINUX_BATCH_MAX_SETS
        ]
        linux_batches = [job for job in batched if job["name"].startswith("batch/linux/")]
        assert len(batched) - len(mac) - len(linux_batches) == len(jobs) - len(on_batched_os) - len(linux_originals)


def test_runner_tests_leave_no_target_dir_override_behind():
    # Runs after TestRunner (file order): its probe crate's CARGO_TARGET_DIR must not leak.
    assert os.environ.get("CARGO_TARGET_DIR") == TARGET_DIR_AT_IMPORT


def test_a_run_without_set_names_lists_the_sets_this_host_skips(capsys):
    # Declared sets default to linux: on another host a bare `--run P` must say what it left out.
    package = pkg(
        sets=[
            {"name": "everywhere", "os": ["linux", "macos", "windows"], "checks": ["test"]},
            {"name": "containers", "services": ["redis"], "checks": ["test"]},
            {"name": "linux-only", "checks": ["test"]},
        ]
    )
    with mock.patch.object(plan, "HOST", "macos"):
        assert plan.run(package, [], ROOT, True) == 0
        err = capsys.readouterr().err.splitlines()
        assert err == [
            "note: a/containers not run: its os is linux, this host is macos; name it to run it here",
            "note: a/linux-only not run: its os is linux, this host is macos; name it to run it here",
        ]
        assert plan.run(package, ["linux-only"], ROOT, True) == 0
        assert capsys.readouterr().err == "", "a named set is run, and nothing is listed"
    with mock.patch.object(plan, "HOST", "linux"):
        assert plan.run(package, [], ROOT, True) == 0
        assert capsys.readouterr().err == "", "every set is this host's"
