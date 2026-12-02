import contextlib
import importlib.util
import io
from pathlib import Path
import re
import tempfile
import unittest


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_crate_layers", HERE / "check-crate-layers.py")
layers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(layers)

UNSET = object()


def pkg(name, layer=UNSET, same=UNSET, deps=(), metadata=UNSET):
    """A cargo-metadata package entry; `deps` holds names or (name, kind, optional) tuples."""
    config = {}
    if layer is not UNSET:
        config["layer"] = layer
    if same is not UNSET:
        config["same-layer-deps"] = same
    entries = []
    for dep in deps:
        dep_name, kind, optional = (dep, None, False) if isinstance(dep, str) else dep
        entries.append({"name": dep_name, "kind": kind, "optional": optional})
    return {
        "name": name,
        "dependencies": entries,
        "metadata": {"aster-forge": config} if metadata is UNSET else metadata,
    }


def errors(*packages, exceptions=None):
    return layers.layer_errors(list(packages), {} if exceptions is None else exceptions)


class LayerRuleTests(unittest.TestCase):
    def assert_one_error(self, found, *fragments):
        self.assertEqual(len(found), 1, found)
        for fragment in fragments:
            self.assertIn(fragment, found[0])

    def test_lower_layer_dependencies_pass(self):
        self.assertEqual(errors(pkg("a", "L0"), pkg("b", "L1", deps=["a"])), [])
        # Skipping layers downwards is fine: L3 -> L0.
        self.assertEqual(errors(pkg("a", "L0"), pkg("m", "L3", deps=["a"])), [])

    def test_crates_without_internal_deps_pass_with_or_without_empty_same_layer_deps(self):
        self.assertEqual(errors(pkg("a", "L0", same=[]), pkg("b", "L2")), [])

    def test_non_workspace_dependencies_are_ignored(self):
        self.assertEqual(errors(pkg("a", "L0", deps=["serde", ("cc", "build", False)])), [])

    def test_dependency_one_layer_up_fails(self):
        self.assert_one_error(
            errors(pkg("low", "L0", deps=["up"]), pkg("up", "L1")),
            "low (L0) -> up (L1)", "higher layer", "invert the dependency",
        )

    def test_dependency_several_layers_up_fails(self):
        self.assert_one_error(errors(pkg("low", "L1", deps=["up"]), pkg("up", "L3")), "low (L1) -> up (L3)")

    def test_unlisted_same_layer_dependency_fails_on_every_layer(self):
        for layer in ("L0", "L1", "L2", "L3"):
            with self.subTest(layer=layer):
                self.assert_one_error(
                    errors(pkg("a", layer, same=[], deps=["b"]), pkg("b", layer)),
                    f"a ({layer}) -> b ({layer})", "unlisted same-layer", "a's same-layer-deps",
                )

    def test_listed_same_layer_dependency_passes(self):
        self.assertEqual(errors(pkg("a", "L1", same=["b"], deps=["b"]), pkg("b", "L1")), [])

    def test_listed_entry_without_a_dependency_is_stale(self):
        self.assert_one_error(errors(pkg("a", "L1", same=["b"]), pkg("b", "L1")), "lists b", "stale entry")

    def test_listed_entry_that_is_only_a_dev_dependency_is_stale(self):
        found = errors(pkg("a", "L1", same=["b"], deps=[("b", "dev", False)]), pkg("b", "L1"))
        self.assert_one_error(found, "lists b", "stale entry")

    def test_listed_entry_on_another_layer_is_stale(self):
        found = errors(pkg("a", "L1", same=["b"], deps=["b"]), pkg("b", "L0"))
        self.assert_one_error(found, "lists b", "at layer L1")

    def test_listed_entry_naming_an_unknown_crate_is_stale(self):
        self.assert_one_error(errors(pkg("a", "L1", same=["ghost"])), "lists ghost")

    def test_missing_metadata_fails(self):
        self.assert_one_error(errors(pkg("a", metadata=None)), "a: missing or invalid layer None")
        self.assert_one_error(errors(pkg("a", metadata={})), "a: missing or invalid layer None")
        self.assert_one_error(errors(pkg("a", same=[])), "a: missing or invalid layer None")

    def test_malformed_layer_fails(self):
        for value in ("L4", "l1", "", "L-1", "Test", 1, None, ["L1"]):
            with self.subTest(value=value):
                self.assert_one_error(errors(pkg("a", value)), f"invalid layer {value!r}")

    def test_malformed_same_layer_deps_fails(self):
        for value in ("b", None, [1], {"b": True}):
            with self.subTest(value=value):
                self.assert_one_error(errors(pkg("a", "L1", same=value)), "same-layer-deps must be a list")

    def test_dependency_on_a_crate_without_a_layer_reports_only_that_crate(self):
        self.assert_one_error(errors(pkg("a", "L1", deps=["b"]), pkg("b")), "b: missing or invalid layer")

    def test_optional_dependencies_count(self):
        found = errors(pkg("low", "L0", deps=[("up", None, True)]), pkg("up", "L1"))
        self.assert_one_error(found, "low (L0) -> up (L1)")

    def test_build_dependencies_count(self):
        found = errors(pkg("low", "L0", deps=[("up", "build", False)]), pkg("up", "L1"))
        self.assert_one_error(found, "low (L0) -> up (L1)")

    def test_dev_dependencies_are_ignored(self):
        self.assertEqual(errors(pkg("low", "L0", deps=[("up", "dev", False)]), pkg("up", "L3")), [])
        self.assertEqual(errors(pkg("a", "L1", same=[], deps=[("b", "dev", False)]), pkg("b", "L1")), [])

    def test_test_support_is_dev_only(self):
        for kind, optional in ((None, False), (None, True), ("build", False)):
            with self.subTest(kind=kind, optional=optional):
                found = errors(pkg("a", "L3", deps=[("t", kind, optional)]), pkg("t", "test"))
                self.assert_one_error(found, "a -> t", "test support", "[dev-dependencies]")
        self.assertEqual(errors(pkg("a", "L0", deps=[("t", "dev", False)]), pkg("t", "test")), [])

    def test_test_support_itself_sits_outside_the_layers(self):
        self.assertEqual(errors(pkg("t", "test", deps=["m"]), pkg("m", "L3")), [])

    def test_exception_excuses_its_violation(self):
        found = errors(pkg("low", "L0", deps=["up"]), pkg("up", "L1"), exceptions={("low", "up"): "TODO"})
        self.assertEqual(found, [])

    def test_exception_does_not_excuse_other_edges(self):
        found = errors(
            pkg("low", "L0", deps=["up", "other"]), pkg("up", "L1"), pkg("other", "L1"),
            exceptions={("low", "up"): "TODO"},
        )
        self.assert_one_error(found, "low (L0) -> other (L1)")

    def test_exception_for_a_removed_dependency_is_stale(self):
        found = errors(pkg("low", "L0"), pkg("up", "L1"), exceptions={("low", "up"): "TODO(RFC-0001 phase 1): x"})
        self.assert_one_error(found, "low -> up", "no longer needed", "TODO(RFC-0001 phase 1): x", "EXCEPTIONS")

    def test_exception_for_a_now_legal_dependency_is_stale(self):
        found = errors(pkg("a", "L1", same=["b"], deps=["b"]), pkg("b", "L1"), exceptions={("a", "b"): "TODO"})
        self.assert_one_error(found, "a -> b", "no longer needed")

    def test_every_exception_names_its_phase_or_issue(self):
        for edge, reason in layers.EXCEPTIONS.items():
            with self.subTest(edge=edge):
                self.assertRegex(reason, r"^TODO\(RFC-0001 (phase \d+|#\d+)(, (phase \d+|#\d+))*\): \S")


