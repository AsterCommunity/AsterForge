"""Regression tests for CI selection; no Rust compilation or dependency resolution."""

import importlib.util
import json
import subprocess
import tempfile
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("changed_crates", Path(__file__).with_name("changed-crates.py"))
ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci)


def package(name, dependencies=()):
    return {
        "id": name,
        "name": name,
        "manifest_path": str(ci.ROOT / "crates" / name / "Cargo.toml"),
        "dependencies": [
            {"name": dependency, "optional": True, "kind": "dev", "target": "cfg(windows)"}
            for dependency in dependencies
        ],
    }


class TestSelection:
    def setup_method(self):
        self.packages = [
            package("foundation"),
            package("consumer", ["foundation"]),
            package("indirect", ["consumer"]),
            package("unrelated"),
        ]
        self.metadata = {
            "packages": self.packages,
            "workspace_members": [item["id"] for item in self.packages],
        }

    def test_optional_target_dev_dependencies_are_transitive(self):
        assert ci.affected_packages(["crates/foundation/src/lib.rs"], self.metadata) == {
            "foundation",
            "consumer",
            "indirect",
        }

    def test_dependency_cycles_terminate(self):
        self.packages[0]["dependencies"] = [{"name": "indirect"}]
        assert ci.affected_packages(["crates/foundation/src/lib.rs"], self.metadata) == {
            "foundation",
            "consumer",
            "indirect",
        }

    def test_shared_inputs_select_all_crates(self, subtests):
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "scripts/ci/changed-crates.py",
            "scripts/fixtures/consumer.rs",
            "scripts/check-lint-attributes.pl",
            "pyproject.toml",
            "uv.lock",
            ".github/workflows/rust-crate-tests.yml",
            ".github/actions/sync-forge-dependencies/action.yml",
            "tools/forge-release/src/lockfile.rs",
        ]:
            with subtests.test(path=path):
                assert ci.affected_packages([path], self.metadata) == set(self.metadata["workspace_members"])

    def test_documentation_workflow_does_not_select_crates(self):
        assert ci.affected_packages([".github/workflows/docs-deploy.yml"], self.metadata) == set()

    def test_script_changes_select_their_contract(self, subtests):
        names = set().union(*ci.SCRIPT_PACKAGES.values())
        metadata = {
            "packages": [
                {
                    "id": name,
                    "name": name,
                    "manifest_path": str(ci.ROOT / "crates" / name / "Cargo.toml"),
                    "dependencies": [],
                }
                for name in sorted(names)
            ],
            "workspace_members": sorted(names),
        }
        scenarios = {
            "scripts/test-api-response-sdk.sh": {"aster_forge_api"},
            "scripts/fixtures/auth-feature-consumer.rs": {"aster_forge_auth"},
            "scripts/fixtures/crypto-feature-consumer.rs": {"aster_forge_crypto"},
        }
        for path, expected in scenarios.items():
            with subtests.test(path=path):
                assert ci.affected_packages([path], metadata) == expected
        outputs = ci.make_outputs(set(), ["scripts/local-consumer-patch.py"], metadata)
        assert outputs["has_template"] == "true"
        assert ci.affected_packages(["scripts/coverage-summary.mjs"], metadata) == set()

    def test_unknown_script_falls_back_to_all_crates(self):
        assert ci.affected_packages(["scripts/new-check.py"], self.metadata) == set(self.metadata["workspace_members"])

    def test_documentation_does_not_select_rust(self):
        names = ci.affected_packages(["docs/src/content/docs/guide/index.md", "README.md"], self.metadata)
        outputs = ci.make_outputs(names, ["docs/src/content/docs/guide/index.md"], self.metadata)
        assert names == set()
        assert outputs["has_rust"] == "false"
        assert outputs["has_template"] == "false"

    def test_removed_crate_falls_back_to_all(self):
        assert ci.affected_packages(["crates/removed/src/lib.rs"], self.metadata) == set(
            self.metadata["workspace_members"]
        )

    def test_directory_prefix_does_not_match_another_crate(self):
        assert ci.affected_packages(["crates/consumer/src/lib.rs"], self.metadata) == {"consumer", "indirect"}

    def test_outputs_are_the_packages_rust_and_template(self):
        outputs = ci.make_outputs({"aster_forge_panic"}, [], self.metadata)
        assert sorted(outputs) == ["has_rust", "has_template", "packages"]
        assert json.loads(outputs["packages"]) == ["aster_forge_panic"]
        assert outputs["has_template"] == "true"

    def test_release_plan_requires_workspace_validation(self):
        # Every crate, so every platform set (the three-platform filesystem contracts included).
        names = ci.affected_packages(["release-plan.json"], self.metadata)
        assert names == set(self.metadata["workspace_members"])

    def test_every_affected_crate_is_listed_for_the_test_matrix(self):
        outputs = ci.make_outputs({"aster_forge_cloud_files_linux", "aster_forge_utils"}, [], self.metadata)
        assert json.loads(outputs["packages"]) == ["aster_forge_cloud_files_linux", "aster_forge_utils"]
        assert json.loads(ci.make_outputs(set(), [], self.metadata)["packages"]) == []

    def test_plan_scripts_select_their_owning_crates(self):
        self.packages[0]["metadata"] = {
            "aster-forge": {"test": [{"name": "isolation", "script": "scripts/test-shared.sh"}]}
        }
        self.packages[3]["metadata"] = {
            "aster-forge": {"test": [{"name": "isolation", "script": "scripts/test-shared.sh"}, {"name": "x"}]}
        }
        assert ci.affected_packages(["scripts/test-shared.sh"], self.metadata) == {
            "foundation",
            "consumer",
            "indirect",
            "unrelated",
        }
        self.packages[3]["metadata"] = None
        assert ci.affected_packages(["scripts/test-shared.sh"], self.metadata) == {"foundation", "consumer", "indirect"}

    def test_template_only_does_not_select_rust_crates(self):
        outputs = ci.make_outputs(set(), ["templates/aster-service-actix/build.rs"], self.metadata)
        assert outputs["has_template"] == "true"
        assert outputs["has_rust"] == "false"

    def test_transitive_template_dependency_selects_generated_service(self):
        self.packages[0]["name"] = "aster_forge_metrics"
        self.packages[0]["dependencies"] = [{"name": "aster_forge_http"}]
        self.packages[1]["name"] = "aster_forge_http"
        self.packages[1]["dependencies"] = []
        self.packages[2]["name"] = "unrelated"
        self.metadata["workspace_members"] = [item["id"] for item in self.packages]
        outputs = ci.make_outputs({"aster_forge_http"}, [], self.metadata)
        assert outputs["has_template"] == "true"

    def test_template_dependencies_come_from_the_rendered_template_manifest(self):
        self.packages[0]["name"] = "aster_forge_panic"
        outputs = ci.make_outputs({"aster_forge_panic"}, [], self.metadata)
        assert outputs["packages"] == '["aster_forge_panic"]'
        assert outputs["has_rust"] == "true"
        assert outputs["has_template"] == "true"
        assert ci.make_outputs({"unrelated"}, [], self.metadata)["has_template"] == "false"

    def test_initial_push_selects_everything(self):
        assert ci.changed_paths("0" * 40, "HEAD") == ["Cargo.lock"]


