"""Tests for check-db-container-coverage.py.

Most tests build a throwaway Cargo workspace and workflow set and run the real check on it, so
target discovery goes through `cargo metadata --no-deps` (no dependency resolution, no build).
"""

import importlib.util
import io
from pathlib import Path
import shutil
import sys
import tempfile
import textwrap
import unittest


HERE = Path(__file__).resolve().parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


coverage = load("check_db_container_coverage", "check-db-container-coverage.py")
gate = load("check_results_for_coverage", "check-results.py")

try:
    import yaml
except ImportError:  # PyYAML is optional; the parity test is skipped without it.
    yaml = None


RUST_YML = """\
name: Rust CI
on:
  pull_request:
    branches: [master]
jobs:
  changes:
    runs-on: ubuntu-latest
    outputs:
      has_db_containers: ${{ steps.classify.outputs.has_db_containers }}
    steps:
      - id: classify
        run: echo has_db_containers=true >> "$GITHUB_OUTPUT"
  db-container-tests:
    needs: changes
    if: needs.changes.outputs.has_db_containers == 'true'
    uses: ./.github/workflows/rust-db-containers.yml
  ci-gate:
    if: always()
    needs:
      - changes
      - db-container-tests
    runs-on: ubuntu-latest
    steps:
      - run: python3 scripts/ci/check-results.py
"""


def containers_workflow(*runs: str, job_extra: str = "") -> str:
    steps = "".join(f"      - run: {run}\n" for run in runs)
    return (
        "name: Rust Database Container Tests\n"
        "on:\n  workflow_call:\n"
        "jobs:\n  db:\n    runs-on: ubuntu-latest\n"
        f"{job_extra}"
        "    steps:\n      - uses: actions/checkout@v6\n"
        f"{steps}"
    )


class Fixture:
    """A temporary repository: a `crates/*` workspace plus `.github/workflows`."""

    def __init__(self, test: unittest.TestCase):
        directory = tempfile.TemporaryDirectory()
        test.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.write("Cargo.toml", '[workspace]\nmembers = ["crates/*"]\nresolver = "2"\n')
        self.write(".github/workflows/rust.yml", RUST_YML)

    def write(self, path: str, text: str) -> Path:
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)
        return target

    def crate(self, name, *, directory=None, features=None, tests=None, targets="", lib="pub fn f() {}\n"):
        directory = directory or name
        features = {"database-container-tests": []} if features is None else features
        lines = [f"[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n", "[features]\n"]
        lines += [f"{feature} = {list(entries)!r}\n".replace("'", '"') for feature, entries in features.items()]
        self.write(f"crates/{directory}/Cargo.toml", "".join(lines) + targets)
        if lib is not None:
            self.write(f"crates/{directory}/src/lib.rs", lib)
        for path, source in (tests or {}).items():
            self.write(f"crates/{directory}/tests/{path}", source)

    def container_crate(self, name="store", test="pg", *, required=("database-container-tests",), features=None, **extra):
        required_list = ", ".join(f'"{feature}"' for feature in required)
        self.crate(
            name,
            features=features,
            tests={f"{test}.rs": "#[test]\nfn runs() {}\n", **extra.pop("tests", {})},
            targets=f'\n[[test]]\nname = "{test}"\npath = "tests/{test}.rs"\nrequired-features = [{required_list}]\n',
            **extra,
        )

    def steps(self, *runs: str, job_extra: str = ""):
        self.write(".github/workflows/rust-db-containers.yml", containers_workflow(*runs, job_extra=job_extra))

    def check(self):
        out, err = io.StringIO(), io.StringIO()
        status = coverage.check(self.root, out, err)
        return status, out.getvalue(), err.getvalue()


