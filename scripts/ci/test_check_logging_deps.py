"""Unit tests for check-logging-deps.py."""

import importlib.util
from pathlib import Path
import unittest

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_logging_deps", HERE / "check-logging-deps.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def dep(name, kind=None, features=(), default=False, rename=None):
    return {
        "name": name,
        "kind": kind,
        "features": list(features),
        "uses_default_features": default,
        "rename": rename,
    }


def pkg(name, deps=(), features=None):
    return {"name": name, "dependencies": list(deps), "features": features or {}}


def errors(*packages, exceptions=None):
    return guard.dependency_errors(list(packages), {} if exceptions is None else exceptions)


class LoggingDependencies(unittest.TestCase):
    def assert_one(self, found, *fragments):
        self.assertEqual(len(found), 1, found)
        for fragment in fragments:
            self.assertIn(fragment, found[0])

    def test_the_facade_may_depend_on_its_bus_and_outputs(self):
        facade = pkg(
            "aster_forge_logging",
            [
                dep("tracing", features=["std"]),
                dep("tracing-subscriber"),
                dep("tracing-appender"),
                dep("tracing-log"),
                dep("log"),
                dep("tracing", kind="dev", features=["log"]),
            ],
        )
        self.assertEqual(errors(facade), [])

    def test_a_crate_using_the_facade_without_outputs_passes(self):
        self.assertEqual(
            errors(
                pkg(
                    "aster_forge_db",
                    [
                        dep("aster_forge_logging"),
                        dep("aster_forge_logging", kind="dev", features=["test-support"]),
                    ],
                )
            ),
            [],
        )

    def test_every_logging_crate_is_refused_in_every_kind(self):
        for target in sorted(guard.LOGGING_CRATES):
            for kind in (None, "build", "dev"):
                with self.subTest(target=target, kind=kind):
                    self.assert_one(
                        errors(pkg("aster_forge_cache", [dep(target, kind=kind)])),
                        "aster_forge_cache",
                        f"`{target}`",
                        "CapturedLogs",
                    )

    def test_a_renamed_dependency_is_still_seen(self):
        self.assert_one(
            errors(pkg("aster_forge_tasks", [dep("tracing", rename="trace_bus")])),
            "`tracing`",
        )

    def test_outputs_selected_outside_dev_dependencies_are_refused(self):
        for features, default in ((["fmt"], False), (["log"], False), (["test-support"], False), ([], True)):
            for kind in (None, "build"):
                with self.subTest(features=features, default=default, kind=kind):
                    self.assert_one(
                        errors(
                            pkg(
                                "aster_forge_runtime",
                                [dep("aster_forge_logging", kind=kind, features=features, default=default)],
                            )
                        ),
                        "aster_forge_runtime",
                        "default-features = false",
                    )

    def test_dev_dependencies_may_select_outputs(self):
        self.assertEqual(
            errors(
                pkg(
                    "aster_forge_tasks",
                    [
                        dep("aster_forge_logging"),
                        dep("aster_forge_logging", kind="dev", features=["fmt", "test-support"], default=True),
                    ],
                )
            ),
            [],
        )

    def test_a_feature_forwarding_an_output_is_refused_unless_the_dependency_is_dev_only(self):
        self.assert_one(
            errors(
                pkg(
                    "aster_forge_config",
                    [dep("aster_forge_logging")],
                    {"console": ["aster_forge_logging/fmt"]},
                )
            ),
            "feature `console`",
            "aster_forge_logging/fmt",
        )
        self.assert_one(
            errors(
                pkg(
                    "aster_forge_config",
                    [dep("aster_forge_logging")],
                    {"forward": ["aster_forge_logging?/log"]},
                )
            ),
            "feature `forward`",
        )
        self.assertEqual(
            errors(
                pkg(
                    "aster_forge_config",
                    [dep("aster_forge_logging", kind="dev")],
                    {"test-capture": ["aster_forge_logging/test-support"]},
                )
            ),
            [],
        )

    def test_a_dev_exception_excuses_only_its_pair_and_must_match(self):
        exceptions = {("aster_forge_runtime", "tracing-subscriber"): "asserts on fmt's exact text"}
        self.assertEqual(
            errors(pkg("aster_forge_runtime", [dep("tracing-subscriber", kind="dev")]), exceptions=exceptions),
            [],
        )
        # A normal dependency is never excused, and leaves the entry unmatched.
        found = errors(pkg("aster_forge_runtime", [dep("tracing-subscriber")]), exceptions=exceptions)
        self.assertEqual(len(found), 2, found)
        self.assertIn("normal dependency on `tracing-subscriber`", found[0])
        self.assertIn("stale", found[1])
        # An entry that matches nothing is stale.
        self.assert_one(errors(pkg("aster_forge_runtime"), exceptions=exceptions), "stale")

    def test_a_dev_exception_must_name_tracing_and_give_a_reason(self):
        for target, reason in (("log", "needs log"), ("tracing", " ")):
            with self.subTest(target=target):
                found = errors(
                    pkg("aster_forge_utils", [dep(target, kind="dev")]),
                    exceptions={("aster_forge_utils", target): reason},
                )
                self.assertTrue(any("must name" in error for error in found), found)

    def test_log_always_is_refused_anywhere_in_the_graph(self):
        metadata = {
            "packages": [
                {"id": "registry#tracing@0.1.44", "name": "tracing"},
                {"id": "registry#log@0.4.35", "name": "log"},
            ],
            "resolve": {
                "nodes": [
                    {"id": "registry#tracing@0.1.44", "features": ["log", "log-always", "std"]},
                    {"id": "registry#log@0.4.35", "features": ["log-always"]},
                ]
            },
        }
        found = guard.log_always_errors(metadata)
        self.assertEqual(len(found), 1, found)
        self.assertIn("tracing@0.1.44", found[0])
        metadata["resolve"]["nodes"][0]["features"] = ["log", "std"]
        self.assertEqual(guard.log_always_errors(metadata), [])
        self.assertEqual(guard.log_always_errors({"packages": []}), [])


