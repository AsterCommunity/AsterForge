"""Unit tests for check-test-only-code.py."""

import importlib.util
import re
import subprocess
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_test_only_code", HERE / "check-test-only-code.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

LIB = "crates/aster_forge_x/src/lib.rs"


def sites(source: str, path: str = LIB) -> list[str]:
    return [where for _, _, where in guard.findings({path: source})]


@pytest.mark.parametrize(
    "source",
    [
        "#[cfg(test)]\nmod tests;\n",
        "#[cfg(test)]\nmod tests { fn helper() {} #[cfg(test)] const X: u8 = 1; }\n",
        '#[cfg(all(test, feature = "sqlite"))]\npub(crate) mod tests;\n',
        "mod tests {\n    #![cfg(test)]\n    fn helper() {}\n}\n",
        "#[cfg(test)]\nuse batch::StoredBatch;\n",
        "#[cfg(test)]\npub(crate) use tier::tests::{memory_limiter, tier as test_tier};\n",
        "#[cfg(all(test, unix))]\nuse file_access::{FileAccess, OpenReason};\n",
        # A test function is test code, and so is everything inside it.
        "#[test]\nfn works() { #[cfg(test)] let x = 1; if cfg!(test) {} }\n",
        "#[tokio::test]\nasync fn works() { #[cfg(test)] let x = 1; }\n",
        # Production code also compiled for tests is not test-only.
        '#[cfg(any(test, feature = "test-support"))]\npub fn snapshot() {}\n',
        "#[cfg(any(windows, test))]\nfn begin_native() {}\n",
        # A lint `cfg_attr` changes no code, whichever way its predicate goes.
        '#[cfg_attr(not(test), expect(clippy::panic, reason = "x"))]\nfn f() {}\n',
        "#![cfg_attr(not(test), deny(clippy::unwrap_used))]\n#![cfg_attr(test, allow(dead_code))]\n",
        '#[cfg_attr(feature = "x", cfg(test))]\nfn either() {}\n',
        # A module or `use` at module level, also in an inline module and through `cfg_attr`.
        "mod inner {\n    #[cfg(test)]\n    use super::fixture;\n    #[cfg(test)]\n    mod tests;\n}\n",
        "#[cfg_attr(test, cfg(all()))]\nmod tests;\n",
        # A whole macro behind a cfg that also holds outside tests; a macro that generates a test module.
        '#[cfg(any(test, feature = "test-support"))]\nmacro_rules! pause { () => {}; }\n',
        "macro_rules! m { () => { #[cfg(test)] mod generated_tests { #[test] fn t() {} } }; }\n",
        "macro_rules! m { () => { #[cfg(test)] pub(crate) mod generated_tests {} }; }\n",
        # Comments and literals are not code.
        '// #[cfg(test)] fn helper() {}\nconst S: &str = "#[cfg(test)] fn helper() {}";\n',
        'fn f() { assert!(cfg!(feature = "x")); let s = "cfg!(test)"; }\n',
        "#[test]\nfn works() { assert!(cfg!(test)); }\n",
    ],
)
def test_allowed(source):
    assert sites(source) == []