class TargetDiscoveryTests(unittest.TestCase):
    def setUp(self):
        self.repo = Fixture(self)

    def test_covered_target_passes_and_reports_the_covering_step(self):
        self.repo.container_crate()
        self.repo.steps("cargo test --locked -p store --features database-container-tests --test pg")
        status, out, err = self.repo.check()
        self.assertEqual((status, err), (0, ""))
        self.assertIn("store test `pg` [database-container-tests] <- .github/workflows/rust-db-containers.yml:9", out)

    def test_uncovered_target_fails_with_a_suggested_command(self):
        self.repo.container_crate()
        self.repo.steps("cargo test --locked -p store")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store test `pg` needs `database-container-tests`", err)
        self.assertIn("cargo test --locked -p store --features database-container-tests --test pg", err)

    def test_every_uncovered_target_is_reported(self):
        self.repo.crate("store", tests={"pg.rs": "", "mysql.rs": ""}, targets=(
            '[[test]]\nname = "pg"\npath = "tests/pg.rs"\nrequired-features = ["database-container-tests"]\n'
            '[[test]]\nname = "mysql"\npath = "tests/mysql.rs"\nrequired-features = ["database-container-tests"]\n'
        ))
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        status, out, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store test `pg`", out)
        self.assertIn("store test `mysql` needs", err)
        self.assertNotIn("`pg` needs", err)

    def test_target_with_several_required_features(self):
        features = {
            "default": [],
            "database-container-tests": [],
            "extra": [],
            "umbrella": ["extra"],
        }
        scenarios = {
            "--features database-container-tests": 1,
            "--features database-container-tests,extra": 0,
            "--features 'database-container-tests extra'": 0,
            "--features database-container-tests --features extra": 0,
            "--all-features": 0,
            "--features database-container-tests,umbrella": 0,
            "--features store/database-container-tests,store/extra": 0,
            "--features database-container-tests,other/extra": 1,
            "--features extra": 1,
        }
        self.repo.container_crate(required=("database-container-tests", "extra"), features=features)
        for flags, expected in scenarios.items():
            with self.subTest(flags=flags):
                self.repo.steps(f"cargo test -p store {flags} --test pg")
                status, _, err = self.repo.check()
                self.assertEqual(status, expected, err)
        _, _, err = self.repo.check()
        self.assertIn("needs `database-container-tests,extra`", err)

    def test_default_features_count_unless_disabled(self):
        features = {"default": ["extra"], "database-container-tests": [], "extra": []}
        self.repo.container_crate(required=("database-container-tests", "extra"), features=features)
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        self.assertEqual(self.repo.check()[0], 0)
        self.repo.steps("cargo test -p store --no-default-features --features database-container-tests --test pg")
        self.assertEqual(self.repo.check()[0], 1)

    def test_targets_without_the_feature_are_ignored(self):
        self.repo.container_crate()
        self.repo.crate(
            "plain",
            features={"other": []},
            tests={
                "unit.rs": "#[test]\nfn runs() {}\n",
                "gated.rs": '#[cfg(feature = "other")]\n#[test]\nfn runs() {}\n',
                "mentions.rs": (
                    "// cfg(feature = \"database-container-tests\") in a comment\n"
                    "/* #[cfg(feature = \"database-container-tests\")] */\n"
                    'const FLAG: &str = "database-container-tests";\n'
                ),
                "other.rs": "",
            },
            targets='[[test]]\nname = "other"\npath = "tests/other.rs"\nrequired-features = ["other"]\n',
        )
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        status, out, err = self.repo.check()
        self.assertEqual((status, err), (0, ""))
        self.assertIn("targets: 1", out)
        self.assertNotIn("plain", out)

    def test_cfg_gated_tests_in_an_ordinary_target_are_found(self):
        self.repo.crate(
            "audit",
            features={"database-container-tests": ["writer"], "writer": []},
            tests={
                "writer.rs": (
                    '#![cfg(feature = "writer")]\n'
                    "#[test]\nfn sqlite() {}\n"
                    '#[cfg(feature = "database-container-tests")]\n#[test]\nfn postgres() {}\n'
                )
            },
        )
        self.repo.steps("cargo test -p audit --features writer --test writer")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("audit test `writer` needs `database-container-tests,writer`", err)
        self.repo.steps("cargo test -p audit --features database-container-tests --test writer")
        self.assertEqual(self.repo.check()[0], 0)

    def test_crate_level_cfg_features_are_required(self):
        self.repo.crate(
            "config",
            features={"database-container-tests": [], "system-config": [], "metrics": []},
            tests={
                "write.rs": (
                    '#![cfg(all(feature = "system-config", unix, feature = "metrics"))]\n'
                    '#[cfg(feature = "database-container-tests")]\n#[test]\nfn mysql() {}\n'
                )
            },
        )
        self.repo.steps("cargo test -p config --features database-container-tests,system-config --test write")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("needs `database-container-tests,metrics,system-config`", err)

    def test_gates_in_module_files_and_libraries_are_found(self):
        self.repo.crate(
            "store",
            lib="mod backends;\n",
            tests={
                "suite/main.rs": "mod mysql;\n",
                "suite/mysql.rs": '#[cfg(feature = "database-container-tests")]\n#[test]\nfn runs() {}\n',
            },
        )
        self.repo.write(
            "crates/store/src/backends.rs",
            '#[cfg(all(test, feature = "database-container-tests"))]\nmod tests {}\n',
        )
        self.repo.steps("cargo test -p store --features database-container-tests --test suite")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store lib `store` needs", err)
        self.assertIn("cargo test --locked -p store --features database-container-tests --lib", err)
        self.repo.steps("cargo test -p store --features database-container-tests --tests")
        self.assertEqual(self.repo.check()[0], 0)

    def test_features_of_the_gating_cfgs_are_required(self):
        self.repo.crate(
            "store",
            features={"database-container-tests": [], "mysql": [], "pg": [], "inline": []},
            tests={
                "item.rs": '#[cfg(all(feature = "database-container-tests", feature = "mysql", unix))]\nfn f() {}\n',
                "attr.rs": '#[cfg_attr(not(feature = "database-container-tests"), ignore)]\n#[test]\nfn f() {}\n',
                "suite/main.rs": '#[cfg(feature = "pg")]\nmod pg;\n#[cfg(feature = "inline")]\nmod helpers {}\n',
                "suite/pg.rs": '#[cfg(feature = "database-container-tests")]\nmod inner {}\n',
            },
        )
        self.repo.steps("cargo test -p store --features database-container-tests --tests")
        status, _, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("store test `attr`: cannot decide the features of `cfg(not(feature", err)
        self.repo.write("crates/store/tests/attr.rs", '#[cfg_attr(feature = "database-container-tests", allow(dead_code))]\nfn f() {}\n')
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store test `item` needs `database-container-tests,mysql`", err)
        self.assertIn("store test `suite` needs `database-container-tests,pg`", err)
        self.assertNotIn("store test `attr` needs", err)
        self.repo.steps("cargo test -p store --features database-container-tests,mysql,pg --tests")
        self.assertEqual(self.repo.check()[0], 0)
        # A sibling cfg-gated inline module is not required; one around the gate is.
        self.repo.write("crates/store/tests/suite/main.rs", '#[cfg(feature = "inline")]\nmod helpers {}\n'
                        '#[cfg(feature = "database-container-tests")]\nfn f() {}\n')
        self.assertEqual(self.repo.check()[0], 0)
        self.repo.write("crates/store/tests/suite/main.rs", '#[cfg(feature = "inline")]\nmod helpers {\n'
                        '    const BRACE: char = \'}\';\n    const TEXT: &str = "}}";\n'
                        '    #[cfg(feature = "database-container-tests")]\n    fn f() {}\n}\n')
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store test `suite` needs `database-container-tests,inline`", err)

    def test_file_modules_inside_inline_modules_are_followed(self):
        self.repo.crate("store", features={"database-container-tests": [], "outer": []}, tests={
            "suite.rs": '#[cfg(feature = "outer")]\nmod db {\n    mod pg;\n}\n',
            "db/pg.rs": '#[cfg(feature = "database-container-tests")]\nfn f() {}\n',
        })
        self.repo.steps("cargo test -p store --features database-container-tests --test suite")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store test `suite` needs `database-container-tests,outer`", err)
        (self.repo.root / "crates/store/tests/db/pg.rs").unlink()
        status, _, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("cannot find the file of `mod pg;`", err)

    def test_ignored_and_platform_gates(self):
        cases = {
            '#[cfg_attr(feature = "database-container-tests", ignore)]\n#[test]\nfn f() {}\n': (2, "is also ignored"),
            '#[cfg(feature = "database-container-tests")]\n#[cfg_attr(unix, ignore)]\n#[test]\nfn f() {}\n': (2, "is also ignored"),
            '#[ignore = "slow"]\n#[cfg(feature = "database-container-tests")]\n#[test]\nfn f() {}\n': (2, "is also ignored"),
            '#[cfg(all(feature = "database-container-tests", debug_assertions))]\nfn f() {}\n': (2, "cannot decide `cfg(debug_assertions)"),
            '#[cfg(all(feature = "database-container-tests", windows))]\nfn f() {}\n': (2, "never true on the Linux CI runner"),
            '#[cfg(all(feature = "database-container-tests", target_os = "macos"))]\nfn f() {}\n': (2, "never true"),
            '#[cfg(all(feature = "database-container-tests", sanitize = "address"))]\nfn f() {}\n': (2, "cannot decide `cfg(sanitize"),
            '#[cfg(all(feature = "database-container-tests", not(windows), any(unix, target_os = "linux")))]\nfn f() {}\n': (0, ""),
        }
        for source, (expected, message) in cases.items():
            with self.subTest(source=source):
                self.repo.crate("store", tests={"pg.rs": source})
                self.repo.steps("cargo test -p store --features database-container-tests --test pg")
                status, _, err = self.repo.check()
                self.assertEqual(status, expected, err)
                self.assertIn(message, err)

    def test_every_cfg_on_the_gated_item_and_each_module_instance_counts(self):
        self.repo.crate("store", features={"database-container-tests": [], "mysql": [], "pg": []}, tests={
            "item.rs": '#[cfg(feature = "database-container-tests")]\n#[cfg(feature = "mysql")]\n#[test]\nfn f() {}\n',
            "twice.rs": '#[cfg(feature = "pg")]\n#[path = "shared/body.rs"]\nmod gated;\n#[path = "shared/body.rs"]\nmod plain;\n',
            "shared/body.rs": '#[cfg(feature = "database-container-tests")]\nfn f() {}\n',
        })
        self.repo.steps("cargo test -p store --features database-container-tests --tests")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("store test `item` needs `database-container-tests,mysql`", err)
        self.assertIn("store test `twice` needs `database-container-tests,pg`", err)

    def test_rust_literals_are_not_syntax(self):
        self.repo.container_crate()
        self.repo.crate("plain", features={}, tests={"text.rs": (
            'const A: &str = r#"mod sample;"#;\n'
            'const B: &str = "#[cfg(feature = \\"database-container-tests\\")] mod other;";\n'
            "const C: char = '{';\n"
        )})
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        status, out, err = self.repo.check()
        self.assertEqual((status, err), (0, ""))
        self.assertNotIn("plain", out)

    def test_undecidable_gate_is_an_error(self):
        self.repo.crate("store", features={"database-container-tests": [], "a": []}, tests={
            "pg.rs": '#[cfg(any(feature = "database-container-tests", feature = "a"))]\nfn f() {}\n',
        })
        self.repo.steps("cargo test -p store --all-features --test pg")
        status, _, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("cannot decide the features of `cfg(any(", err)

    def test_binary_targets_are_selected_like_cargo(self):
        self.repo.crate("tool", lib=None, tests={})
        self.repo.write("crates/tool/src/main.rs", '#[cfg(feature = "database-container-tests")]\nfn f() {}\nfn main() {}\n')
        self.repo.write("crates/tool/tests/it.rs", "")
        base = "cargo test -p tool --features database-container-tests"
        for flags, expected in {"": 0, "--bins": 0, "--bin tool": 0, "--bin 't*'": 0, "--tests": 0,
                                "--all-targets": 0, "--test it": 1, "--lib": 1, "--bin other": 1}.items():
            with self.subTest(flags=flags):
                self.repo.steps(f"{base} {flags}")
                status, _, err = self.repo.check()
                self.assertEqual(status, expected, err)
        self.assertIn("cargo test --locked -p tool --features database-container-tests --bin tool", err)

    def test_examples_and_benches_with_container_tests_are_an_error(self):
        self.repo.container_crate()
        self.repo.write("crates/store/examples/demo.rs", '#[cfg(feature = "database-container-tests")]\nfn f() {}\nfn main() {}\n')
        self.repo.steps("cargo test -p store --all-features --all-targets")
        status, _, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("store example `demo` needs `database-container-tests`, but only library", err)

    def test_targets_with_test_disabled_need_an_explicit_selection(self):
        self.repo.crate(
            "store",
            lib='#[cfg(all(test, feature = "database-container-tests"))]\nmod tests {}\n',
            tests={"pg.rs": '#[cfg(feature = "database-container-tests")]\nfn f() {}\n'},
            targets='[lib]\ntest = false\n\n[[test]]\nname = "pg"\npath = "tests/pg.rs"\ntest = false\n',
        )
        base = "cargo test -p store --features database-container-tests"
        for flags, expected in {"": 1, "--tests": 1, "--lib --test pg": 0, "--all-targets": 1,
                                "--all-targets --test pg": 0}.items():
            with self.subTest(flags=flags):
                self.repo.steps(f"{base} {flags}")
                self.assertEqual(self.repo.check()[0], expected)

    def test_new_workspace_member_must_be_covered(self):
        self.repo.container_crate()
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        self.assertEqual(self.repo.check()[0], 0)
        self.repo.container_crate("audit", "writer")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("audit test `writer` needs", err)
        self.repo.steps(
            "cargo test -p store --features database-container-tests --test pg",
            "cargo test -p audit --features database-container-tests --test writer",
        )
        self.assertEqual(self.repo.check()[0], 0)

    def test_renamed_member_or_target_must_be_covered_again(self):
        self.repo.container_crate()
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        self.assertEqual(self.repo.check()[0], 0)
        shutil.rmtree(self.repo.root / "crates/store")
        self.repo.container_crate("stores", directory="store")
        status, _, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("stores test `pg` needs", err)
        (self.repo.root / "crates/store/tests/pg.rs").unlink()
        self.repo.container_crate("stores", "postgres", directory="store")
        self.repo.steps("cargo test -p stores --features database-container-tests --test pg")
        status, out, err = self.repo.check()
        self.assertEqual(status, 1)
        self.assertIn("targets: 1", out)
        self.assertIn("stores test `postgres` needs", err)
        self.assertNotIn("`pg`", out + err)

    def test_malformed_manifest_is_a_clear_error(self):
        self.repo.container_crate()
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")
        self.repo.write("crates/store/Cargo.toml", "[package\nname = \"store\"\n")
        status, out, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("cargo metadata failed", err)
        self.assertIn("crates/store/Cargo.toml", err)
        self.assertEqual(out, "")

    def test_feature_gate_the_package_does_not_declare_is_an_error(self):
        self.repo.crate("store", features={}, tests={
            "pg.rs": '#[cfg(feature = "database-container-tests")]\n#[test]\nfn runs() {}\n',
        })
        self.repo.steps("cargo test -p store --test pg")
        status, _, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("store test `pg` is gated on `database-container-tests`, which store does not declare", err)

    def test_declared_feature_without_targets_is_an_error(self):
        self.repo.crate("store", tests={"unit.rs": "#[test]\nfn runs() {}\n"})
        self.repo.steps("cargo test -p store")
        status, _, err = self.repo.check()
        self.assertEqual(status, 2)
        self.assertIn("store declares `database-container-tests` but no test target uses it", err)

    def test_unsupported_crate_level_cfg_is_an_error(self):
        for expression in ['any(feature = "a", feature = "b")', 'not(feature = "a")']:
            with self.subTest(expression=expression):
                self.repo.crate("store", features={"database-container-tests": [], "a": [], "b": []}, tests={
                    "pg.rs": f'#![cfg({expression})]\n#[cfg(feature = "database-container-tests")]\nfn f() {{}}\n',
                })
                self.repo.steps("cargo test -p store --all-features --test pg")
                status, _, err = self.repo.check()
                self.assertEqual(status, 2)
                self.assertIn("(crate-level cfg): cannot decide the features", err)

    def test_workspace_without_container_targets_passes(self):
        self.repo.crate("plain", features={})
        self.repo.steps("cargo test -p plain")
        status, out, _ = self.repo.check()
        self.assertEqual(status, 0)
        self.assertIn("targets: 0", out)


