import importlib.util
import subprocess
import textwrap
from pathlib import Path

import pytest
from rust_syntax import UnparsableSource

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_bind_limits", HERE / "check-bind-limits.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

LIMITED = """
    /// The widest batch a store writes by hand.
    pub(crate) const ROW_CAP: usize = 65_535;

    pub(crate) fn cut(rows: Vec<u8>) -> Vec<u8> {
        rows.into_iter().take(32_766).collect()
    }
"""


def sites(source, path="crates/x/src/store.rs"):
    return guard.literal_sites(path, textwrap.dedent(source))[0]


# ---------------------------------------------------------------------------
# Syntax


def test_the_limit_literals_fail_on_both_spellings():
    found = sites(LIMITED)
    assert [guard.literal_error("crates/x/src/store.rs", literal) for literal in found] == [
        "crates/x/src/store.rs:3: `65_535` is a backend bind limit (SQLite 32,766, PostgreSQL/MySQL 65,535) "
        "outside bind_limit.rs; " + guard.HOW,
        "crates/x/src/store.rs:6: `32_766` is a backend bind limit (SQLite 32,766, PostgreSQL/MySQL 65,535) "
        "outside bind_limit.rs; " + guard.HOW,
    ]


def test_a_literal_reports_the_const_or_function_it_sits_in():
    found = sites(LIMITED)
    assert [guard.binding(literal) for literal in found] == ["ROW_CAP", "cut"]


def test_comments_strings_and_other_numbers_pass():
    source = """
        // 65535 in a comment, and in a doc comment too: 32_766.
        /// The port 65535 is u16's span.
        fn f(input: &str) -> usize {
            let port = "65535";
            let big = 999usize;
            let widest = u16::MAX as usize;
            input.len() + big + widest
        }
    """
    assert sites(source) == []


def test_test_only_code_is_skipped():
    source = """
        #[cfg(test)]
        mod tests {
            const M: usize = 65_535;
        }
    """
    assert sites(source) == []
    assert sites("//! Doc.\n#![cfg(test)]\nconst M: usize = 65_535;\n") == []


# ---------------------------------------------------------------------------
# Repository


def git_repository(root, files):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(textwrap.dedent(text))
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    subprocess.run(["git", "add", "."], cwd=root, check=True)


def test_scans_tracked_files_skips_the_owner_and_tests_and_checks_the_exempt_table(tmp_path, monkeypatch):
    git_repository(
        tmp_path,
        {
            "crates/aster_forge_db/src/bind_limit.rs": "pub const MAX: usize = 65_535;\n",
            "crates/a/src/store.rs": LIMITED,
            "crates/a/src/store_tests.rs": "const T: usize = 65_535;\n",
            "crates/a/src/store/batch.rs": "const T: usize = 65_535;\n",
            "crates/b/src/caps.rs": "pub(crate) const DETAILS_MAX_BYTES: usize = 65_535;\n",
        },
    )
    # `batch.rs` is test-only: a test-only `mod batch;` in store.rs declares it.
    (tmp_path / "crates/a/src/store.rs").write_text(LIMITED + "\n#[cfg(test)]\nmod batch;\n")
    monkeypatch.setattr(
        guard,
        "EXEMPT",
        {("crates/b/src/caps.rs", "DETAILS_MAX_BYTES"): "a value-size cap, not a row count"},
    )
    errors, seen, scanned = guard.repository_errors(tmp_path)
    # The unsigned store literals fail; the owner file, the `_tests.rs` file and the test-only
    # `batch.rs` never count; the signed site passes but was seen.
    assert errors == [
        guard.literal_error("crates/a/src/store.rs", literal) for literal in sites(LIMITED, "crates/a/src/store.rs")
    ]
    assert seen == {
        ("crates/a/src/store.rs", "ROW_CAP"),
        ("crates/a/src/store.rs", "cut"),
        ("crates/b/src/caps.rs", "DETAILS_MAX_BYTES"),
    }
    assert scanned == 2

    # A stale EXEMPT entry fails: the table only shrinks.
    monkeypatch.setattr(
        guard,
        "EXEMPT",
        {
            ("crates/b/src/caps.rs", "DETAILS_MAX_BYTES"): "a value-size cap, not a row count",
            ("crates/c/src/none.rs", "GHOST"): "removed with its enum",
        },
    )
    errors, _seen, _scanned = guard.repository_errors(tmp_path)
    assert errors == [
        *[guard.literal_error("crates/a/src/store.rs", literal) for literal in sites(LIMITED, "crates/a/src/store.rs")],
        "crates/c/src/none.rs: stale EXEMPT entry `GHOST`; remove it (the table only shrinks)",
    ]


def test_a_file_the_grammar_does_not_parse_fails(tmp_path):
    git_repository(tmp_path, {"crates/a/src/broken.rs": "fn ok() {}\nstruct S { a: u8 \nfn broken( {}\n"})
    with pytest.raises(UnparsableSource):
        guard.repository_errors(tmp_path)
