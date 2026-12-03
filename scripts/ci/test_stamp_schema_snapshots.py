import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("stamp_schema_snapshots", HERE / "stamp-schema-snapshots.py")
stamp_module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stamp_module)
stamp = stamp_module.stamp

UNRELEASED = """-- Schema of aster_forge_t ...
-- Generated ...
-- entry d/m1
-- entry d/m2
-- current schema
column a
column b
"""

ONE_RELEASED = """-- header
-- entry d/m1 (released)
-- entry d/m2
-- released schema
column a
-- current schema
column a
column b
"""


class StampTests(unittest.TestCase):
    def test_every_entry_is_released_and_the_released_schema_is_the_current_one(self):
        self.assertEqual(
            stamp(UNRELEASED),
            "-- Schema of aster_forge_t ...\n-- Generated ...\n-- entry d/m1 (released)\n"
            "-- entry d/m2 (released)\n-- released schema\ncolumn a\ncolumn b\n"
            "-- current schema\ncolumn a\ncolumn b\n",
        )

    def test_a_later_release_moves_the_released_schema_forward(self):
        self.assertEqual(
            stamp(ONE_RELEASED),
            "-- header\n-- entry d/m1 (released)\n-- entry d/m2 (released)\n"
            "-- released schema\ncolumn a\ncolumn b\n-- current schema\ncolumn a\ncolumn b\n",
        )

    def test_stamping_is_idempotent(self):
        once = stamp(UNRELEASED)
        self.assertEqual(stamp(once), once)

    def test_malformed_snapshots_are_refused(self):
        for text, problem in [
            ("-- entry d/m1\ncolumn a\n", "no `-- current schema`"),
            ("-- current schema\ncolumn a\n", "no entry"),
            ("-- entry d/m1\n-- current schema\na\n-- entry d/m2\n", "entry after the schema"),
        ]:
            with self.subTest(text=text):
                with self.assertRaisesRegex(ValueError, problem):
                    stamp(text)


class SnapshotModeTests(unittest.TestCase):
    def test_named_files_are_stamped(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "t.sql"
            path.write_text(UNRELEASED)
            self.assertEqual(stamp_module.main(["--snapshot", str(path)]), 0)
            self.assertEqual(path.read_text(), stamp(UNRELEASED))


class WorkspaceTests(unittest.TestCase):
    def test_only_the_published_crates_are_stamped(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name in ("published", "unpublished"):
                (root / name / "src").mkdir(parents=True)
                (root / name / "src/lib.rs").write_text("")
                (root / name / "Cargo.toml").write_text(
                    f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
                )
                (root / name / "schema/sqlite").mkdir(parents=True)
                (root / name / "schema/sqlite/aster_forge_t.sql").write_text(UNRELEASED)
            (root / "Cargo.toml").write_text('[workspace]\nmembers = ["published", "unpublished"]\n')
            plan = {"format_version": 1, "plan": {"publish_order": [{"name": "published", "version": "0.1.0"}]}}
            (root / "release-plan.json").write_text(json.dumps(plan))
            subprocess.run(["cargo", "generate-lockfile", "--offline", "--manifest-path", str(root / "Cargo.toml")],
                           check=True, capture_output=True)
            code = stamp_module.main(["--plan", str(root / "release-plan.json"),
                                      "--manifest-path", str(root / "Cargo.toml")])
            self.assertEqual(code, 0)
            self.assertEqual((root / "published/schema/sqlite/aster_forge_t.sql").read_text(), stamp(UNRELEASED))
            self.assertEqual((root / "unpublished/schema/sqlite/aster_forge_t.sql").read_text(), UNRELEASED)


if __name__ == "__main__":
    unittest.main()
