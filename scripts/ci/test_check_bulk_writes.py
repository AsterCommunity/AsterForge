"""Unit tests for check-bulk-writes.py."""

import importlib.util
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

spec = importlib.util.spec_from_file_location("check_bulk_writes", HERE / "check-bulk-writes.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

STORE = "crates/aster_forge_auth/src/things/store.rs"


class TestBulkWrites:
    def test_a_bare_call_is_refused_with_its_function_and_line(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {})
        monkeypatch.setattr(guard, "PENDING", frozenset())
        source = (
            "async fn clear(txn: &T) {\n"
            "    Entity::delete_many().filter(c).exec(txn).await;\n"
            "}\n"
            "impl Store {\n"
            "    async fn touch(&self) {\n"
            "        let q = Entity::find();\n"
            "        q.update_many::<X>();\n"
            "    }\n"
            "}\n"
        )
        errors = guard.findings({STORE: source})
        assert len(errors) == 2
        assert errors[0].startswith(f"{STORE}:2: `delete_many()` in `clear`")
        assert errors[1].startswith(f"{STORE}:7: `update_many()` in `touch`")

    def test_an_exempt_or_pending_function_is_accepted(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {(STORE, "write_row"): "one row by its key under the account lock"})
        monkeypatch.setattr(guard, "PENDING", frozenset({(STORE, "clear")}))
        source = (
            "fn write_row() { Entity::update_many().exec(txn); }\n"
            "fn clear() { Entity::delete_many().exec(txn); Entity::delete_many().exec(txn); }\n"
        )
        assert guard.findings({STORE: source}) == []

    def test_an_entry_without_a_bulk_write_fails(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {(STORE, "write_row"): "reason"})
        monkeypatch.setattr(guard, "PENDING", frozenset({(STORE, "converted")}))
        source = "fn write_row() { Entity::update_many().exec(txn); }\nfn converted() { KeyOrdered::rows(q); }\n"
        assert guard.findings({STORE: source}) == [
            f"PENDING lists `converted` in {STORE}, which writes no rows with `delete_many()` or "
            "`update_many()`: remove the entry"
        ]

    def test_test_code_comments_and_strings_are_not_writes(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {})
        monkeypatch.setattr(guard, "PENDING", frozenset())
        files = {
            STORE: (
                "// Entity::delete_many() would scan\n"
                'const SQL: &str = "x.update_many()";\n'
                "#[cfg(test)]\nmod tests { fn f() { Entity::delete_many(); } }\n"
                "#[tokio::test]\nasync fn t() { Entity::update_many(); }\n"
                '#[cfg(all(test, feature = "mfa"))]\nfn helper() { Entity::delete_many(); }\n'
            ),
            "crates/aster_forge_auth/src/things/tests.rs": "fn f() { Entity::delete_many(); }\n",
            "crates/aster_forge_auth/src/things/tests/rows.rs": "fn f() { Entity::delete_many(); }\n",
            "crates/aster_forge_auth/src/things/store_tests.rs": "fn f() { Entity::update_many(); }\n",
            "crates/aster_forge_auth/src/things/fixture.rs": "#![cfg(test)]\nfn f() { Entity::update_many(); }\n",
        }
        assert guard.findings(files) == []

    def test_other_crates_and_feature_gated_code_are_checked_as_written(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {})
        monkeypatch.setattr(guard, "PENDING", frozenset())
        files = {
            "crates/aster_forge_db/src/lock.rs": "fn touch() { E::update_many(); }\n",
            STORE: '#[cfg(feature = "mfa")]\nfn gated() { Entity::delete_many(); }\n',
        }
        assert [error.split(":")[1] for error in guard.findings(files)] == ["2"]

    def test_the_tables_name_tracked_auth_files(self):
        for relative, _function in [*guard.EXEMPT, *guard.PENDING]:
            assert relative.startswith(guard.SCANNED)
            assert (HERE.parents[1] / relative).is_file(), relative
        assert all(reason.strip() for reason in guard.EXEMPT.values())

    def test_the_repository_passes(self):
        assert guard.findings(guard.tracked_rust_files(HERE.parents[1])) == []
