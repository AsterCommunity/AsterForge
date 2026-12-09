"""Unit tests for check-bulk-writes.py."""

import importlib.util
import subprocess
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
        monkeypatch.setattr(guard, "EXEMPT", {(STORE, "Store::write_row"): (1, "one row by its key under a held lock")})
        monkeypatch.setattr(guard, "PENDING", {(STORE, "clear"): (2, "several rows")})
        source = (
            "impl Store { fn write_row() { Entity::update_many(); } }\n"
            "impl Other { fn write_row() { Entity::update_many(); } }\n"
            "fn clear() { Entity::delete_many(); Entity::delete_many(); }\n"
        )
        errors = guard.findings({STORE: source})
        assert len(errors) == 1
        assert "`Other::write_row`" in errors[0], "a same-named function elsewhere is not covered"

    def test_a_new_write_in_a_listed_scope_is_refused(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {})
        monkeypatch.setattr(guard, "PENDING", {(STORE, "clear"): (1, "several rows")})
        source = "fn clear() { Entity::delete_many(); Other::update_many(); }\n"
        assert guard.findings({STORE: source}) == [
            f"PENDING lists 1 bulk writes in `clear` in {STORE}, which has 2: a new bulk write is not allowed"
        ]

    def test_a_count_above_the_writes_must_come_down(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {(STORE, "clear"): (3, "reason")})
        monkeypatch.setattr(guard, "PENDING", {})
        assert guard.findings({STORE: "fn clear() { Entity::delete_many(); }\n"}) == [
            f"EXEMPT lists 3 bulk writes in `clear` in {STORE}, which has 1: lower the count"
        ]

    def test_an_entry_without_a_write_fails(self, monkeypatch):
        monkeypatch.setattr(guard, "EXEMPT", {})
        monkeypatch.setattr(guard, "PENDING", {(STORE, "converted"): (1, "reason")})
        assert guard.findings({STORE: "fn converted() { KeyOrdered::rows(q); }\n"}) == [
            f"PENDING lists `converted` in {STORE}, which has no bulk write: remove the entry"
        ]

    def test_the_tables_name_tracked_files_with_counts_and_reasons(self):
        for relative, _scope in [*guard.EXEMPT, *guard.PENDING]:
            assert guard.SOURCE.match(relative), relative
            assert (HERE.parents[1] / relative).is_file(), relative
        for count, reason in [*guard.EXEMPT.values(), *guard.PENDING.values()]:
            assert count >= 1
            assert reason.strip()

    def test_the_repository_passes(self):
        assert guard.findings(guard.tracked_rust_files(HERE.parents[1])) == []


