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
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock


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


class FieldTests(unittest.TestCase):
    def test_defaults(self):
        only = declared(pkg(sets=[{"name": "only"}]))["only"]
        self.assertEqual(only["os"], ["linux"])
        self.assertEqual(only["checks"], ["test", "clippy", "doc"])
        self.assertEqual((only["toolchain"], only["expect"], only["isolated"], only["script"]), ("stable", "pass", False, None))
        self.assertEqual(
            argv(pkg(sets=[{"name": "only"}]), "only"),
            [
                ["cargo", "+stable", "test", "--locked", "-p", "a", "--no-fail-fast", "--all-targets"],
                ["cargo", "+stable", "clippy", "--locked", "-p", "a", "--all-targets", "--", "-D", "warnings"],
                ["cargo", "+stable", "doc", "--locked", "-p", "a", "--no-deps"],
            ],
        )

    def test_doc_check_denies_rustdoc_warnings(self):
        package = pkg(sets=[{"name": "d", "checks": ["doc"]}])
        self.assertEqual(plan.steps(package, declared(package)["d"], ROOT, Path())[0]["env"], {"RUSTDOCFLAGS": "-D warnings"})

    def test_features_and_no_default_features(self):
        package = pkg(features={"x": [], "y": []}, sets=[{"name": "s", "no-default-features": True, "features": ["x", "y"], "checks": ["clippy"]}])
        self.assertEqual(argv(package, "s"), [[
            "cargo", "+stable", "clippy", "--locked", "-p", "a", "--no-default-features", "--features", "x,y",
            "--all-targets", "--", "-D", "warnings",
        ]])

    def test_all_features_without_exclusive_groups(self):
        package = pkg(features={"x": []}, sets=[{"name": "s", "all-features": True, "checks": ["test"]}])
        self.assertIn("--all-features", argv(package, "s")[0])

    def test_all_features_respects_exclusive_groups(self):
        package = pkg(
            features={"default": ["aws"], "aws": ["jwt"], "rc": ["jwt"], "jwt": [], "pw": []},
            exclusive=[["aws", "rc"]], sets=[{"name": "s", "all-features": True, "checks": ["test"]}],
        )
        command = argv(package, "s")[0]
        self.assertEqual(command[6:9], ["--no-default-features", "--features", "aws,default,jwt,pw"])

    def test_tests_lib_and_test_args(self):
        package = pkg(targets=[("t1", "test", None), ("t2", "test", None)],
                      sets=[{"name": "s", "tests": ["t1", "lib", "t2"], "test-args": ["--ignored"], "checks": ["test"]}])
        self.assertEqual(argv(package, "s"), [[
            "cargo", "+stable", "test", "--locked", "-p", "a", "--no-fail-fast",
            "--test", "t1", "--lib", "--test", "t2", "--", "--ignored",
        ]])

    def test_a_test_target_sharing_its_name_with_a_bench(self):
        package = pkg(targets=[("cache", "test", None), ("cache", "bench", None)], sets=[{"name": "s", "tests": ["cache"], "checks": ["test"]}])
        self.assertEqual(argv(package, "s")[0][-2:], ["--test", "cache"])

    def test_examples_and_doctests(self):
        package = pkg(features={"x": []}, targets=[("flow", "example", None)],
                      sets=[{"name": "s", "features": ["x"], "examples": ["flow"], "checks": ["test", "doctest"]}])
        self.assertEqual(argv(package, "s")[1:], [
            ["cargo", "+stable", "run", "--locked", "-p", "a", "--features", "x", "--example", "flow"],
            ["cargo", "+stable", "test", "--locked", "-p", "a", "--features", "x", "--doc"],
        ])

    def test_jobs_group_sets_by_package_os_and_toolchain(self):
        package = pkg(sets=[
            {"name": "everywhere", "os": ["linux", "macos", "windows"], "toolchain": "msrv", "checks": ["test"]},
            {"name": "pinned", "toolchain": "nightly-2026-04-12", "checks": ["clippy"]},
            {"name": "redis", "services": ["redis"], "checks": ["test"]},
            {"name": "mac-only", "os": ["macos"], "toolchain": "msrv", "checks": ["clippy"]},
            {"name": "linux-msrv", "toolchain": "msrv", "checks": ["test"]},
        ])
        jobs = {job["name"]: job for job in plan.matrix([package], ROOT)}
        self.assertEqual({name: job["sets"] for name, job in jobs.items()}, {
            "a/linux": ["generic", "redis"],
            "a/linux/msrv": ["everywhere", "linux-msrv"],
            "a/macos/msrv": ["everywhere", "mac-only"],
            "a/windows/msrv": ["everywhere"],
            "a/linux/nightly-2026-04-12": ["pinned"],
        })
        self.assertEqual(jobs["a/linux"], {
            "name": "a/linux", "package": "a", "os": "linux", "runner": "ubuntu-latest", "toolchain": "stable",
            "msrv": "1.95.0", "components": "clippy", "services": ["redis"], "sets": ["generic", "redis"],
        })
        self.assertEqual((jobs["a/windows/msrv"]["runner"], jobs["a/windows/msrv"]["toolchain"]), ("windows-latest", "1.95.0"))
        # Clippy only where a set lints; the MSRV extra toolchain only with the generic set.
        self.assertEqual((jobs["a/windows/msrv"]["components"], jobs["a/macos/msrv"]["components"]), ("", "clippy"))
        self.assertEqual({jobs[name]["msrv"] for name in jobs if name != "a/linux"}, {""})
        self.assertEqual((jobs["a/linux/nightly-2026-04-12"]["toolchain"], jobs["a/linux/nightly-2026-04-12"]["components"]),
                         ("nightly-2026-04-12", "clippy"))

    def test_services_stay_in_linux_jobs(self):
        package = pkg(sets=[
            {"name": "redis", "services": ["redis"], "toolchain": "msrv", "checks": ["test"]},
            {"name": "platform", "os": ["linux", "macos", "windows"], "toolchain": "msrv", "checks": ["test"]},
        ])
        services = {job["name"]: job["services"] for job in plan.matrix([package], ROOT)}
        self.assertEqual(services, {"a/linux": [], "a/linux/msrv": ["redis"], "a/macos/msrv": [], "a/windows/msrv": []})
        self.assert_no_services_off_linux(plan.matrix([package], ROOT))
        self.assertTrue(errors(pkg(sets=[{"name": "redis", "services": ["redis"], "os": ["macos"]}])))

    def assert_no_services_off_linux(self, jobs):
        self.assertEqual([job["name"] for job in jobs if job["services"] and job["os"] != "linux"], [])

    def test_a_job_with_more_sets_than_steps_splits_into_parts(self):
        many = [{"name": f"s{index}", "checks": ["test"]} for index in range(plan.MAX_SETS_PER_JOB - 1)]
        self.assertEqual([job["name"] for job in plan.matrix([pkg(sets=many)], ROOT)], ["a/linux"])
        more = [{"name": f"s{index}", "checks": ["test"]} for index in range(2 * plan.MAX_SETS_PER_JOB)]
        jobs = plan.matrix([pkg(sets=more)], ROOT)
        self.assertEqual([job["name"] for job in jobs], ["a/linux/part-1", "a/linux/part-2", "a/linux/part-3"])
        self.assertTrue(all(len(job["sets"]) <= plan.MAX_SETS_PER_JOB for job in jobs))
        # Every set runs exactly once, in declared order, generic first.
        self.assertEqual([name for job in jobs for name in job["sets"]], ["generic", *(s["name"] for s in more)])
        # Only the part with the generic set installs the extra MSRV toolchain.
        self.assertEqual([job["msrv"] for job in jobs], ["1.95.0", "", ""])
        self.assertEqual({job["components"] for job in jobs}, {"clippy"})

    def test_workflow_runs_every_set_step_after_a_failure(self):
        # The matrix carries each job's sets; rust-crate-tests.yml runs them as steps that do not
        # stop at a failed set (a failed step still fails the job).
        workflow = (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()
        conditions = re.findall(r"if: \$\{\{ (.*matrix\.sets\[(\d+)\].*) \}\}", workflow)
        self.assertEqual([int(index) for _, index in conditions], list(range(plan.MAX_SETS_PER_JOB)))
        for condition, index in conditions:
            with self.subTest(step=index):
                self.assertEqual(condition, f"!cancelled() && steps.setup.outcome == 'success' && matrix.sets[{index}]")
        self.assertEqual(workflow.count('--run "$PACKAGE" "$SET"'), plan.MAX_SETS_PER_JOB)
        self.assertIn("name: ${{ matrix.name }}", workflow)

    def test_macos_jobs_collapse_into_one_batched_job_per_toolchain(self):
        a = pkg(name="a", sets=[
            {"name": "everywhere", "os": ["linux", "macos", "windows"], "toolchain": "msrv", "checks": ["test"]},
            {"name": "mac-lint", "os": ["macos"], "toolchain": "msrv", "checks": ["clippy"]},
        ])
        b = pkg(name="b", sets=[{"name": "platform", "os": ["linux", "macos"], "toolchain": "msrv", "checks": ["test"]}])
        jobs = plan.batched(plan.matrix([a, b], ROOT))
        mac = [job for job in jobs if job["os"] == "macos"]
        self.assertEqual(len(mac), 1)
        self.assertEqual(mac[0], {
            "name": "batch/macos/msrv", "package": "", "os": "macos", "runner": "macos-latest", "toolchain": "1.95.0",
            "msrv": "", "components": "clippy", "services": [], "sets": [],
            "batch": [{"package": "a", "set": "everywhere"}, {"package": "a", "set": "mac-lint"},
                      {"package": "b", "set": "platform"}],
        })
        # Other OSes keep one job per package x OS x toolchain, with an empty batch.
        others = {job["name"]: job for job in jobs if job["os"] != "macos"}
        self.assertEqual(set(others), {"a/linux", "a/linux/msrv", "a/windows/msrv", "b/linux", "b/linux/msrv"})
        self.assertEqual({len(job["batch"]) for job in others.values()}, {0})
        self.assertEqual(others["a/windows/msrv"]["sets"], ["everywhere"])

    def test_batched_jobs_keep_toolchains_apart_and_share_one_msrv(self):
        stable = pkg(name="a", sets=[{"name": "mac-stable", "os": ["macos"], "checks": ["test"]}])
        msrv = pkg(name="b", sets=[{"name": "mac-msrv", "os": ["macos"], "toolchain": "msrv", "checks": ["test"]}])
        names = sorted(job["name"] for job in plan.batched(plan.matrix([stable, msrv], ROOT)) if job["os"] == "macos")
        self.assertEqual(names, ["batch/macos", "batch/macos/msrv"])
        jobs = [{"name": f"{n}/macos", "package": n, "os": "macos", "toolchain": "stable", "msrv": v,
                 "components": "", "sets": ["generic"]} for n, v in (("a", "1.95.0"), ("b", "1.96.0"))]
        with self.assertRaises(SystemExit) as raised:
            plan.batched(jobs)
        self.assertIn("1.95.0, 1.96.0", str(raised.exception))

    def test_run_batch_runs_every_pair_after_a_failure(self):
        calls = []
        def fake_run(package, names, root, dry_run):
            calls.append((package["name"], names))
            return 1 if names == ["bad"] else 0
        pairs = [{"package": "a", "set": "bad"}, {"package": "b", "set": "good"}]
        packages = {"a": {"name": "a"}, "b": {"name": "b"}}
        with mock.patch.object(plan, "run", fake_run), mock.patch.dict(os.environ, {}, clear=True), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(plan.run_batch(pairs, packages, ROOT, False), 1)
        self.assertEqual(calls, [("a", ["bad"]), ("b", ["good"])])
        self.assertIn("1 of 2 batched set(s) failed: a/bad", err.getvalue())
        with mock.patch.object(plan, "run", fake_run), mock.patch.dict(os.environ, {}, clear=True), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(plan.run_batch(pairs[1:], packages, ROOT, False), 0)
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(plan.run_batch([{"package": "zz", "set": "x"}], packages, ROOT, False), 1)

    def test_workflow_runs_the_batch_step(self):
        workflow = (ROOT / ".github/workflows/rust-crate-tests.yml").read_text()
        self.assertIn("if: ${{ !cancelled() && steps.setup.outcome == 'success' && matrix.batch[0] }}", workflow)
        self.assertEqual(workflow.count('--run-batch "$BATCH"'), 1)
        self.assertIn("BATCH: ${{ toJson(matrix.batch) }}", workflow)

    def test_compile_error_builds_without_tests(self):
        package = pkg(features={"x": [], "y": []}, sets=[{"name": "s", "features": ["x", "y"], "expect": "compile-error"}])
        step = plan.steps(package, declared(package)["s"], ROOT, Path())[0]
        self.assertEqual((step["argv"], step["expect"]), (["cargo", "+stable", "check", "--locked", "-p", "a", "--features", "x,y"], "fail"))

    def test_isolated_builds_the_consumer(self):
        package = pkg(features={"x": []}, sets=[{"name": "s", "isolated": True, "no-default-features": True, "features": ["x"]}])
        self.assertEqual(argv(package, "s"), [["cargo", "+stable", "check", "--manifest-path", str(Path("/consumer/Cargo.toml"))]])
        with tempfile.TemporaryDirectory() as tmp:
            plan.write_consumer(package, declared(package)["s"], Path(tmp), Path(tmp))
            manifest = (Path(tmp) / "Cargo.toml").read_text()
        self.assertIn('default-features = false, features = ["x"]', manifest)
        self.assertIn("[workspace]", manifest)

    def test_script_runs_with_the_package_and_toolchain(self):
        package = pkg(sets=[{"name": "s", "script": "scripts/ci/check-results.py", "toolchain": "msrv"}])
        step = plan.steps(package, declared(package)["s"], ROOT, Path())[0]
        self.assertEqual(step["argv"][1:], [str(ROOT / "scripts/ci/check-results.py"), "a"])
        self.assertEqual(step["env"], {"RUSTUP_TOOLCHAIN": "1.95.0"})
        shell = pkg(sets=[{"name": "s", "script": "scripts/test-auth-features.sh"}])
        self.assertEqual(plan.steps(shell, declared(shell)["s"], ROOT, Path())[0]["argv"][0], "bash")
        self.assertEqual(plan.matrix([package], ROOT)[1]["components"], "")  # a/linux/msrv: script only

    def test_generic_set(self):
        commands = [step["argv"] for step in plan.generic_steps(pkg(exclusive=[["x", "y"]], features={"x": [], "y": []}))]
        self.assertEqual(commands[0], ["cargo", "+1.95.0", "check", "--locked", "-p", "a", "--all-targets"])
        self.assertEqual(commands[3][6:9], ["--all-targets", "--no-default-features", "--features"])
        self.assertEqual(commands[3][9], "x")
        windows = pkg(metadata={"docs": {"rs": {"default-target": "x86_64-pc-windows-msvc"}}})
        self.assertIn(["rustup", "target", "add", "--toolchain", "stable", "x86_64-pc-windows-msvc"],
                      [step["argv"] for step in plan.generic_steps(windows)])


class FeatureConfigurationTests(unittest.TestCase):
    """The implicit feature-builds (PR CI) and feature-tests (Full Validation) sets, #266/#267."""

    def configs(self, package, full=False):
        return [" ".join(plan.feature_args(package, config)) for config in plan.feature_configs(package, full)]

    def test_no_default_features_then_each_feature_alone(self):
        package = pkg(features={"default": ["x"], "x": [], "y": [], "z": ["y"]})
        # `x` alone differs from the default build: that one also enables `default`.
        self.assertEqual(self.configs(package), [
            "--no-default-features", "--no-default-features --features x", "--no-default-features --features y",
            "--no-default-features --features z",
        ])
        # A feature enabling exactly what the default build enables is skipped (generic covers it).
        self.assertNotIn("--no-default-features --features default",
                         self.configs(pkg(features={"default": ["x"], "x": []})))

    def test_without_default_features_the_generic_set_already_builds_no_features(self):
        self.assertEqual(self.configs(pkg(features={"x": [], "y": ["x"]})),
                         ["--no-default-features --features x", "--no-default-features --features y"])

    def test_a_crate_without_features_has_no_configuration_and_no_set(self):
        package = pkg(features={})
        self.assertEqual(plan.feature_configs(package, True), [])
        self.assertEqual([job["sets"] for job in plan.matrix([package], ROOT, full=True)], [["generic"]])
        # An empty `default` still differs from no default features: `cfg(feature = "default")`.
        self.assertEqual(self.configs(pkg(features={"default": []})), ["--no-default-features"])

    def test_a_feature_enabling_two_exclusive_members_is_skipped(self):
        package = pkg(features={"aws": [], "ring": [], "both": ["aws", "ring"], "x": []}, exclusive=[["aws", "ring"]])
        self.assertEqual(self.configs(package), [
            "--no-default-features --features aws", "--no-default-features --features ring",
            "--no-default-features --features x",
        ])

    def test_full_validation_also_tests_every_compatible_feature(self):
        package = pkg(features={"default": ["aws"], "aws": [], "ring": [], "x": []}, exclusive=[["aws", "ring"]])
        self.assertEqual(self.configs(package, full=True)[-1], "--no-default-features --features aws,default,x")
        # Without exclusive groups the compatible build is --all-features, unless an earlier
        # configuration already enables everything.
        self.assertEqual(self.configs(pkg(features={"x": [], "y": []}), full=True)[-1], "--all-features")
        self.assertEqual(self.configs(pkg(features={"x": []}), full=True), ["--no-default-features --features x"])

    def test_checks_in_pr_ci_and_tests_in_full_validation(self):
        package = pkg(features={"default": ["x"], "x": [], "y": []})
        self.assertEqual([step["argv"] for step in plan.feature_steps(package, False)][::2], [
            ["cargo", "+stable", "check", "--locked", "-p", "a", "--all-targets", "--no-default-features"],
            ["cargo", "+stable", "check", "--locked", "-p", "a", "--all-targets", "--no-default-features", "--features", "y"],
        ])
        self.assertEqual(plan.feature_steps(package, True)[2]["argv"], [
            "cargo", "+stable", "test", "--locked", "-p", "a", "--all-targets", "--no-default-features", "--features", "y",
            "--no-fail-fast",
        ])
        self.assertEqual([step["features"] for step in plan.feature_steps(package, False)],
                         ["--no-default-features", "--no-default-features --features x",
                          "--no-default-features --features y"])

    def test_feature_tests_must_run_a_test_in_each_gated_target_they_build(self):
        package = pkg(features={"x": [], "y": []}, targets=[("on-x", "test", ["x"]), ("on-xy", "test", ["x", "y"])])
        self.assertEqual([step.get("count") for step in plan.feature_steps(package, True)],
                         [["on-x"], [], ["on-x", "on-xy"]])
        self.assertEqual({tuple(step.get("count", ())) for step in plan.feature_steps(package, False)}, {()})

    def test_the_feature_set_joins_the_linux_stable_job_after_generic(self):
        package = pkg(features={"x": []}, sets=[{"name": "mac", "os": ["macos"], "checks": ["test"]}])
        self.assertEqual({job["name"]: job["sets"] for job in plan.matrix([package], ROOT)},
                         {"a/linux": ["generic", "feature-builds"], "a/macos": ["mac"]})
        self.assertEqual({job["name"]: job["sets"] for job in plan.matrix([package], ROOT, full=True)},
                         {"a/linux": ["generic", "feature-tests"], "a/macos": ["mac"]})

    def test_implicit_set_names_are_reserved(self):
        for name in plan.IMPLICIT:
            with self.subTest(name=name):
                self.assertTrue(errors(pkg(sets=[{"name": name}])))

    def test_every_configuration_runs_after_a_failure_and_the_summary_lists_the_failures(self):
        package = pkg(features={"x": [], "y": []})
        ran = []
        def fake_execute(step, package, root):
            ran.append(step["features"])
            return "exited with 101" if step["features"].endswith("x") else None
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(plan, "execute", fake_execute), \
                mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(Path(tmp) / "summary.md")}, clear=True), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(plan.run_feature_set(package, False, ROOT, False), 1)
            summary = (Path(tmp) / "summary.md").read_text()
        self.assertEqual(ran, ["--no-default-features --features x", "--no-default-features --features y"])
        self.assertIn("1 of 2 feature configuration(s) of a failed: --no-default-features --features x", err.getvalue())
        self.assertIn("| `--no-default-features --features x` | failed |", summary)
        self.assertIn("| `--no-default-features --features y` | passed |", summary)
        with mock.patch.object(plan, "execute", return_value=None), mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(plan.run_feature_set(package, True, ROOT, False), 0)

    def test_coverage_takes_the_features_of_linux_test_sets_without_services(self):
        db = pkg("db", features={"default": ["aws"], "aws": [], "ring": [], "pool": [], "cli": [], "mac": [],
                                 "lint": [], "containers": ["pool"], "broken": []},
                 exclusive=[["aws", "ring"]], sets=[
                     {"name": "pool", "no-default-features": True, "features": ["pool", "ring"], "checks": ["test"]},
                     {"name": "cli", "features": ["cli"]},
                     {"name": "mac", "features": ["mac"], "os": ["macos"], "checks": ["test"]},
                     {"name": "lint", "features": ["lint"], "checks": ["clippy"]},
                     {"name": "containers", "features": ["containers"], "services": ["postgres"], "checks": ["test"]},
                     {"name": "broken", "features": ["broken"], "expect": "compile-error"},
                 ])
        everything = pkg("all", features={"default": ["x"], "x": [], "y": []}, sets=[{"name": "all", "all-features": True}])
        # `ring` is dropped by its exclusive group; macOS-only, Clippy-only, service and
        # compile-error sets add nothing.
        self.assertEqual(plan.coverage_features([db, everything], ROOT), ["all/x", "all/y", "db/cli", "db/pool"])


