import importlib.util
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

spec = importlib.util.spec_from_file_location("check_public_paths", HERE / "check-public-paths.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def findings(source, root=True):
    return guard.file_findings("src/lib.rs", source, root)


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


def test_doc_hidden_modules_are_exempt():
    assert findings("#[doc(hidden)]\npub mod support;\npub use support::Hook;\n") == []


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
    assert finding == "crates/aster_forge_x/src/a/mod.rs: `mod.rs`; use `a.rs` next to `a/`"
