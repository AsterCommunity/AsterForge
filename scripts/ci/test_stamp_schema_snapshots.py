import importlib.util
import json
import subprocess
import tempfile
from pathlib import Path

import pytest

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


class TestStamp:
    def test_every_entry_is_released_and_the_released_schema_is_the_current_one(self):
        assert (
            stamp(UNRELEASED) == "-- Schema of aster_forge_t ...\n-- Generated ...\n-- entry d/m1 (released)\n"
            "-- entry d/m2 (released)\n-- released schema\ncolumn a\ncolumn b\n"
            "-- current schema\ncolumn a\ncolumn b\n"
        )

    def test_a_later_release_moves_the_released_schema_forward(self):
        assert (
            stamp(ONE_RELEASED) == "-- header\n-- entry d/m1 (released)\n-- entry d/m2 (released)\n"
            "-- released schema\ncolumn a\ncolumn b\n-- current schema\ncolumn a\ncolumn b\n"
        )

    def test_stamping_is_idempotent(self):
        once = stamp(UNRELEASED)
        assert stamp(once) == once

    def test_malformed_snapshots_are_refused(self, subtests):
        for text, problem in [
            ("-- entry d/m1\ncolumn a\n", "no `-- current schema`"),
            ("-- current schema\ncolumn a\n", "no entry"),
            ("-- entry d/m1\n-- current schema\na\n-- entry d/m2\n", "entry after the schema"),
        ]:
            with subtests.test(text=text):
                with pytest.raises(ValueError, match=problem):
                    stamp(text)


class TestSnapshotMode:
    def test_named_files_are_stamped(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "t.sql"
            path.write_text(UNRELEASED)
            assert stamp_module.main(["--snapshot", str(path)]) == 0
            assert path.read_text() == stamp(UNRELEASED)


class TestWorkspace:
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
            subprocess.run(
                ["cargo", "generate-lockfile", "--offline", "--manifest-path", str(root / "Cargo.toml")],
                check=True,
                capture_output=True,
            )
            code = stamp_module.main(
                ["--plan", str(root / "release-plan.json"), "--manifest-path", str(root / "Cargo.toml")]
            )
            assert code == 0
            assert (root / "published/schema/sqlite/aster_forge_t.sql").read_text() == stamp(UNRELEASED)
            assert (root / "unpublished/schema/sqlite/aster_forge_t.sql").read_text() == UNRELEASED