@pytest.mark.parametrize(
    ("source", "site"),
    [
        ("#[cfg(test)]\nfn helper() {}\n", "fn helper"),
        ("#[cfg(test)]\npub(crate) const COLUMNS: &[&str] = &[];\n", "const COLUMNS"),
        ("#[cfg(test)]\nstatic CALLS: u8 = 0;\n", "static CALLS"),
        ("#[cfg(test)]\nstruct Probe;\n", "struct Probe"),
        ("#[cfg(test)]\nimpl Sealed for Scripted {}\n", "impl Sealed for Scripted"),
        ('#[cfg(all(test, feature = "memory"))]\nfn parse_tat() {}\n', "fn parse_tat"),
        ("#[cfg(any(all(test, unix), all(test, windows)))]\nfn either() {}\n", "fn either"),
        ("struct S {\n    #[cfg(test)]\n    permits_taken: u8,\n}\n", "field S::permits_taken"),
        ("enum E {\n    #[cfg(test)]\n    Probe,\n}\n", "variant E::Probe"),
        ("impl Store {\n    #[cfg(test)]\n    fn epoch(&self) {}\n}\n", "fn Store::epoch"),
        (
            "mod store {\n    impl Store {\n        #[cfg(test)]\n        fn len(&self) {}\n    }\n}\n",
            "fn store::Store::len",
        ),
        ("fn f() {\n    #[cfg(test)]\n    COUNTER.fetch_add(1);\n}\n", "expression_statement in f"),
        ("fn f() {\n    #[cfg(test)]\n    let taken = 1;\n}\n", "let_declaration in f"),
        ("fn f() -> S {\n    S {\n        #[cfg(test)]\n        taken: 0,\n    }\n}\n", "field_initializer in f"),
        (
            "fn f(x: u8) {\n    match x {\n        #[cfg(test)]\n        1 => {}\n        _ => {}\n    }\n}\n",
            "match_arm in f",
        ),
        ("#[cfg_attr(test, derive(PartialEq))]\nstruct S;\n", "struct S"),
        ("fn f() {\n    if cfg!(test) {}\n}\n", "cfg!(test) in f"),
        ("fn f() -> Vec<bool> {\n    vec![cfg!(test)]\n}\n", "cfg!(test) in f"),
        ("fn f() {\n    assert!(!cfg!(all(test, unix)));\n}\n", "cfg!(test) in f"),
        ("fn f() {\n    if std::cfg!(test) {}\n}\n", "cfg!(test) in f"),
        ("fn f() {\n    if !cfg!(not(test)) {}\n}\n", "cfg!(test) in f"),
        ("fn f() {\n    assert!(core::cfg!(test));\n}\n", "cfg!(test) in f"),
        # A use or module only at module level: never swapped in, or declared, inside a function.
        ("fn f() {\n    #[cfg(test)]\n    use fake::Clock;\n}\n", "use_declaration in f"),
        ("fn f() {\n    #[cfg(test)]\n    mod m {}\n}\n", "mod f::m"),
        # Code the tests skip: an implementation swapped out, a check left out.
        ("#[cfg(test)]\nuse fake::Clock;\n#[cfg(not(test))]\nuse real::Clock;\n", "use_declaration in the file"),
        ("#[cfg(not(test))]\nfn only_outside_tests() {}\n", "fn only_outside_tests"),
        ("fn f() -> R {\n    #[cfg(not(test))]\n    check()?;\n    Ok(())\n}\n", "expression_statement in f"),
        ('#[cfg(not(any(test, feature = "test-support")))]\nmacro_rules! hook { () => {}; }\n', "macro hook"),
        ("#[cfg(not(test))]\nmod real;\n", "mod real"),
        ("#[cfg_attr(not(test), derive(Debug))]\nstruct S;\n", "struct S"),
        # Predicates by their meaning, and `cfg_attr` recursing into what it applies.
        ("#[cfg(not(not(test)))]\nfn helper() {}\n", "fn helper"),
        ("#[cfg(all(unix, not(not(test))))]\nfn helper() {}\n", "fn helper"),
        ("#[cfg_attr(test, cfg(any()))]\nfn skipped_in_tests() {}\n", "fn skipped_in_tests"),
        ("#[cfg_attr(not(test), cfg(any()))]\nfn only_in_tests() {}\n", "fn only_in_tests"),
        ("#[cfg_attr(unix, cfg_attr(test, derive(Debug)))]\nstruct S;\n", "struct S"),
        # Inner attributes.
        ("#![cfg(not(test))]\nfn f() {}\n", "inner attribute in the file"),
        ("fn f() {\n    #![cfg_attr(test, derive(Debug))]\n}\n", "inner attribute in f"),
        # Attributes inside a macro's tokens.
        (
            "thread_local! {\n    #[cfg(test)]\n    static CALLS: Cell<u8> = Cell::new(0);\n}\n",
            "#[cfg] in macro tokens in the file",
        ),
        (
            "async fn f() {\n    tokio::select! {\n        #[cfg(test)]\n        _ = probe() => {}\n        _ = work() => {}\n    }\n}\n",
            "#[cfg] in macro tokens in f",
        ),
        ("macro_rules! m { ($p:literal) => { #[cfg(test)] let _ = $p; }; }\n", "#[cfg] in macro tokens in the file"),
        (
            "macro_rules! m { () => { #![cfg_attr(not(test), derive(Debug))] }; }\n",
            "#[cfg_attr] in macro tokens in the file",
        ),
        ("macro_rules! m { () => { cfg!(test) }; }\n", "cfg!(test) in the file"),
    ],
)
def test_refused(source, site):
    assert sites(source) == [site]


def test_a_finding_names_its_line():
    assert guard.findings({LIB: "fn a() {}\n\n#[cfg(test)]\nfn helper() {}\n"}) == [(LIB, 3, "fn helper")]