class WorkflowCoverageTests(unittest.TestCase):
    def setUp(self):
        self.repo = Fixture(self)
        self.repo.container_crate()
        self.base = "cargo test --locked -p store --features database-container-tests"

    def assert_status(self, expected, *runs, job_extra=""):
        self.repo.steps(*runs, job_extra=job_extra)
        status, out, err = self.repo.check()
        self.assertEqual(status, expected, out + err)
        return err

    def test_commands_that_cover_the_target(self):
        base = self.base
        for run in [
            f"{base} --test pg",
            f"{base} --tests",
            f"{base} --all-targets",
            base,
            f"{base} --test 'p*'",
            f"{base} --test=pg",
            "cargo +stable test --workspace --features database-container-tests",
            "cargo test --package=store --features=database-container-tests",
            "cargo test -pstore -F database-container-tests",
            "cargo test -p store -Fdatabase-container-tests -j 4 --no-fail-fast",
            f"{base} -- --test-threads 4 --nocapture",
            f"{base} -- --test-threads=4 --include-ignored --show-output",
            f"RUST_LOG=debug CI=1 {base}",
            f"{base} > log 2>&1",
            f"{base} 2> errors.log --test pg",
            f"{base}; echo done",
            "|\n          echo start\n          export X=1\n          set -euo pipefail\n          " + base,
            f"{base} --test pg # a trailing comment",
        ]:
            with self.subTest(run=run):
                self.assert_status(0, run)

    def test_commands_that_do_not_cover_the_target(self):
        base = self.base
        for run in [
            "cargo test --locked -p store --test pg",
            f"{base} --no-run",
            f"{base} pg_only",
            f"{base} -- runs",
            f"{base} -- --skip runs",
            f"{base} -- --ignored",
            f"{base} -- --exact runs",
            f"{base} -- --list",
            f"{base} --lib",
            f"{base} --doc",
            f"{base} --test other",
            f"{base} --bin tool",
            "cargo test --locked -p \"$PACKAGE\" --features database-container-tests",
            "cargo test --locked -p ${{ inputs.package }} --features database-container-tests",
            "cargo test --workspace --exclude store --features database-container-tests",
            "cargo test --features database-container-tests",
            f"{base} --manifest-path crates/store/Cargo.toml",
            "cargo build -p store --features database-container-tests",
            f"echo {base}",
            f"cd crates/store && {base}",
            f"{base} | tee log",
            f"{base} || true",
            f"{base} && echo passed",
            f"echo start && {base}",
            f"false && {base}; echo done",
            f"set +e; {base}; echo done",
            "|\n          set +o errexit\n          " + base,
            "|\n          cat > run.sh <<'EOF'\n          " + base + "\n          EOF",
            "|\n          false &&\n            " + base + "\n          echo done",
            "|\n          " + base + " |\n            tee log",
            "cargo test --workspace --exclude 'st*' --features database-container-tests",
            f"false || {base}",
            f"exit 0; {base}",
            "|\n          exit 0\n          " + base,
            "|\n          if [ -n \"$CI\" ]; then\n            " + base + "\n          fi",
            "|\n          for i in 1; do\n            " + base + "\n          done",
            "|\n          run() {\n            " + base + "\n          }",
            "|\n          echo 'unterminated\n          " + base,
            f"{base} & wait",
            "cargo test --workspace --exclude \"$SKIP\" --features database-container-tests",
        ]:
            with self.subTest(run=run):
                self.assert_status(1, run)

    def test_multi_line_scripts(self):
        literal = "|\n" + textwrap.indent(
            f"cargo test --locked \\\n  -p store \\\n  --features database-container-tests\n# {self.base}\n",
            " " * 10,
        )
        self.assert_status(0, literal)
        folded = ">-\n" + textwrap.indent(
            f"{self.base}\n--test pg\n", " " * 10
        )
        self.assert_status(0, folded)
        commented = "|\n" + textwrap.indent(f"# {self.base}\necho skipped\n", " " * 10)
        self.assert_status(1, commented)
        moved = "|\n" + textwrap.indent(f"cd generated\n{self.base}\n", " " * 10)
        self.assert_status(1, moved)

    def test_steps_and_jobs_that_cannot_be_proven_to_run(self):
        self.repo.write(".github/workflows/rust-db-containers.yml", containers_workflow().replace(
            "      - uses: actions/checkout@v6\n",
            "      - uses: actions/checkout@v6\n"
            f"      - if: github.event_name == 'push'\n        run: {self.base}\n"
            f"      - continue-on-error: true\n        run: {self.base}\n"
            f"      - working-directory: generated\n        run: {self.base}\n",
        ))
        self.assertEqual(self.repo.check()[0], 1)
        for extra in [
            "    if: github.event_name == 'push'\n",
            "    continue-on-error: true\n",
            "    defaults:\n      run:\n        working-directory: generated\n",
        ]:
            with self.subTest(job=extra):
                self.assert_status(1, self.base, job_extra=extra)
        self.assert_status(0, self.base, job_extra="    defaults:\n      run:\n        working-directory: .\n")

    def test_only_workflows_the_gate_depends_on_count(self):
        self.repo.steps("echo nothing")
        self.repo.write(".github/workflows/rust-full.yml", containers_workflow(self.base))
        self.assertEqual(self.repo.check()[0], 1)
        self.repo.write(".github/workflows/rust.yml", RUST_YML.replace(
            "      - db-container-tests\n", ""
        ))
        self.repo.steps(self.base)
        self.assertEqual(self.repo.check()[0], 1)

    def test_nested_reusable_workflows_and_gated_job_conditions_count(self):
        self.repo.steps("echo nothing")
        self.repo.write(".github/workflows/rust-db-containers.yml", (
            "name: Outer\non:\n  workflow_call:\njobs:\n  inner:\n"
            "    uses: ./.github/workflows/inner.yml\n"
        ))
        self.repo.write(".github/workflows/inner.yml", containers_workflow(f"{self.base} --test pg"))
        status, out, _ = self.repo.check()
        self.assertEqual(status, 0)
        self.assertIn(".github/workflows/inner.yml:", out)
        self.repo.write(".github/workflows/rust.yml", RUST_YML.replace(
            "    uses: ./.github/workflows/rust-db-containers.yml\n",
            "    uses: AsterCommunity/elsewhere/.github/workflows/x.yml@0123456789abcdef0123456789abcdef01234567\n",
        ))
        self.assertEqual(self.repo.check()[0], 1)

    def test_only_shells_that_stop_on_failure_count(self):
        for extra, expected in {
            "        shell: bash\n": 0,
            "        shell: bash {0}\n": 1,
            "        shell: sh\n": 1,
            "        shell: pwsh\n": 1,
        }.items():
            with self.subTest(shell=extra):
                self.repo.write(".github/workflows/rust-db-containers.yml", containers_workflow(self.base) + extra)
                self.assertEqual(self.repo.check()[0], expected)
        self.assert_status(1, self.base, job_extra="    defaults:\n      run:\n        shell: sh\n")

    def test_conditional_top_level_jobs_count_only_with_the_container_selection(self):
        self.repo.steps(self.base)
        for condition, expected in {
            "needs.changes.outputs.has_template == 'true'": 1,
            "always()": 1,
            "${{ needs.changes.outputs.has_db_containers == 'true' }}": 0,
            "needs.changes.outputs.has_db_containers  ==  'true'": 0,
        }.items():
            with self.subTest(condition=condition):
                self.repo.write(".github/workflows/rust.yml", RUST_YML.replace(
                    "    if: needs.changes.outputs.has_db_containers == 'true'\n", f"    if: {condition}\n"
                ))
                self.assertEqual(self.repo.check()[0], expected)

    def test_the_selection_must_be_visible_to_the_job(self):
        self.repo.steps(self.base)
        no_output = RUST_YML.replace(
            "    outputs:\n      has_db_containers: ${{ steps.classify.outputs.has_db_containers }}\n", ""
        )
        no_needs = RUST_YML.replace(
            "  db-container-tests:\n    needs: changes\n", "  db-container-tests:\n    needs: []\n"
        )
        for text in [no_output, no_needs]:
            with self.subTest(text=text):
                self.repo.write(".github/workflows/rust.yml", text)
                self.assertEqual(self.repo.check()[0], 1)

    def test_jobs_the_gate_waits_for_transitively_count(self):
        self.repo.steps(self.base)
        self.repo.write(".github/workflows/rust.yml", RUST_YML.replace(
            "  ci-gate:\n", "  summary:\n    needs: [changes, db-container-tests]\n    runs-on: ubuntu-latest\n"
            "    steps:\n      - run: echo summary\n  ci-gate:\n"
        ).replace("      - changes\n      - db-container-tests\n", "      - summary\n"))
        self.assertEqual(self.repo.check()[0], 0)

    def test_jobs_needing_a_conditional_job_do_not_count(self):
        self.repo.write(".github/workflows/rust-db-containers.yml", containers_workflow(self.base, job_extra="    needs: setup\n").replace(
            "jobs:\n", "jobs:\n  setup:\n    if: github.event_name == 'push'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n"
        ))
        self.assertEqual(self.repo.check()[0], 1)
        self.repo.write(".github/workflows/rust-db-containers.yml", containers_workflow(self.base, job_extra="    needs: [setup]\n").replace(
            "jobs:\n", "jobs:\n  setup:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n"
        ))
        self.assertEqual(self.repo.check()[0], 0)
        self.repo.write(".github/workflows/rust.yml", RUST_YML.replace(
            "  changes:\n", "  changes:\n    if: github.event_name == 'push'\n"
        ))
        self.assertEqual(self.repo.check()[0], 1)

    def test_steps_directly_in_a_gated_job_count(self):
        self.repo.write(".github/workflows/rust.yml", RUST_YML.replace(
            "      - id: classify\n", f"      - run: {self.base}\n      - id: classify\n"
        ))
        self.repo.steps("echo nothing")
        self.assertEqual(self.repo.check()[0], 0)


