import contextlib
import importlib.util
import io
import re
import tempfile
from pathlib import Path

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


class TestLayerRule:
    def assert_one_error(self, found, *fragments):
        assert len(found) == 1, found
        for fragment in fragments:
            assert fragment in found[0]

    def test_lower_layer_dependencies_pass(self):
        assert errors(pkg("a", "L0"), pkg("b", "L1", deps=["a"])) == []
        # Skipping layers downwards is fine: L3 -> L0.
        assert errors(pkg("a", "L0"), pkg("m", "L3", deps=["a"])) == []

    def test_crates_without_internal_deps_pass_with_or_without_empty_same_layer_deps(self):
        assert errors(pkg("a", "L0", same=[]), pkg("b", "L2")) == []

    def test_non_workspace_dependencies_are_ignored(self):
        assert errors(pkg("a", "L0", deps=["serde", ("cc", "build", False)])) == []

    def test_dependency_one_layer_up_fails(self):
        self.assert_one_error(
            errors(pkg("low", "L0", deps=["up"]), pkg("up", "L1")),
            "low (L0) -> up (L1)",
            "higher layer",
            "invert the dependency",
        )

    def test_dependency_several_layers_up_fails(self):
        self.assert_one_error(errors(pkg("low", "L1", deps=["up"]), pkg("up", "L3")), "low (L1) -> up (L3)")

    def test_unlisted_same_layer_dependency_fails_on_every_layer(self, subtests):
        for layer in ("L0", "L1", "L2", "L3"):
            with subtests.test(layer=layer):
                self.assert_one_error(
                    errors(pkg("a", layer, same=[], deps=["b"]), pkg("b", layer)),
                    f"a ({layer}) -> b ({layer})",
                    "unlisted same-layer",
                    "a's same-layer-deps",
                )

    def test_listed_same_layer_dependency_passes(self):
        assert errors(pkg("a", "L1", same=["b"], deps=["b"]), pkg("b", "L1")) == []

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

    def test_malformed_layer_fails(self, subtests):
        for value in ("L4", "l1", "", "L-1", "Test", 1, None, ["L1"]):
            with subtests.test(value=value):
                self.assert_one_error(errors(pkg("a", value)), f"invalid layer {value!r}")

    def test_malformed_same_layer_deps_fails(self, subtests):
        for value in ("b", None, [1], {"b": True}):
            with subtests.test(value=value):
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
        assert errors(pkg("low", "L0", deps=[("up", "dev", False)]), pkg("up", "L3")) == []
        assert errors(pkg("a", "L1", same=[], deps=[("b", "dev", False)]), pkg("b", "L1")) == []

    def test_test_support_is_dev_only(self, subtests):
        for kind, optional in ((None, False), (None, True), ("build", False)):
            with subtests.test(kind=kind, optional=optional):
                found = errors(pkg("a", "L3", deps=[("t", kind, optional)]), pkg("t", "test"))
                self.assert_one_error(found, "a -> t", "test support", "[dev-dependencies]")
        assert errors(pkg("a", "L0", deps=[("t", "dev", False)]), pkg("t", "test")) == []

    def test_test_support_itself_sits_outside_the_layers(self):
        assert errors(pkg("t", "test", deps=["m"]), pkg("m", "L3")) == []

    def test_exception_excuses_its_violation(self):
        found = errors(pkg("low", "L0", deps=["up"]), pkg("up", "L1"), exceptions={("low", "up"): "TODO"})
        assert found == []

    def test_exception_does_not_excuse_other_edges(self):
        found = errors(
            pkg("low", "L0", deps=["up", "other"]),
            pkg("up", "L1"),
            pkg("other", "L1"),
            exceptions={("low", "up"): "TODO"},
        )
        self.assert_one_error(found, "low (L0) -> other (L1)")

    def test_exception_for_a_removed_dependency_is_stale(self):
        found = errors(pkg("low", "L0"), pkg("up", "L1"), exceptions={("low", "up"): "TODO(RFC-0001 phase 1): x"})
        self.assert_one_error(found, "low -> up", "no longer needed", "TODO(RFC-0001 phase 1): x", "EXCEPTIONS")

    def test_exception_for_a_now_legal_dependency_is_stale(self):
        found = errors(pkg("a", "L1", same=["b"], deps=["b"]), pkg("b", "L1"), exceptions={("a", "b"): "TODO"})
        self.assert_one_error(found, "a -> b", "no longer needed")

    def test_every_exception_names_its_phase_or_issue(self, subtests):
        for edge, reason in layers.EXCEPTIONS.items():
            with subtests.test(edge=edge):
                assert re.search(r"^TODO\(RFC-0001 (phase \d+|#\d+)(, (phase \d+|#\d+))*\): \S", reason)


