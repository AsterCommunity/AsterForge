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
    assert guard.errors({"a.rs": LIMIT, "b.rs": 1}) == []
    (error,) = guard.errors({"a.rs": LIMIT + 1, "b.rs": LIMIT})
    assert error.startswith(f"a.rs: {LIMIT + 1} lines, over the {LIMIT}-line limit; split it (#303")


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


def test_main_reports_every_file_over_the_limit(tmp_path, capsys):
    git_repository(tmp_path, {"a.rs": "x\n" * (LIMIT + 2), "b.rs": "x\n", "c.rs": "x\n" * (LIMIT + 1)})
    assert guard.main(["--root", str(tmp_path)]) == 1
    stderr = capsys.readouterr().err
    assert f"a.rs: {LIMIT + 2} lines, over the {LIMIT}-line limit" in stderr
    assert f"c.rs: {LIMIT + 1} lines" in stderr
    assert "2 file length problem(s)" in stderr
    clean = tmp_path / "clean"
    git_repository(clean, {"a.rs": "x\n" * LIMIT})
    assert guard.main(["--root", str(clean)]) == 0
    assert f"file length: 1 Rust files within {LIMIT} lines" in capsys.readouterr().out


def test_the_repository_passes():
    assert guard.errors(guard.tracked_lengths(HERE.parents[1])) == []