class ExclusiveFeatureTests(unittest.TestCase):
    def test_compatible_features_drop_later_members_and_what_implies_them(self):
        package = pkg(features={"default": ["b"], "a": [], "b": [], "c": ["b"], "d": ["dep:x", "x/b"], "e": ["a"]},
                      exclusive=[["a", "b"]])
        self.assertEqual(plan.compatible(package), ["a", "d", "e"])

    def test_group_naming_a_missing_feature_fails(self):
        found = errors(pkg(features={"a": []}, exclusive=[["a", "ghost"]]))
        self.assertEqual(found, ["a: exclusive-features names unknown feature 'ghost'"])

    def test_malformed_groups_fail(self):
        for value in ("a", [["a"]], ["a", "b"], [[1, 2]], {"a": "b"}):
            with self.subTest(value=value):
                found = errors(pkg(features={"a": [], "b": []}, exclusive=value))
                self.assertEqual(len(found), 1, found)
                self.assertIn("exclusive-features must be a list", found[0])


class GuardTests(unittest.TestCase):
    def assert_one_error(self, found, *fragments):
        self.assertEqual(len(found), 1, found)
        for fragment in fragments:
            self.assertIn(fragment, found[0])

    def test_uncovered_required_features_target_fails(self):
        self.assert_one_error(
            errors(pkg(features={"x": []}, targets=[("gated", "test", ["x"])])),
            "a: test target gated needs features ['x']", "declare a [[package.metadata.aster-forge.test]] set",
        )

    def test_set_enabling_the_features_covers_the_target(self):
        self.assertEqual(errors(pkg(features={"x": []}, targets=[("gated", "test", ["x"])], sets=[{"name": "x", "features": ["x"]}])), [])

    def test_default_features_cover_the_target(self):
        self.assertEqual(errors(pkg(features={"default": ["x"], "x": []}, targets=[("gated", "test", ["x"])])), [])

    def test_feature_reached_only_through_an_implied_feature(self):
        package = pkg(features={"full": ["mid"], "mid": ["x", "dep:serde"], "x": []}, targets=[("gated", "test", ["x"])],
                      sets=[{"name": "full", "no-default-features": True, "features": ["full"], "checks": ["test"]}])
        self.assertEqual(errors(package), [])

    def test_set_that_does_not_run_the_target_does_not_cover_it(self):
        for extra in ({"checks": ["clippy"]}, {"tests": ["other"]}, {"expect": "compile-error"}, {"isolated": True}):
            with self.subTest(extra=extra):
                package = pkg(features={"x": []}, targets=[("gated", "test", ["x"]), ("other", "test", None)],
                              sets=[{"name": "x", "features": ["x"], **extra}])
                self.assert_one_error(errors(package), "test target gated")

    def test_examples_and_benches_are_covered_by_the_all_features_clippy(self):
        package = pkg(features={"x": []}, targets=[("demo", "example", ["x"]), ("speed", "bench", ["x"])])
        self.assertEqual(errors(package), [])

    def test_listed_examples_count_only_when_the_tests_run(self):
        targets = [("demo", "example", ["y"])]
        for checks, covered in ((["doc"], False), (["test"], True)):
            with self.subTest(checks=checks):
                package = pkg(features={"x": [], "y": []}, exclusive=[["x", "y"]], targets=targets,
                              sets=[{"name": "y", "features": ["y"], "tests": ["lib"], "examples": ["demo"], "checks": checks}])
                self.assertEqual(errors(package) == [], covered, errors(package))

    def test_examples_behind_an_excluded_feature_need_a_set(self):
        package = pkg(features={"x": [], "y": []}, exclusive=[["x", "y"]], targets=[("demo", "example", ["y"])])
        self.assert_one_error(errors(package), "example target demo")
        package["metadata"]["aster-forge"]["test"] = [{"name": "y", "features": ["y"], "checks": ["clippy"]}]
        self.assertEqual(errors(package), [])

    def test_uncovered_entry_excuses_its_target_and_goes_stale(self):
        gated = pkg(features={"x": []}, targets=[("gated", "test", ["x"])])
        self.assertEqual(errors(gated, uncovered={("a", "gated"): "TODO(RFC-0002 phase 2)"}), [])
        covered = pkg(features={"x": []}, targets=[("gated", "test", ["x"])], sets=[{"name": "x", "features": ["x"]}])
        self.assert_one_error(errors(covered, uncovered={("a", "gated"): "TODO(RFC-0002 phase 2)"}), "no longer needed")
        self.assert_one_error(errors(pkg(), uncovered={("a", "gone"): "TODO"}), "a -> gone")

    def test_every_uncovered_entry_names_its_phase_or_issue(self):
        for key, reason in plan.UNCOVERED.items():
            with self.subTest(key=key):
                self.assertRegex(reason, r"^TODO\(RFC-0002 phase \d+(, #\d+)?\): \S")

    def test_duplicate_reserved_and_malformed_names_fail(self):
        self.assert_one_error(errors(pkg(sets=[{"name": "s"}, {"name": "s"}])), "a/s", "duplicate set name")
        for name in ("generic", "Upper", "-x", "", None):
            with self.subTest(name=name):
                self.assertTrue(errors(pkg(sets=[{"name": name} if name is not None else {}])))

    def test_missing_script_fails(self):
        for path in ("scripts/ghost.sh", "scripts", "../outside.sh", "/bin/sh"):
            with self.subTest(path=path):
                self.assert_one_error(errors(pkg(sets=[{"name": "s", "script": path}])), "a/s", "does not exist in the repository")

    def test_script_sets_take_no_cargo_fields(self):
        found = errors(pkg(features={"x": []}, sets=[{"name": "s", "script": "scripts/ci/check-results.py", "features": ["x"]}]))
        self.assert_one_error(found, "script sets take only", "remove features")

    def test_build_only_sets_take_no_test_fields(self):
        for extra in ({"expect": "compile-error"}, {"isolated": True}):
            with self.subTest(extra=extra):
                self.assert_one_error(errors(pkg(sets=[{"name": "s", "checks": ["test"], **extra}])), "only build; remove checks")

    def test_service_features_need_services(self):
        features = {"database-container-tests": ["test-support"], "test-support": [], "wide": ["database-container-tests"]}
        for selection in ({"features": ["wide"]}, {"all-features": True}):
            with self.subTest(selection=selection):
                found = errors(pkg(features=features, sets=[{"name": "s", **selection}]))
                self.assert_one_error(found, "service-requiring database-container-tests without services")
        self.assertEqual(errors(pkg(features=features, sets=[{"name": "s", "features": ["wide"], "services": ["postgres"]}])), [])

    def test_services_run_on_linux_only(self):
        self.assert_one_error(errors(pkg(sets=[{"name": "s", "services": ["redis"], "os": ["linux", "macos"]}])), 'os = ["linux"]')

    def test_malformed_metadata_fails_with_a_clear_error(self):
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
            with self.subTest(raw=raw):
                found = errors(pkg(features={"x": []}, targets=[("demo", "example", None)], sets=[raw]))
                self.assert_one_error(found, "a/s:", fragment)
        for sets in ({"name": "s"}, ["s"], "s"):
            with self.subTest(sets=sets):
                self.assert_one_error(errors(pkg(sets=sets)), "must be [[package.metadata.aster-forge.test]] tables")
        self.assert_one_error(errors(pkg(sets=[{"name": "s", "toolchain": "msrv"}], rust_version=None)), "needs the package's rust-version")

    def test_packages_without_metadata_get_only_the_generic_set(self):
        for metadata in (None, {}):
            with self.subTest(metadata=metadata):
                package = pkg(metadata=metadata)
                self.assertEqual(errors(package), [])
                self.assertEqual([job["sets"] for job in plan.matrix([package], ROOT)], [["generic"]])


