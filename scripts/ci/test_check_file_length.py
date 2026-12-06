import importlib.util
import subprocess
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("check_file_length", HERE / "check-file-length.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

LIMIT = guard.LIMIT


@pytest.mark.parametrize(
    ("text", "lines"),
    [
        ("", 0),
        ("a", 1),
        ("a\n", 1),
        ("a\nb", 2),
        ("a\nb\n", 2),
        ("\n\n", 2),
        ("a\r\nb\r\n", 2),
        # Form feed, NEL and the Unicode separators inside a literal start no line.
        ('let s = "a\x0cb\x85c\u2028d";\n', 1),
    ],
)
def test_lines_are_counted_with_or_without_a_final_newline(text, lines):
    assert guard.line_count(text) == lines


def test_files_at_the_limit_pass_and_one_line_more_fails():
    assert guard.errors({"a.rs": LIMIT}, {}) == []
    (error,) = guard.errors({"a.rs": LIMIT + 1}, {})
    assert error.startswith(f"a.rs: {LIMIT + 1} lines, over the {LIMIT}-line limit; split it (#303")


def test_an_excepted_file_may_stay_or_shrink_but_not_grow():
    exceptions = {"big.rs": LIMIT + 50}
    assert guard.errors({"big.rs": LIMIT + 50}, exceptions) == []
    assert guard.errors({"big.rs": LIMIT + 10}, exceptions) == []
    (error,) = guard.errors({"big.rs": LIMIT + 51}, exceptions)
    assert f"big.rs: grew from {LIMIT + 50} to {LIMIT + 51} lines" in error


def test_exceptions_only_shrink():
    exceptions = {"split.rs": LIMIT + 1, "gone.rs": LIMIT + 1, "kept.rs": LIMIT + 1}
    found = guard.errors({"split.rs": LIMIT, "kept.rs": LIMIT + 1}, exceptions)
    assert found == [
        f"gone.rs: excepted ({LIMIT + 1} lines) but no longer tracked; delete it from EXCEPTIONS in {guard.SCRIPT}",
        f"split.rs: excepted ({LIMIT + 1} lines) but now {LIMIT} lines, within the limit; delete it from "
        f"EXCEPTIONS in {guard.SCRIPT} (the list only shrinks)",
    ]


def git_repository(root, files):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text)
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    subprocess.run(
        ["git", "add", "--", *[name for name in files if not name.startswith("untracked")]], cwd=root, check=True
    )


def test_every_tracked_rust_file_counts_and_nothing_else(tmp_path):
    git_repository(
        tmp_path,
        {
            "crates/a/src/lib.rs": "fn a() {}\n" * (LIMIT + 1),
            "templates/t/src/main.rs": "fn t() {}\n" * 3,
            "crates/a/README.md": "x\n" * (LIMIT + 5),
            "untracked/big.rs": "fn u() {}\n" * (LIMIT + 5),
        },
    )
    assert guard.tracked_lengths(tmp_path) == {"crates/a/src/lib.rs": LIMIT + 1, "templates/t/src/main.rs": 3}


def test_main_reports_and_counts_exceptions(tmp_path, monkeypatch, capsys):
    git_repository(tmp_path, {"a.rs": "x\n" * (LIMIT + 2), "b.rs": "x\n"})
    monkeypatch.setattr(guard, "EXCEPTIONS", {})
    assert guard.main(["--root", str(tmp_path)]) == 1
    assert f"a.rs: {LIMIT + 2} lines, over the {LIMIT}-line limit" in capsys.readouterr().err
    monkeypatch.setattr(guard, "EXCEPTIONS", {"a.rs": LIMIT + 2})
    assert guard.main(["--root", str(tmp_path)]) == 0
    assert f"1 of 2 Rust files within {LIMIT} lines (1 TODO exceptions left)" in capsys.readouterr().out


@pytest.mark.parametrize(("path", "count"), sorted(guard.EXCEPTIONS.items()))
def test_every_exception_is_a_tracked_rust_file_over_the_limit_when_recorded(path, count):
    assert path.endswith(".rs")
    assert count > LIMIT


def test_the_repository_passes():
    assert guard.errors(guard.tracked_lengths(HERE.parents[1]), guard.EXCEPTIONS) == []