class PrivatePath(unittest.TestCase):
    def test_the_facade_may_name_its_own_support(self):
        self.assertEqual(
            guard.private_path_errors(
                {"crates/aster_forge_logging/src/macros.rs": "$crate::__private::event!(aster_forge_logging::__private)"}
            ),
            [],
        )

    def test_any_hidden_item_elsewhere_is_reported_with_its_line(self):
        self.assertEqual(
            guard.private_path_errors(
                {
                    "crates/aster_forge_db/src/lib.rs": "fn a() {}\naster_forge_logging::__private::event!();\n",
                    "templates/x/src/main.rs": "aster_forge_logging :: __fields!(@event [INFO] [] [] \"x\");",
                }
            ),
            [
                "crates/aster_forge_db/src/lib.rs:2: names aster_forge_logging's hidden macro support; "
                "use its public macros and types (#295)",
                "templates/x/src/main.rs:1: names aster_forge_logging's hidden macro support; "
                "use its public macros and types (#295)",
            ],
        )

    def test_public_items_pass(self):
        self.assertEqual(
            guard.private_path_errors(
                {"crates/aster_forge_db/src/lib.rs": "aster_forge_logging::info!(\"x\"); aster_forge_logging::Span::none();"}
            ),
            [],
        )

    def test_a_sibling_directory_is_not_the_facade(self):
        self.assertEqual(
            len(guard.private_path_errors({"crates/aster_forge_logging_extra/src/lib.rs": "aster_forge_logging::__private"})),
            1,
        )

    def test_the_repository_passes(self):
        self.assertEqual(guard.private_path_errors(guard.tracked_rust_files(HERE.parents[1])), [])


if __name__ == "__main__":
    unittest.main()
