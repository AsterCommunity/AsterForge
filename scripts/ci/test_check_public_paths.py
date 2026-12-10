import importlib.util
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

spec = importlib.util.spec_from_file_location("check_public_paths", HERE / "check-public-paths.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def findings(source, root=True, crate="aster_forge_x"):
    return [message for _, message in guard.file_findings("src/lib.rs", source, root, crate)]


def test_a_private_module_re_exported_at_the_root_is_one_path():
    assert findings("mod wire;\npub use wire::Request;\n") == []


def test_a_public_module_without_re_exports_is_one_path():
    assert findings("pub mod wire;\n") == []


def test_a_public_module_re_exported_at_the_root_is_two_paths():
    (finding,) = findings("pub mod wire;\npub use wire::Request;\n")
    assert "`Request` is public at `wire::Request`" in finding
    assert finding.startswith("src/lib.rs:2:")


def test_self_crate_lists_and_globs_are_seen():
    source = "pub mod wire;\npub use self::wire::{A, b::C};\npub use crate::wire::D;\npub use wire::*;\n"
    assert len(findings(source)) == 4


def test_crate_paths_outside_the_root_are_not_judged_here():
    assert findings("pub mod wire;\npub use crate::wire::D;\n", root=False) == []


def test_crate_visible_re_exports_are_not_public():
    assert findings("pub mod wire;\npub(crate) use wire::Request;\n") == []


def test_a_doc_hidden_module_alone_is_not_a_documented_path():
    assert findings("#[doc(hidden)]\npub mod support;\n") == []


def test_a_doc_hidden_module_re_exported_is_two_paths():
    (finding,) = findings("#[doc(hidden)]\npub mod support;\npub use support::Hook;\n")
    assert "`Hook` is re-exported here from `#[doc(hidden)] pub mod support`" in finding
    assert finding.startswith("src/lib.rs:3:")


def test_another_forge_crates_item_is_not_re_exported():
    for source, owner in [
        ("pub use aster_forge_cache::GcraLimitConfig;\n", "aster_forge_cache"),
        ("pub use ::aster_forge_utils::reverse_dns::ReverseDns;\n", "aster_forge_utils"),
        ("pub use aster_forge_api::{SortOrder, Page as P};\n", "aster_forge_api"),
        ("pub use aster_forge_db::*;\n", "aster_forge_db"),
        ("pub use aster_forge_db;\n", "aster_forge_db"),
    ]:
        found = findings(source)
        assert found, source
        assert all(f"belongs to `{owner}`" in finding for finding in found), found


def test_own_crate_macros_and_private_uses_are_allowed():
    assert findings("pub use aster_forge_x_macros::ValidateConfig;\n") == []
    assert findings("use aster_forge_cache::GcraLimitConfig;\n") == []
    assert findings("pub(crate) use aster_forge_cache::GcraLimitConfig;\n") == []
    assert findings("pub use serde::Serialize;\n") == []
    # Another crate's companion is still another crate.
    assert findings("pub use aster_forge_y_macros::Derive;\n")


def test_a_crate_re_exported_whole_and_by_item_is_two_paths():
    (finding,) = findings("pub use redis;\npub use redis::aio::ConnectionManager;\n")
    assert "`ConnectionManager` is re-exported here and through `pub use redis`" in finding
    assert findings("pub use redis;\n") == []
    assert findings("mod wire;\npub use wire;\npub use wire::A;\n") == []


def test_inline_modules_follow_the_same_rule():
    (finding,) = findings("pub mod a {\n    pub mod b {}\n    pub use b::X;\n}\n")
    assert "`X` is public at `b::X`" in finding


def test_test_modules_are_ignored():
    assert findings("#[cfg(test)]\nmod tests {\n    pub mod b {}\n    pub use b::X;\n}\n") == []


def test_path_attributes_are_refused():
    (finding,) = findings('#[path = "other.rs"]\nmod password;\n')
    assert "`#[path]` on `mod password`" in finding


def test_mod_rs_is_refused(tmp_path):
    import subprocess

    crate = tmp_path / "crates" / "aster_forge_x"
    (crate / "src" / "a").mkdir(parents=True)
    (crate / "Cargo.toml").write_text("[package]\nname = 'x'\n")
    (crate / "src" / "lib.rs").write_text("mod a;\n")
    (crate / "src" / "a" / "mod.rs").write_text("")
    subprocess.run(["git", "init", "-q"], cwd=tmp_path, check=True)
    subprocess.run(["git", "add", "-A"], cwd=tmp_path, check=True)
    (finding,) = guard.crate_findings(tmp_path, crate)
    assert finding[2] == "crates/aster_forge_x/src/a/mod.rs: `mod.rs`; use `a.rs` next to `a/`"


def sibling(source, relative="src/lib.rs"):
    return [message for _, message in guard.file_findings(relative, source, True) if "differ only by" in message]


def test_a_plural_sibling_is_refused():
    (finding,) = sibling("mod account;\nmod accounts;\n")
    assert "modules `account` and `accounts`" in finding
    assert finding.startswith("src/lib.rs:2:")


def test_a_prefixed_or_suffixed_sibling_is_refused():
    assert len(sibling("mod recovery;\nmod recovery_file;\n")) == 1
    assert len(sibling("mod connection;\nmod native_connection;\n")) == 1


def test_the_rule_reads_the_module_tree_not_file_names():
    # Gated declarations count; a name that only contains the other does not.
    assert len(sibling('#[cfg(feature = "x")]\npub mod metric;\nmod metrics;\n')) == 1
    assert sibling("mod cors;\nmod csrf;\nmod session;\nmod sessions_log_x;\n") == []
    assert sibling("mod provider;\nmod a {\n    mod providers;\n}\n") == []


def test_siblings_inside_an_inline_module_are_judged():
    (finding,) = sibling("pub mod a {\n    mod key;\n    mod keys;\n}\n")
    assert "modules `key` and `keys`" in finding


def test_test_modules_are_exempt():
    assert sibling("mod lease;\nmod lease_tests;\n#[cfg(test)]\nmod lease_fixtures;\n") == []
    assert sibling("mod tokens;\nmod tokens_narrow;\n", relative="crates/x/src/schema/tests.rs") == []
    assert sibling("mod tokens;\nmod tokens_narrow;\n", relative="crates/x/src/schema/tests/entities.rs") == []
    assert sibling("#![cfg(test)]\nmod tokens;\nmod tokens_narrow;\n", relative="crates/x/src/schema/x.rs") == []


def test_an_allowed_pair_passes(monkeypatch):
    monkeypatch.setitem(guard.ALLOWED_PAIRS, ("src/lib.rs", "metrics", "metrics_auth"), "related by design")
    assert sibling("pub mod metrics;\npub mod metrics_auth;\n") == []


def test_allowed_pairs_name_live_pairs(tmp_path):
    for (declaring, one, other), reason in guard.ALLOWED_PAIRS.items():
        assert reason.strip(), (declaring, one, other)
    (tmp_path / "src").mkdir()
    (tmp_path / "src/lib.rs").write_text("mod metrics;\nmod metrics_auth;\n")
    assert guard.allowed_pair_exists(tmp_path, "src/lib.rs", "metrics", "metrics_auth")
    assert not guard.allowed_pair_exists(tmp_path, "src/lib.rs", "metrics", "metrics_x")
    assert not guard.allowed_pair_exists(tmp_path, "src/gone.rs", "metrics", "metrics_auth")


def repository(tmp_path, lib):
    import subprocess

    crate = tmp_path / "crates" / "aster_forge_x"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text('[package]\nname = "aster_forge_x"\n')
    (crate / "src" / "lib.rs").write_text(lib)
    subprocess.run(["git", "init", "-q"], cwd=tmp_path, check=True)
    subprocess.run(["git", "add", "-A"], cwd=tmp_path, check=True)
    return tmp_path


def test_a_pending_re_export_is_a_note_and_a_stale_entry_fails(tmp_path, monkeypatch, capsys):
    root = repository(tmp_path, "pub use aster_forge_cache::GcraLimitConfig;\n")
    entries = {("crates/aster_forge_x/src/lib.rs", "GcraLimitConfig"): 615}
    monkeypatch.setattr(guard, "PENDING_REEXPORTS", entries)
    monkeypatch.setattr(guard, "ALLOWED_PAIRS", {})
    assert guard.main(["--root", str(root)]) == 0
    assert "(pending #615)" in capsys.readouterr().out

    (root / "crates/aster_forge_x/src/lib.rs").write_text("use aster_forge_cache::GcraLimitConfig;\n")
    assert guard.main(["--root", str(root)]) == 1
    assert "no longer re-exported; remove the entry (#615)" in capsys.readouterr().err


def test_an_unlisted_cross_crate_re_export_fails(tmp_path, monkeypatch, capsys):
    root = repository(tmp_path, "pub use aster_forge_cache::GcraLimitConfig;\n")
    monkeypatch.setattr(guard, "PENDING_REEXPORTS", {})
    monkeypatch.setattr(guard, "ALLOWED_PAIRS", {})
    assert guard.main(["--root", str(root)]) == 1
    assert "belongs to `aster_forge_cache`" in capsys.readouterr().err


def test_pending_re_exports_only_name_open_issues():
    assert set(guard.PENDING_REEXPORTS.values()) <= {611, 615}
