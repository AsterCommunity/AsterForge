import importlib.util
from pathlib import Path
import re
import unittest


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


rustdoc = load("docs_rs_rustdoc", "docs-rs-rustdoc.py")
selection = load("changed_crates", "changed-crates.py")


class DocsRsRustdocTests(unittest.TestCase):
    def test_command_construction(self):
        rustdoc.self_test()

    def test_dedicated_packages_have_a_rustdoc_step(self):
        # Generic crates get the step from rust-crate.yml; crates routed to dedicated
        # workflows must run it there, or their docs.rs build goes unchecked on PRs.
        workflows = "\n".join(
            path.read_text() for path in (ROOT / ".github/workflows").glob("*.yml") if path.name != "rust-full.yml"
        )
        covered = {
            name
            for line in workflows.splitlines()
            if "docs-rs-rustdoc.py" in line
            for name in re.findall(r"\baster_forge_\w+", line)
        }
        self.assertTrue(re.search(r'docs-rs-rustdoc\.py .*"\$PACKAGE"', workflows))
        self.assertEqual(sorted(selection.DEDICATED_PACKAGES - covered), [])


if __name__ == "__main__":
    unittest.main()