class MalformedWorkflowTests(unittest.TestCase):
    def setUp(self):
        self.repo = Fixture(self)
        self.repo.container_crate()
        self.repo.steps("cargo test -p store --features database-container-tests --test pg")

    def assert_error(self, message, path=".github/workflows/rust-db-containers.yml", text=None):
        if text is not None:
            self.repo.write(path, text)
        status, out, err = self.repo.check()
        self.assertEqual(status, 2, out + err)
        self.assertIn(message, err)
        self.assertTrue(err.startswith("::error::"), err)

    def test_invalid_yaml(self):
        valid = containers_workflow("cargo test -p store --features database-container-tests --test pg")
        cases = {
            "tab indentation": valid.replace("    runs-on", "\truns-on"),
            "unexpected indentation": valid.replace("    runs-on", "      runs-on"),
            "expected `key: value`": valid.replace("    runs-on: ubuntu-latest", "    runs-on ubuntu-latest"),
            "duplicate key 'runs-on'": valid.replace("    steps:", "    runs-on: other\n    steps:"),
            "anchors, aliases and tags": valid.replace("ubuntu-latest", "&os ubuntu-latest"),
            "flow mappings": valid.replace("ubuntu-latest", "{os: linux}"),
            "multi-line or unterminated quoted": valid.replace("ubuntu-latest", "'ubuntu-latest"),
            "plain scalar contains ': '": valid.replace("ubuntu-latest", "ubuntu: latest"),
            "document markers": "---\n" + valid,
            "sequence item where a mapping key was expected": valid.replace("    steps:\n", "    steps: []\n    - run: x\n"),
            "workflow has no `jobs` mapping": "name: Empty\non:\n  workflow_call:\n",
            "empty workflow": "# nothing\n",
        }
        for message, text in cases.items():
            with self.subTest(message=message):
                self.assert_error(message, text=text)

    def test_errors_name_the_file_and_line(self):
        valid = containers_workflow("cargo test -p store --features database-container-tests --test pg")
        self.assert_error(".github/workflows/rust-db-containers.yml:6: ", text=valid.replace("    runs-on", "\truns-on"))

    def test_invalid_shell_or_cargo_commands(self):
        cases = {
            "cannot parse shell command": "cargo test -p 'store --test pg",
            "unrecognized `cargo test` option '--frobnicate'": "cargo test -p store --frobnicate",
            "unrecognized test harness option '--bogus'": "cargo test -p store -- --bogus",
            "`cargo test --features` is missing its value": "cargo test -p store --features",
            "test harness option --test-threads is missing its value": "cargo test -p store -- --test-threads",
        }
        for message, run in cases.items():
            with self.subTest(message=message):
                self.repo.steps(run)
                self.assert_error(message)
                self.assert_error("rust-db-containers.yml:9:")

    def test_broken_gate_structure(self):
        cases = {
            "no `ci-gate` job": RUST_YML.replace("  ci-gate:", "  gate:"),
            "`ci-gate` needs no jobs": RUST_YML.replace("    needs:\n      - changes\n      - db-container-tests\n", ""),
            "depends on unknown job 'missing'": RUST_YML.replace("      - db-container-tests\n", "      - missing\n"),
            "calls missing workflow ./.github/workflows/absent.yml": RUST_YML.replace(
                "rust-db-containers.yml", "absent.yml"
            ),
        }
        for message, text in cases.items():
            with self.subTest(message=message):
                self.assert_error(message, ".github/workflows/rust.yml", text)

    def test_missing_entry_workflow(self):
        (self.repo.root / ".github/workflows/rust.yml").unlink()
        self.assert_error(".github/workflows/rust.yml: missing")

    def test_reusable_workflow_cycle(self):
        self.assert_error("reusable workflow cycle", text=(
            "name: Loop\non:\n  workflow_call:\njobs:\n  again:\n    uses: ./.github/workflows/rust-db-containers.yml\n"
        ))