class TestOnlyShrinks:
    BASE = (
        {("a.rs", "kept"): (1, "r")},
        {("a.rs", "pending_a"): (2, "r"), ("a.rs", "pending_b"): (1, "r"), ("b.rs", "pending_c"): (1, "r")},
    )

    def current(self, exempt=None, pending=None, drop=()):
        exempt = {**self.BASE[0], **(exempt or {})}
        pending = {key: value for key, value in {**self.BASE[1], **(pending or {})}.items() if key not in drop}
        return exempt, pending

    def test_removing_entries_and_lowering_counts_is_accepted(self):
        assert guard.growth(self.BASE, ({}, {("b.rs", "pending_c"): (1, "r")})) == []
        assert guard.growth(self.BASE, self.current(pending={("a.rs", "pending_a"): (1, "r")})) == []

    def test_a_new_pending_entry_or_a_higher_count_is_refused(self):
        assert guard.growth(self.BASE, self.current(pending={("c.rs", "new"): (1, "r")})) == [
            "PENDING gained `new` in c.rs: the table only shrinks; convert the write to KeyOrdered"
        ]
        assert guard.growth(self.BASE, self.current(pending={("a.rs", "pending_b"): (2, "r")})) == [
            "PENDING raised the count of `pending_b` in a.rs: the table only shrinks"
        ]
        assert guard.growth(self.BASE, self.current(exempt={("a.rs", "kept"): (2, "r")})) == [
            "EXEMPT raised the count of `kept` in a.rs: the table only shrinks"
        ]

    def test_a_pending_scope_moves_to_exempt_one_for_one(self):
        moved = self.current(exempt={("a.rs", "pending_b"): (1, "one row")}, drop=[("a.rs", "pending_b")])
        assert guard.growth(self.BASE, moved) == []
        lowered = self.current(exempt={("a.rs", "pending_a"): (1, "one row")}, drop=[("a.rs", "pending_a")])
        assert guard.growth(self.BASE, lowered) == []
        higher = self.current(exempt={("a.rs", "pending_b"): (2, "one row")}, drop=[("a.rs", "pending_b")])
        assert guard.growth(self.BASE, higher) == ["EXEMPT took `pending_b` in a.rs from PENDING with a higher count"]

    def test_one_removed_pending_entry_buys_no_other_exemptions(self):
        gamed = self.current(
            exempt={("a.rs", "pending_b"): (1, "r"), ("a.rs", "helper"): (1, "r"), ("a.rs", "other"): (1, "r")},
            drop=[("a.rs", "pending_b")],
        )
        assert [error.split("`")[1] for error in guard.growth(self.BASE, gamed)] == ["helper", "other"]

    def test_a_renamed_pending_function_cannot_come_back_exempt(self):
        renamed = self.current(exempt={("a.rs", "pending_b_renamed"): (1, "r")}, drop=[("a.rs", "pending_b")])
        assert len(guard.growth(self.BASE, renamed)) == 1

    def test_an_exemption_still_pending_is_refused(self):
        both = self.current(exempt={("a.rs", "pending_b"): (1, "r")})
        assert len(guard.growth(self.BASE, both)) == 1

    def test_the_tables_are_read_from_a_version_of_the_guard(self):
        source = (HERE / "check-bulk-writes.py").read_text(encoding="utf-8")
        assert guard.tables_of(source) == (guard.EXEMPT, guard.PENDING)
        for unreadable in (
            "X = 1\n",
            "EXEMPT = {}\nPENDING = frozenset()\n",
            'EXEMPT = {}\nPENDING = {("a", "b"): "r"}\n',
        ):
            with pytest.raises(ValueError):
                guard.tables_of(unreadable)


GUARD_SOURCE = 'EXEMPT: dict = {("a.rs", "kept"): (1, "r")}\nPENDING: dict = {("a.rs", "p"): (1, "r")}\n'


@pytest.fixture
def repository(tmp_path):
    def git(*arguments):
        subprocess.run(["git", *arguments], cwd=tmp_path, check=True, capture_output=True)

    def commit(message):
        git("add", "-A")
        git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", message)
        return subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=tmp_path, check=True, capture_output=True, text=True
        ).stdout.strip()

    git("init", "-q")
    without = commit("before the guard")
    guard_file = tmp_path / guard.GUARD
    guard_file.parent.mkdir(parents=True)
    guard_file.write_text(GUARD_SOURCE)
    readable = commit("the guard")
    guard_file.write_text("EXEMPT = {}\nPENDING = frozenset()\n")
    unreadable = commit("an unreadable guard")
    return tmp_path, {"without": without, "readable": readable, "unreadable": unreadable}


class TestBase:
    def test_a_readable_base_gives_its_tables(self, repository):
        root, commits = repository
        assert guard.base_tables(root, commits["readable"], strict=True) == guard.tables_of(GUARD_SOURCE)

    def test_a_base_without_the_guard_is_the_first_pr(self, repository):
        root, commits = repository
        message = guard.base_tables(root, commits["without"], strict=True)
        assert isinstance(message, str)
        assert "first PR" in message

    def test_in_ci_an_unreadable_base_or_an_unknown_commit_fails(self, repository):
        root, commits = repository
        with pytest.raises(guard.BaseUnavailable):
            guard.base_tables(root, commits["unreadable"], strict=True)
        with pytest.raises(guard.BaseUnavailable):
            guard.base_tables(root, "0" * 40, strict=True)
        with pytest.raises(guard.BaseUnavailable):
            guard.base_tables(root, None, strict=True)

    def test_locally_a_missing_base_is_a_note(self, repository):
        root, commits = repository
        assert guard.base_tables(root, None, strict=False).startswith("note: ")
        assert guard.base_tables(root, commits["unreadable"], strict=False).startswith("note: ")