def test_the_files_of_a_test_module_are_test_code():
    helper = "#[cfg(test)]\nfn helper() {}\n"
    files = {
        LIB: "mod store;\n#[cfg(test)]\nmod tests;\n",
        "crates/aster_forge_x/src/tests.rs": helper + "mod fixtures;\n",
        "crates/aster_forge_x/src/tests/fixtures.rs": helper,
        "crates/aster_forge_x/src/store.rs": "mod production { #[cfg(test)] mod tests; }\n",
        "crates/aster_forge_x/src/store/production/tests.rs": helper,
        # Production modules are judged, whatever they are called.
        "crates/aster_forge_x/src/store/production.rs": helper,
    }
    assert [path for path, _, _ in guard.findings(files)] == ["crates/aster_forge_x/src/store/production.rs"]


def test_a_path_attribute_is_followed():
    helper = "#[cfg(test)]\nfn helper() {}\n"
    files = {
        "crates/aster_forge_x/src/cursor.rs": '#[cfg(test)]\n#[path = "cursor/openapi_tests.rs"]\nmod openapi;\n',
        "crates/aster_forge_x/src/cursor/openapi_tests.rs": helper,
    }
    assert guard.findings(files) == []


def test_a_test_file_is_test_code():
    assert sites("#![cfg(test)]\n#[cfg(test)]\nfn helper() {}\n", "crates/aster_forge_x/src/support.rs") == []


def test_an_unparsable_file_fails():
    with pytest.raises(guard.UnparsableSource):
        guard.findings({LIB: "fn f( {\n"})


def test_allowed_sites_pass_and_gone_ones_fail():
    found = [(LIB, 3, "macro hook")]
    allowed = {(LIB, "macro hook"): "why (#1)"}
    assert guard.errors(found, {}, allowed) == ([], [])
    failures, _ = guard.errors([], {}, allowed)
    assert failures == [f"ALLOWED: `macro hook` in {LIB} is gone; remove the entry (why (#1))"]


def test_pending_sites_pass_and_gone_ones_fail():
    found = [(LIB, 3, "fn helper")]
    pending = {(LIB, "fn helper"): "why (#1)"}
    assert guard.errors(found, pending) == ([], [f"{LIB}:3: fn helper (pending: why (#1))"])
    failures, _ = guard.errors([], pending)
    assert failures == [f"PENDING: `fn helper` in {LIB} is gone; remove the entry (why (#1))"]
    failures, _ = guard.errors(found, {})
    assert failures == [f"{LIB}:3: test-only code in production: fn helper; {guard.HOW}"]


def test_main_reads_the_tracked_sources(tmp_path, capsys):
    subprocess.run(["git", "init", "-q", str(tmp_path)], check=True)
    source = tmp_path / LIB
    source.parent.mkdir(parents=True)
    source.write_text("#[cfg(test)]\nfn helper() {}\n", encoding="utf-8")
    subprocess.run(["git", "add", LIB], cwd=tmp_path, check=True)
    assert guard.main(["--root", str(tmp_path)]) == 1
    assert f"{LIB}:1: test-only code in production: fn helper" in capsys.readouterr().err


# The table as #490 left it: it only shrinks, so any entry outside it fails here.
FROZEN_PENDING = {
    ("crates/aster_forge_auth/src/accounts/first_account.rs", "fn entity_table"),
    ("crates/aster_forge_auth/src/accounts/holds.rs", "fn entity_table"),
    ("crates/aster_forge_auth/src/credentials/password.rs", "fn PasswordHashRuntime::budget_for_tests"),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const identities::COLUMNS"),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const login_flows::COLUMNS"),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const pending_flows::COLUMNS"),
    ("crates/aster_forge_auth/src/mfa/migrations/names.rs", "const RECOVERY_COLUMNS"),
    ("crates/aster_forge_auth/src/mfa/migrations/names.rs", "const TOTP_COLUMNS"),
    ("crates/aster_forge_auth/src/mfa/totp.rs", "fn TotpSecret::code_for_time"),
    ("crates/aster_forge_auth/src/verification/migrations/names.rs", "const COLUMNS"),
    ("crates/aster_forge_auth/src/verification/migrations/names.rs", "const COOLDOWN_COLUMNS"),
    ("crates/aster_forge_tasks/src/scheduled/migrations/names.rs", "const COLUMNS"),
}


FROZEN_ALLOWED = {("crates/aster_forge_db/src/pause_point.rs", "macro pause_point")}


def test_the_tables_only_shrink_and_name_their_issue():
    assert set(guard.PENDING) <= FROZEN_PENDING
    assert set(guard.ALLOWED) <= FROZEN_ALLOWED
    assert all(re.search(r"#\d+", reason) for reason in guard.PENDING.values())


def test_the_repository_passes():
    found = guard.findings(guard.tracked_sources(HERE.parents[1]))
    assert guard.errors(found, guard.PENDING, guard.ALLOWED)[0] == []
