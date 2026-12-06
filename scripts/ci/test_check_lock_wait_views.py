"""Unit tests for check-lock-wait-views.py."""

import importlib.util
from pathlib import Path
import unittest

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_lock_wait_views", HERE / "check-lock-wait-views.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


class LockWaitViews(unittest.TestCase):
    def test_the_probe_may_name_every_view(self):
        self.assertEqual(
            guard.violations(
                {
                    "crates/aster_forge_db/src/lock_wait.rs": "FROM performance_schema.data_lock_waits w\n"
                    "// never information_schema.innodb_trx or sys.innodb_lock_waits\n",
                    "crates/aster_forge_db/src/lock_wait/evidence.rs": "data_lock_waits",
                }
            ),
            [],
        )

    def test_each_view_elsewhere_is_reported_with_its_line(self):
        self.assertEqual(
            guard.violations(
                {
                    "crates/aster_forge_config/tests/table.rs": "fn a() {}\n"
                    '"SELECT COUNT(*) FROM performance_schema.data_lock_waits"\n',
                    "crates/aster_forge_auth/tests/support.rs": "// information_schema.innodb_trx\n"
                    "sys.innodb_lock_waits\n",
                }
            ),
            [
                "crates/aster_forge_auth/tests/support.rs:1: innodb_trx",
                "crates/aster_forge_auth/tests/support.rs:2: innodb_lock_waits",
                "crates/aster_forge_config/tests/table.rs:2: data_lock_waits",
            ],
        )

    def test_case_does_not_hide_a_view(self):
        self.assertEqual(
            guard.violations({"a.rs": "SELECT * FROM INFORMATION_SCHEMA.INNODB_TRX"}),
            ["a.rs:1: INNODB_TRX"],
        )

    def test_a_longer_name_is_not_a_view(self):
        self.assertEqual(
            guard.violations({"a.rs": "let innodb_trx_count = 1; data_lock_waits_seen(); my_innodb_lock_waits"}),
            [],
        )

    def test_the_probe_prefix_alone_is_not_the_probe(self):
        # A sibling whose name only starts like the module's file is not part of it.
        self.assertEqual(
            guard.violations({"crates/aster_forge_db/src/lock_wait_copy.rs": "data_lock_waits"}),
            ["crates/aster_forge_db/src/lock_wait_copy.rs:1: data_lock_waits"],
        )
        self.assertEqual(
            guard.violations({"crates/aster_forge_db/tests/lock_wait.rs": "innodb_trx"}),
            ["crates/aster_forge_db/tests/lock_wait.rs:1: innodb_trx"],
        )

    def test_the_repository_passes(self):
        self.assertEqual(guard.violations(guard.tracked_rust_files(HERE.parents[1])), [])


if __name__ == "__main__":
    unittest.main()