class WorkspaceTests(unittest.TestCase):
    def test_real_repository_passes(self):
        self.assertEqual(layers.layer_errors(layers.workspace_packages(str(ROOT / "Cargo.toml"))), [])

    def test_real_repository_declares_test_support_as_test(self):
        packages = {p["name"]: p for p in layers.workspace_packages(str(ROOT / "Cargo.toml"))}
        self.assertEqual(layers.declared(packages["aster_forge_test"])["layer"], "test")

    def test_cargo_metadata_kinds_end_to_end(self):
        # A throwaway workspace checks the dependency kinds as cargo actually reports them.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            crates = {
                "low": ('L0', '[dependencies]\nopt = { path = "../opt", optional = true }\n'
                              '[build-dependencies]\nbld = { path = "../bld" }\n'
                              '[dev-dependencies]\ndev = { path = "../dev" }\n'),
                "opt": ("L1", ""), "bld": ("L2", ""), "dev": ("L3", ""),
            }
            for name, (layer, extra) in crates.items():
                (root / name / "src").mkdir(parents=True)
                (root / name / "src/lib.rs").write_text("")
                (root / name / "Cargo.toml").write_text(
                    f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n\n'
                    f'[package.metadata.aster-forge]\nlayer = "{layer}"\n\n{extra}'
                )
            (root / "Cargo.toml").write_text(f"[workspace]\nmembers = {sorted(crates)!r}\n".replace("'", '"'))
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(io.StringIO()):
                # The real exceptions are all stale here; only the throwaway edges matter.
                code = layers.main(["--manifest-path", str(root / "Cargo.toml")])
            self.assertEqual(code, 1)
            output = stderr.getvalue()
            self.assertIn("low (L0) -> opt (L1): depends on a higher layer", output)
            self.assertIn("low (L0) -> bld (L2): depends on a higher layer", output)
            self.assertNotIn("dev (L3)", output)
            self.assertEqual(len(re.findall(r"exception no longer needed", output)), len(layers.EXCEPTIONS))


if __name__ == "__main__":
    unittest.main()