class OutputParsingTests(unittest.TestCase):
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
        self.assertEqual(plan.passed_per_target(output), {"src/lib.rs": 2, "tests/empty.rs": 0, "tests/win-dash.rs": 1})

    def test_colored_output(self):
        # Rust CI sets CARGO_TERM_COLOR=always, so cargo and libtest color their status words.
        output = ("\x1b[1m\x1b[92m     Running\x1b[0m tests/real.rs (target/debug/deps/real-0123)\n"
                  "test result: \x1b[32mok\x1b[0m. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n")
        self.assertEqual(plan.passed_per_target(output), {"tests/real.rs": 1})


def write_crate(root, name, manifest_extra="", files=None):
    (root / "Cargo.toml").write_text(f'[workspace]\nmembers = ["{name}"]\nresolver = "3"\n')
    crate = root / name
    for path, text in {"src/lib.rs": "", **(files or {})}.items():
        (crate / path).parent.mkdir(parents=True, exist_ok=True)
        (crate / path).write_text(text)
    (crate / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\nrust-version = "1.85"\n\n{manifest_extra}'
    )
    subprocess.run(["cargo", "generate-lockfile", "--offline", "--manifest-path", str(root / "Cargo.toml")], check=True,
                   capture_output=True)


class RunnerTests(unittest.TestCase):
    """Real cargo on throwaway crates without dependencies."""

    def run_sets(self, root, *args):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = plan.main(["--manifest-path", str(root / "Cargo.toml"), "--run", "probe", *args])
        return code, stderr.getvalue()

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.env = mock.patch.dict(os.environ, {"CARGO_TARGET_DIR": str(self.root / "target")})
        self.env.start()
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
            {"name": "gated-filter-lib-only", "features": ["g"], "test-args": ["--exact", "tests::unit"], "checks": ["test"]},
            {"name": "gated-filter-all", "features": ["g"], "test-args": ["unit"], "checks": ["test"]},
            {"name": "hollow", "features": ["h"], "checks": ["test"]},
        ]
        toml = "[features]\na = []\nb = []\ng = []\nh = []\n\n" + "".join(
            "[[package.metadata.aster-forge.test]]\n" + "".join(f"{k} = {json.dumps(v)}\n" for k, v in s.items()) + "\n"
            for s in sets
        ) + '[[test]]\nname = "gated"\nrequired-features = ["g"]\n\n[[test]]\nname = "hollow"\nrequired-features = ["h"]\n\n'
        write_crate(self.root, "probe", toml, {
            "src/lib.rs": '#[cfg(all(feature = "a", feature = "b"))]\ncompile_error!("a and b are exclusive");\n'
                          "#[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() {}\n}\n",
            "tests/real.rs": "#[test]\nfn runs() {}\n",
            "tests/empty.rs": '#![cfg(feature = "never")]\n',
            # An integration test named like the library, compiled empty.
            "tests/probe.rs": '#![cfg(feature = "never")]\n',
            "tests/gated.rs": "#[test]\nfn unit_in_gated() {}\n",
            # Built once `h` is on (its required feature), but compiled empty.
            "tests/hollow.rs": '#![cfg(feature = "never")]\n',
        })

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def test_compile_error_that_fails_passes_and_one_that_builds_fails(self):
        self.assertEqual(self.run_sets(self.root, "both")[0], 0)
        code, stderr = self.run_sets(self.root, "one")
        self.assertEqual(code, 1)
        self.assertIn("expected a compile error, but it built", stderr)

    def test_isolated_consumer(self):
        self.assertEqual(self.run_sets(self.root, "both-isolated")[0], 0)
        self.assertEqual(self.run_sets(self.root, "one-isolated")[0], 0)

    def test_listed_targets_must_run_tests(self):
        self.assertEqual(self.run_sets(self.root, "real")[0], 0)
        code, stderr = self.run_sets(self.root, "empty")
        self.assertEqual(code, 1)
        self.assertIn("no test ran in empty", stderr)
        # `--ignored` runs only ignored tests: none here, so the target ran nothing.
        self.assertIn("no test ran in real", self.run_sets(self.root, "ignored")[1])

    def test_a_target_named_like_the_library_is_counted_on_its_own(self):
        # The library's unit test must not count for the empty integration test `probe`.
        code, stderr = self.run_sets(self.root, "same-name")
        self.assertEqual(code, 1)
        self.assertIn("no test ran in probe", stderr)
        self.assertNotIn("lib", stderr.split("no test ran in", 1)[1])

    def test_every_feature_gated_target_built_without_tests_must_run_a_test(self):
        # Without `tests`, the guard counts a set as covering each gated target its features build,
        # so each such target must run a test even though the lib runs some.
        self.assertEqual(self.run_sets(self.root, "gated")[0], 0)
        code, stderr = self.run_sets(self.root, "gated-filter-lib-only")
        self.assertEqual(code, 1)
        self.assertIn("no test ran in gated", stderr)
        self.assertEqual(self.run_sets(self.root, "gated-filter-all")[0], 0)
        code, stderr = self.run_sets(self.root, "hollow")
        self.assertEqual(code, 1)
        self.assertIn("no test ran in hollow", stderr)

    def test_the_generic_test_run_checks_the_gated_targets_default_features_build(self):
        package = pkg(features={"default": ["x"], "x": [], "y": []},
                      targets=[("on", "test", ["x"]), ("off", "test", ["y"]), ("plain", "test", None)])
        test_step = next(step for step in plan.generic_steps(package) if step["argv"][2] == "test")
        self.assertEqual(test_step["count"], ["on"])
        self.assertEqual(plan.gated_tests(package, {**plan.DEFAULTS, "features": ["y"], "no-default-features": True}), ["off"])

    def test_a_name_filter_over_all_targets_must_run_a_test(self):
        code, stderr = self.run_sets(self.root, "filter-none")
        self.assertEqual(code, 1)
        self.assertIn("the test-args filter must select at least one test", stderr)
        self.assertEqual(self.run_sets(self.root, "filter-some")[0], 0)

    def test_missing_service_fails_the_set(self):
        with mock.patch.object(plan, "docker_ready", return_value=False):
            code, stderr = self.run_sets(self.root, "redis")
        self.assertEqual(code, 1)
        self.assertIn("probe/redis needs redis, but Docker is unavailable", stderr)

    def test_unknown_set_fails(self):
        code, stderr = self.run_sets(self.root, "ghost")
        self.assertEqual(code, 1)
        self.assertIn("no test set named ghost", stderr)

    def test_feature_builds_check_each_configuration_with_cargo(self):
        self.assertEqual(self.run_sets(self.root, "feature-builds")[0], 0)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--run", "probe", "feature-tests", "--dry-run"])
        self.assertEqual(code, 0)
        # The probe has no default features: the generic set already builds none.
        self.assertEqual(stdout.getvalue().splitlines(), [
            *(f"cargo +stable test --locked -p probe --all-targets --no-default-features --features {f} --no-fail-fast"
              for f in "abgh"),
            "cargo +stable test --locked -p probe --all-targets --all-features --no-fail-fast",
        ])

    def test_feature_tests_fail_on_a_gated_target_that_runs_nothing_and_keep_going(self):
        # `hollow` needs `h` but compiles empty: the `h` configuration fails, the others still run.
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("GITHUB_STEP_SUMMARY", None)
            code, stderr = self.run_sets(self.root, "feature-tests")
        self.assertEqual(code, 1)
        self.assertIn("no test ran in hollow", stderr)
        # The probe's `a` and `b` are exclusive without declaring it, so --all-features fails to build too.
        self.assertIn("2 of 5 feature configuration(s) of probe failed: --no-default-features --features h; --all-features",
                      stderr)

    def test_dry_run_prints_without_running(self):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout), mock.patch.object(plan, "docker_ready", side_effect=AssertionError):
            code = plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--run", "probe", "both", "redis", "--dry-run"])
        self.assertEqual(code, 0)
        self.assertEqual(stdout.getvalue().splitlines(), [
            "! cargo +stable check --locked -p probe --features a,b",
            "cargo +stable test --locked -p probe --no-fail-fast --test real",
        ])

    def test_check_and_list_from_cargo_metadata(self):
        stale = {("ghost", "gone"): "TODO(RFC-0002 phase 2): a target of a crate outside the fixture"}
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as stderr, \
                mock.patch.object(plan, "UNCOVERED", stale):
            self.assertEqual(plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--check"]), 1)
        self.assertIn("UNCOVERED entry no longer needed", stderr.getvalue())
        with contextlib.redirect_stdout(io.StringIO()) as stdout, mock.patch.object(plan, "UNCOVERED", {}):
            self.assertEqual(plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--list", "--packages", "probe"]), 0)
        jobs = json.loads(stdout.getvalue())
        # The implicit feature-builds set follows generic.
        self.assertEqual([(job["name"], job["sets"]) for job in jobs], [("probe/linux", [
            "generic", "feature-builds", "both", "one", "both-isolated", "one-isolated", "real", "empty", "ignored",
            "redis", "same-name", "filter-none", "filter-some", "gated", "gated-filter-lib-only", "gated-filter-all",
            "hollow",
        ])])
        self.assertEqual((jobs[0]["msrv"], jobs[0]["services"]), ("1.85", ["redis"]))
        with contextlib.redirect_stderr(io.StringIO()), mock.patch.object(plan, "UNCOVERED", {}):
            with self.assertRaises(SystemExit):
                plan.main(["--manifest-path", str(self.root / "Cargo.toml"), "--list", "--packages", "ghost"])


class WorkspaceTests(unittest.TestCase):
    def test_platform_contracts_run_on_every_os(self):
        # Formerly rust-panic.yml, rust-process.yml and rust-auth.yml's three-OS matrices.
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        oses = {}
        for job in plan.matrix(packages, root):
            for name in job["sets"]:
                oses.setdefault((job["package"], name), set()).add(job["os"])
        for key in [("aster_forge_panic", "platform"), ("aster_forge_utils", "platform"), ("aster_forge_tasks", "platform"),
                    ("aster_forge_test", "fixture-platform"), ("aster_forge_audit", "writer-platform"),
                    ("aster_forge_process", "platform"), ("aster_forge_auth", "jwt-credentials"),
                    ("aster_forge_auth", "no-jwt")]:
            with self.subTest(key=key):
                self.assertEqual(oses[key], {"linux", "macos", "windows"})

    def test_real_repository_passes(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        self.assertEqual(plan.guard(packages, root), [])

    def test_real_matrix_is_unique_and_covers_every_crate(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        jobs = plan.matrix(packages, root)
        names = [job["name"] for job in jobs]
        self.assertEqual(len(names), len(set(names)))
        runs = [(job["package"], name, job["os"]) for job in jobs for name in job["sets"]]
        self.assertEqual(len(runs), len(set(runs)))
        self.assertEqual({p["name"] for p in packages}, {job["package"] for job in jobs if "generic" in job["sets"]})
        self.assertEqual([job["name"] for job in jobs if job["services"] and job["os"] != "linux"], [])

    def test_real_crates_with_features_check_them_in_pr_ci_and_test_them_in_full_validation(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        with_features = {p["name"] for p in packages if plan.feature_configs(p, False)}
        self.assertIn("aster_forge_auth", with_features)  # Full Validation no longer excludes it (#195)
        for full, name, other in ((False, plan.FEATURE_BUILDS, plan.FEATURE_TESTS), (True, plan.FEATURE_TESTS, plan.FEATURE_BUILDS)):
            jobs = plan.matrix(packages, root, full)
            self.assertEqual({job["package"] for job in jobs if name in job["sets"]}, with_features)
            self.assertEqual([job["name"] for job in jobs if other in job["sets"]], [])
            self.assertEqual({job["os"] for job in jobs if name in job["sets"]}, {"linux"})

    def test_real_coverage_features_keep_what_coverage_enabled_by_hand(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        features = plan.coverage_features(packages, root)
        # The list rust-full.yml spelled out before the plans computed it (RFC 0002 phase 3); its
        # `aster_forge_crypto/hmac-sha256` had since been renamed `hmac`.
        self.assertLessEqual({
            "aster_forge_metrics/backend-prometheus", "aster_forge_metrics/db", "aster_forge_metrics/otlp",
            "aster_forge_metrics/runtime-health", "aster_forge_metrics/allocator-metrics", "aster_forge_middleware/axum",
            "aster_forge_middleware/metrics", "aster_forge_crypto/password", "aster_forge_crypto/hmac",
            "aster_forge_crypto/secret-envelope", "aster_forge_config/generated-secrets",
        }, set(features))
        self.assertEqual([f for f in features if f.split("/")[1] in plan.SERVICE_FEATURES], [])

    def test_full_validation_reads_the_plans(self):
        workflow = (ROOT / ".github/workflows/rust-full.yml").read_text()
        self.assertNotIn("--exclude", workflow)
        self.assertNotIn("cargo hack", workflow)
        self.assertIn("crate-test-plan.py --list --full", workflow)
        self.assertIn("crate-test-plan.py --coverage-features", workflow)

    def test_real_batched_matrix_runs_every_macos_set_once(self):
        packages, root = plan.workspace(str(ROOT / "Cargo.toml"))
        jobs = plan.matrix(packages, root)
        on_batched_os = [job for job in jobs if job["os"] in plan.BATCHED_OS]
        expected = sorted((job["package"], name) for job in on_batched_os for name in job["sets"])
        batched = plan.batched(jobs)
        mac = [job for job in batched if job["os"] in plan.BATCHED_OS]
        self.assertEqual(len(mac), len({job["toolchain"] for job in on_batched_os}))
        self.assertEqual(sorted((pair["package"], pair["set"]) for job in mac for pair in job["batch"]), expected)
        self.assertEqual(len(batched) - len(mac), len(jobs) - len(on_batched_os))


if __name__ == "__main__":
    unittest.main()
