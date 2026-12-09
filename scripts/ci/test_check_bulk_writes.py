"""Unit tests for check-bulk-writes.py."""

import importlib.util
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

spec = importlib.util.spec_from_file_location("check_bulk_writes", HERE / "check-bulk-writes.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

STORE = "crates/aster_forge_things/src/store.rs"


@pytest.fixture
def empty_tables(monkeypatch):
    monkeypatch.setattr(guard, "EXEMPT", {})
    monkeypatch.setattr(guard, "PENDING", {})


def writes(source: str, path: str = STORE) -> list[tuple[str, str]]:
    return [(scope, written) for scope, _line, written in guard.bulk_writes(path, source)]


class TestDetection:
    def test_entity_bulk_constructors_are_writes(self):
        source = (
            "async fn clear() { token::Entity::delete_many().exec(txn).await; }\n"
            "impl Store {\n"
            "    async fn touch<E: EntityTrait>(&self) {\n"
            "        E::update_many().exec(txn);\n"
            "        <E as EntityTrait>::delete_many();\n"
            "        Self::Entity::update_many::<X>();\n"
            "    }\n"
            "}\n"
        )
        assert writes(source) == [
            ("clear", "token::Entity::delete_many"),
            ("Store::touch", "E::update_many"),
            ("Store::touch", "<E as EntityTrait>::delete_many"),
            ("Store::touch", "Self::Entity::update_many"),
        ]

    def test_builders_resolve_through_use_aliases_and_globs(self):
        source = (
            "use sea_orm::{Delete, Update as Changed};\n"
            "use sea_orm::sea_query::Query;\n"
            "fn a() { Delete::many(token::Entity); Changed::many(token::Entity); }\n"
            "fn b() { Query::delete(); sea_orm::sea_query::Query::update(); }\n"
            "mod inner {\n"
            "    use sea_orm_migration::prelude::*;\n"
            "    fn c() { Query::update(); }\n"
            "}\n"
        )
        assert writes(source) == [
            ("a", "Delete::many"),
            ("a", "Changed::many"),
            ("b", "Query::delete"),
            ("b", "sea_orm::sea_query::Query::update"),
            ("inner::c", "Query::update"),
        ]

    def test_same_names_that_are_not_sea_orm_are_not_writes(self):
        source = (
            "struct Query;\n"
            "use crate::Delete;\n"
            "fn a() {\n"
            "    cache.delete_many(&keys);\n"
            "    store.update_many();\n"
            "    store::delete_many();\n"
            "    Entity::delete_many(keys);\n"
            "    Query::delete();\n"
            "    Delete::many(x);\n"
            "}\n"
        )
        assert writes(source) == []

    def test_test_code_comments_and_strings_are_not_writes(self, empty_tables):
        files = {
            STORE: (
                "// Entity::delete_many() would scan\n"
                'const SQL: &str = "Entity::update_many()";\n'
                "#[cfg(test)]\nmod tests { fn f() { Entity::delete_many(); } }\n"
                "#[tokio::test]\nasync fn t() { Entity::update_many(); }\n"
                '#[cfg(all(test, feature = "mfa"))]\nfn helper() { Entity::delete_many(); }\n'
            ),
            "crates/aster_forge_things/src/store/tests.rs": "fn f() { Entity::delete_many(); }\n",
            "crates/aster_forge_things/src/store/tests/rows.rs": "fn f() { Entity::delete_many(); }\n",
            "crates/aster_forge_things/src/store_tests.rs": "fn f() { Entity::update_many(); }\n",
            "crates/aster_forge_things/src/store/test_support.rs": "fn f() { Entity::update_many(); }\n",
            "crates/aster_forge_things/src/fixture.rs": "#![cfg(test)]\nfn f() { Entity::update_many(); }\n",
            "crates/aster_forge_things/tests/store.rs": "fn f() { Entity::update_many(); }\n",
        }
        assert guard.findings(files) == []


class TestTables:
    def test_a_bare_write_is_refused_with_its_scope_and_line(self, empty_tables):
        errors = guard.findings({STORE: 'fn a() {}\n#[cfg(feature = "x")]\nfn gated() { Entity::delete_many(); }\n'})
        assert len(errors) == 1
        assert errors[0].startswith(f"{STORE}:3: `Entity::delete_many()` in `gated`")

    def test_listed_scopes_are_accepted_and_only_those(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {(STORE, "Store::write_row"): "one row by its key under a held lock"})
        monkeypatch.setattr(guard, "PENDING", {(STORE, "clear"): "several rows"})
        source = (
            "impl Store { fn write_row() { Entity::update_many(); } }\n"
            "impl Other { fn write_row() { Entity::update_many(); } }\n"
            "fn clear() { Entity::delete_many(); Entity::delete_many(); }\n"
        )
        errors = guard.findings({STORE: source})
        assert len(errors) == 1
        assert "`Other::write_row`" in errors[0], "a same-named function elsewhere is not covered"

    def test_an_entry_without_a_write_fails(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {})
        monkeypatch.setattr(guard, "PENDING", {(STORE, "converted"): "reason"})
        assert guard.findings({STORE: "fn converted() { KeyOrdered::rows(q); }\n"}) == [
            f"PENDING lists `converted` in {STORE}, which has no bulk write: remove the entry"
        ]

    def test_the_tables_name_tracked_files_with_reasons(self):
        for relative, _scope in [*guard.EXEMPT, *guard.PENDING]:
            assert guard.SOURCE.match(relative), relative
            assert (HERE.parents[1] / relative).is_file(), relative
        assert all(reason.strip() for reason in [*guard.EXEMPT.values(), *guard.PENDING.values()])

    def test_the_repository_passes(self):
        assert guard.findings(guard.tracked_rust_files(HERE.parents[1])) == []


class TestOnlyShrinks:
    BASE = (
        {("a.rs", "kept"): "r"},
        {("a.rs", "pending_a"): "r", ("b.rs", "pending_b"): "r"},
    )

    def test_removing_entries_is_accepted(self):
        assert guard.growth(self.BASE, ({}, {("b.rs", "pending_b"): "r"})) == []

    def test_a_new_pending_entry_is_refused(self):
        current = (self.BASE[0], {**self.BASE[1], ("c.rs", "new"): "r"})
        assert guard.growth(self.BASE, current) == [
            "PENDING gained `new` in c.rs: the table only shrinks; convert the write to KeyOrdered"
        ]

    def test_a_new_exemption_needs_a_pending_entry_of_its_file_to_go(self):
        moved = ({**self.BASE[0], ("a.rs", "helper"): "r"}, {("b.rs", "pending_b"): "r"})
        assert guard.growth(self.BASE, moved) == []
        elsewhere = ({**self.BASE[0], ("c.rs", "helper"): "r"}, {("b.rs", "pending_b"): "r"})
        assert len(guard.growth(self.BASE, elsewhere)) == 1
        unchanged = ({**self.BASE[0], ("a.rs", "helper"): "r"}, self.BASE[1])
        assert len(guard.growth(self.BASE, unchanged)) == 1

    def test_the_tables_are_read_from_a_version_of_the_guard(self):
        source = (HERE / "check-bulk-writes.py").read_text(encoding="utf-8")
        assert guard.tables_of(source) == (guard.EXEMPT, guard.PENDING)
        assert guard.tables_of("X = 1\n") == ({}, {})

    def test_without_a_merge_base_the_comparison_is_skipped(self, tmp_path):
        source, reason = guard.base_guard(tmp_path)
        assert source is None
        assert reason.startswith("no merge base")
