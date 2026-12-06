#!/usr/bin/env python3
"""Limit every tracked Rust file to 1000 lines, counting the whole file (#303).

A long file is hard to review, and clippy has no per-file limit (`too_many_lines` counts per
function), so the rule is a CI guard. Once a source file goes over the limit, its inline
`#[cfg(test)] mod tests` moves to `x/tests.rs`; production code over the limit on its own is
split into private submodules by responsibility, re-exported from the parent so public paths
stay; an integration test file is split into submodules of the same target (`tests/foo.rs`
declares `#[path = "foo/group.rs"] mod group;`: a test target's root resolves `mod group;` next to
itself, not in `tests/foo/`).

There are no exceptions: every file over the limit fails.

    uv run --locked scripts/ci/check-file-length.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

LIMIT = 1000
HOW = 'split it (#303, root AGENTS.md "Rust Conventions")'


def line_count(text: str) -> int:
    """The lines in a file as an editor numbers them: each LF ends one, and a last line without a
    final LF counts too. Other characters `str.splitlines` would split at (form feed, NEL, ...) can
    sit inside a Rust literal and start no line."""
    return text.count("\n") + (1 if text and not text.endswith("\n") else 0)


def tracked_lengths(root: Path) -> dict[str, int]:
    """Every tracked `.rs` file and its line count."""
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs"], cwd=root, check=True, capture_output=True, text=True
    ).stdout.split("\0")
    return {
        name: line_count((root / name).read_text(encoding="utf-8", errors="replace"))
        for name in sorted(filter(None, listed))
        if (root / name).is_file()
    }


def errors(lengths: dict[str, int]) -> list[str]:
    """One error per file over the limit."""
    return [
        f"{name}: {lines} lines, over the {LIMIT}-line limit; {HOW}"
        for name, lines in sorted(lengths.items())
        if lines > LIMIT
    ]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    lengths = tracked_lengths(args.root)
    problems = errors(lengths)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        print(f"{len(problems)} file length problem(s); the limit is {LIMIT} lines (#303)", file=sys.stderr)
        return 1
    print(f"file length: {len(lengths)} Rust files within {LIMIT} lines")
    return 0


if __name__ == "__main__":
    sys.exit(main())