class TestRepositoryScript:
    def test_plan_scripts_select_the_crates_that_name_them(self, subtests):
        metadata = json.loads(
            subprocess.run(
                ["cargo", "metadata", "--format-version", "1", "--no-deps"],
                cwd=ci.ROOT,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
        )
        owners = ci.script_packages(metadata)
        assert owners["scripts/test-auth-features.sh"] == {"aster_forge_auth"}
        assert owners["scripts/test-http-crypto-features.py"] == {
            "aster_forge_http",
            "aster_forge_crypto",
            "aster_forge_external_auth",
            "aster_forge_captcha",
            "aster_forge_metrics",
            "aster_forge_db",
            "aster_forge_mail",
            "aster_forge_redis",
            "aster_forge_tls",
        }
        assert owners["scripts/test-cloud-files-miri.sh"] == {
            "aster_forge_cloud_files_core",
            "aster_forge_cloud_files_linux",
            "aster_forge_cloud_files_macos_bridge",
            "aster_forge_cloud_files_windows",
        }
        for path in owners:
            with subtests.test(path=path):
                assert (ci.ROOT / path).is_file()


class TestGitDiff:
    def test_rename_checks_both_owners(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args):
                return subprocess.run(
                    ["git", *args], cwd=root, check=True, capture_output=True, text=True
                ).stdout.strip()

            git("init")
            git("config", "user.name", "CI selector test")
            git("config", "user.email", "ci@example.invalid")
            (root / "old").write_text("shared fixture\n")
            git("add", "old")
            git("-c", "commit.gpgsign=false", "commit", "-m", "before")
            base = git("rev-parse", "HEAD")
            (root / "old").rename(root / "new")
            git("add", "-A")
            git("-c", "commit.gpgsign=false", "commit", "-m", "after")
            with patch.object(ci, "ROOT", root):
                assert set(ci.changed_paths(base, "HEAD")) == {"old", "new"}