class YamlReaderTests(unittest.TestCase):
    def parse(self, text):
        return coverage.parse_yaml(textwrap.dedent(text), "test.yml")

    def test_block_scalars_and_chomping(self):
        document = self.parse("""\
            literal: |
              one \\
                two

            strip: |-
              kept
            keep: |+
              kept

            folded: >-
              a
              b

              c
            empty: |
            after: done
            """)
        self.assertEqual(document["literal"], "one \\\n  two\n")
        self.assertEqual(document["literal"].body_line, 2)
        self.assertEqual(document["strip"], "kept")
        self.assertEqual(document["keep"], "kept\n\n")
        self.assertEqual(document["folded"], "a b\nc")
        self.assertEqual(document["empty"], "")
        self.assertEqual(document["after"], "done")

    def test_collections_scalars_and_comments(self):
        document = self.parse("""\
            # leading comment
            "quoted key": 'it''s' # comment
            list: [a, "b, c", 'd']
            empty: []
            none:
            nested:
            - name: first
              run: echo 1
            -   name: second
            - plain
            -
              deep: true
            long: one
              two
            """)
        self.assertEqual(document["quoted key"], "it's")
        self.assertEqual(document["list"], ["a", "b, c", "d"])
        self.assertEqual(document["empty"], [])
        self.assertIsNone(document["none"])
        self.assertEqual(document["nested"], [
            {"name": "first", "run": "echo 1"}, {"name": "second"}, "plain", {"deep": "true"},
        ])
        self.assertEqual(document["nested"][0]["run"].line, 8)
        self.assertEqual(document["long"], "one two")

    def test_flow_sequences_keep_hashes_and_quotes_inside_items(self):
        document = self.parse("""\
            paths: ["docs #old/**", 'it''s #x', "a\\"b", plain] # comment
            """)
        self.assertEqual(document["paths"], ["docs #old/**", "it's #x", 'a"b', "plain"])
        for text, message in {
            "x: [a, [b]]": "nested flow collections",
            "x: [a, 'b]": "unterminated quoted scalar",
            "x: [a, b": "must close on the same line",
            "x: [a] b": "unexpected text after the flow sequence",
            "x: [a, , b]": "empty items",
        }.items():
            with self.subTest(text=text), self.assertRaisesRegex(coverage.CoverageError, message):
                coverage.parse_yaml(text + "\n", "test.yml")

    @unittest.skipIf(yaml is None, "PyYAML is not installed")
    def test_matches_pyyaml_on_the_repository_workflows(self):
        def normal(node):
            if isinstance(node, dict):
                return {str(key): normal(value) for key, value in node.items()}
            if isinstance(node, list):
                return [normal(value) for value in node]
            if isinstance(node, bool):
                return str(node).lower()
            return None if node is None else str(node)

        for path in sorted((coverage.ROOT / ".github/workflows").glob("*.yml")):
            text = path.read_text()
            try:
                mine = coverage.parse_yaml(text, path.name)
            except coverage.CoverageError:
                # Unsupported syntax is rejected on purpose; the workflows the check reads are
                # proven readable by RepositoryTests.
                continue
            with self.subTest(workflow=path.name):
                reference = yaml.safe_load(text)
                if True in reference:
                    reference["on"] = reference.pop(True)
                self.assertEqual(normal(mine), normal(reference))


