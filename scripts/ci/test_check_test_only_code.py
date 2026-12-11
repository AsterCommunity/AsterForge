"""Unit tests for check-test-only-code.py."""

import importlib.util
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
        '#[cfg(not(test))]\nfn only_outside_tests() {}\n#[cfg_attr(not(test), expect(clippy::panic, reason = "x"))]\nfn f() {}\n',
        "macro_rules! pause_point { ($p:literal) => { #[cfg(test)] let _ = $p; }; }\n",
        # Comments and literals are not code.
        '// #[cfg(test)] fn helper() {}\nconst S: &str = "#[cfg(test)] fn helper() {}";\n',
        'fn f() { assert!(cfg!(feature = "x")); let s = "cfg!(test)"; }\nmacro_rules! m { () => { cfg!(test) }; }\n',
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


def test_a_test_file_is_test_code():
    assert sites("#![cfg(test)]\n#[cfg(test)]\nfn helper() {}\n", "crates/aster_forge_x/src/support.rs") == []


def test_an_unparsable_file_fails():
    with pytest.raises(guard.UnparsableSource):
        guard.findings({LIB: "fn f( {\n"})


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


def test_the_pending_table_only_shrinks():
    assert set(guard.PENDING) <= FROZEN_PENDING
    assert all("#" in reason for reason in guard.PENDING.values())


def test_the_repository_passes():
    found = guard.findings(guard.tracked_sources(HERE.parents[1]))
    assert guard.errors(found, guard.PENDING)[0] == []