def primitive_errors(*packages, exceptions=None):
    return layers.primitive_errors(list(packages), {} if exceptions is None else exceptions)


class TestPrimitiveRule:
    def test_crypto_may_depend_on_primitives(self):
        assert primitive_errors(pkg("aster_forge_crypto", "L0", deps=["sha2", "hmac", "subtle"])) == []

    def test_every_primitive_outside_crypto_fails_for_every_dependency_kind(self, subtests):
        for dep in sorted(layers.PRIMITIVE_CRATES):
            for kind, optional in ((None, False), (None, True), ("build", False), ("dev", False)):
                with subtests.test(dep=dep, kind=kind, optional=optional):
                    found = primitive_errors(pkg("aster_forge_mail", "L2", deps=[(dep, kind, optional)]))
                    assert len(found) == 1, found
                    assert f"aster_forge_mail -> {dep}" in found[0]
                    assert "only through aster_forge_crypto" in found[0]

    def test_other_dependencies_pass(self):
        assert primitive_errors(pkg("aster_forge_mail", "L2", deps=["aster_forge_crypto", "serde", "base64"])) == []

    def test_an_exception_excuses_only_its_edge(self):
        exceptions = {("aster_forge_utils", "md-5"): "Gravatar"}
        assert primitive_errors(pkg("aster_forge_utils", "L0", deps=["md-5"]), exceptions=exceptions) == []
        found = primitive_errors(
            pkg("aster_forge_utils", "L0", deps=["md-5", "sha1"]),
            pkg("aster_forge_mail", "L2", deps=["md-5"]),
            exceptions=exceptions,
        )
        assert len(found) == 2, found
        assert any("aster_forge_utils -> sha1" in error for error in found)
        assert any("aster_forge_mail -> md-5" in error for error in found)

    def test_a_stale_exception_fails(self):
        found = primitive_errors(pkg("aster_forge_utils", "L0"), exceptions={("aster_forge_utils", "md-5"): "Gravatar"})
        assert len(found) == 1, found
        assert "aster_forge_utils -> md-5" in found[0]
        assert "no longer needed (Gravatar)" in found[0]

    def test_the_documented_exceptions(self):
        assert set(layers.PRIMITIVE_EXCEPTIONS) == {("aster_forge_utils", "md-5")}


class TestWorkspace:
    def test_real_repository_passes(self):
        packages = layers.workspace_packages(str(ROOT / "Cargo.toml"))
        assert layers.layer_errors(packages) == []
        assert layers.primitive_errors(packages) == []

    def test_real_repository_declares_test_support_as_test(self):
        packages = {p["name"]: p for p in layers.workspace_packages(str(ROOT / "Cargo.toml"))}
        assert layers.declared(packages["aster_forge_test"])["layer"] == "test"

    def test_cargo_metadata_kinds_end_to_end(self):
        # A throwaway workspace checks the dependency kinds as cargo actually reports them.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            crates = {
                "low": (
                    "L0",
                    '[dependencies]\nopt = { path = "../opt", optional = true }\n'
                    '[build-dependencies]\nbld = { path = "../bld" }\n'
                    '[dev-dependencies]\ndev = { path = "../dev" }\nsha2 = "0.11"\n',
                ),
                "opt": ("L1", ""),
                "bld": ("L2", ""),
                "dev": ("L3", ""),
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
            assert code == 1
            output = stderr.getvalue()
            assert "low (L0) -> opt (L1): depends on a higher layer" in output
            assert "low (L0) -> bld (L2): depends on a higher layer" in output
            assert "dev (L3)" not in output
            # A hash crate is refused even as a dev-dependency.
            assert "low -> sha2: hashing, MAC and constant-time primitives" in output
            assert len(re.findall(r"(?<!primitive )exception no longer needed", output)) == len(layers.EXCEPTIONS)
            # The throwaway workspace has no aster_forge_utils, so the documented edges are stale.
            assert len(re.findall(r"primitive exception no longer needed", output)) == len(
                layers.PRIMITIVE_EXCEPTIONS
            )