class FeatureClosureTests(unittest.TestCase):
    def test_implied_features(self):
        package = {
            "name": "store",
            "features": {
                "default": ["rustls"],
                "rustls": ["dep:rustls", "sea-orm/rustls"],
                "sea-orm": [],
                "all": ["audit", "mail?/tls"],
                "audit": [],
                "mail": [],
            },
        }
        command = coverage.CargoTest("x", features=["all"])
        self.assertEqual(
            coverage.active_features(package, command), {"default", "rustls", "sea-orm", "all", "audit"}
        )
        command = coverage.CargoTest("x", features=["audit"], no_default_features=True)
        self.assertEqual(coverage.active_features(package, command), {"audit"})


class RepositoryTests(unittest.TestCase):
    def test_this_repository_runs_every_container_target(self):
        out, err = io.StringIO(), io.StringIO()
        self.assertEqual(coverage.check(coverage.ROOT, out, err), 0, out.getvalue() + err.getvalue())

    def test_every_gated_job_is_enforced_by_check_results(self):
        # A job the gate needs but check-results.py does not know would be accepted when skipped
        # or failed; the database container job must stay a selected, required suite.
        workflow = coverage.parse_yaml((coverage.ROOT / ".github/workflows/rust.yml").read_text(), "rust.yml")
        jobs = workflow["jobs"]
        needs = set(jobs[coverage.GATE_JOB]["needs"]) - {"changes"}
        self.assertEqual(needs, set(gate.SUITES))
        outputs = jobs["changes"]["outputs"]
        for job, flag in gate.SUITES.items():
            with self.subTest(job=job):
                self.assertIn(flag, outputs)
                self.assertEqual(coverage._condition(jobs[job]["if"]), f"needs.changes.outputs.{flag} == 'true'")
        self.assertEqual(gate.SUITES["db-container-tests"], "has_db_containers")
        self.assertEqual(coverage._condition(jobs["db-container-tests"]["if"]), coverage.SELECTION)


if __name__ == "__main__":
    unittest.main()
