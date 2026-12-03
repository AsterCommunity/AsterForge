import importlib.util
from pathlib import Path
import unittest


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


rustdoc = load("docs_rs_rustdoc", "docs-rs-rustdoc.py")
plans = load("crate_test_plan", "crate-test-plan.py")


class DocsRsRustdocTests(unittest.TestCase):
    def test_command_construction(self):
        rustdoc.self_test()

    def test_every_crate_builds_its_docs_rs_rustdoc_in_the_generic_set(self):
        # The crate test plans' implicit generic set (RFC 0002) runs on every crate's PR.
        packages, _ = plans.workspace(str(ROOT / "Cargo.toml"))
        for package in packages:
            with self.subTest(package=package["name"]):
                argv = plans.generic_steps(package)[-1]["argv"]
                self.assertEqual(argv[1:], [str(HERE / "docs-rs-rustdoc.py"), "--toolchain", "stable", package["name"]])


if __name__ == "__main__":
    unittest.main()
