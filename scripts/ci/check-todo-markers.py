#!/usr/bin/env python3
"""Every pre-1.0 compatibility path carries a `TODO(1.0)` marker that says when it goes (#399).

A compatibility path is code that exists only to accept data, formats, configuration or product
schemas from before the stable API: the legacy table imports, the `legacy:` idempotency keys, a
serde alias for an old field or wire name, a deprecated function kept for existing callers. 1.0
removes them, or decides to keep them, in one sweep, so each is marked where it lives:

    TODO(1.0): <what this keeps compatible and why>; remove when <condition> (#<issue>)

This guard reads the comments of the tracked `.rs` and `.toml` files from their tree-sitter
syntax trees (the same reader as the `FIXME(TLS)` list in `check-db-tls-selection.py`), lists
every marker, and fails one without a "remove when" clause or an issue reference, and any other
spelling of the tag (`TODO(v1.0.0)`, `TODO(1.0.0)`), which a search for the sweep would miss.

    uv run --locked scripts/ci/check-todo-markers.py
"""

from __future__ import annotations

import importlib.util
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent

_spec = importlib.util.spec_from_file_location("check_db_tls_selection", HERE / "check-db-tls-selection.py")
_markers = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_markers)

TAG = "TODO(1.0)"
ISSUE = re.compile(r"#\d+")
# Any other spelling of a 1.0 TODO: `TODO(v1.0.0)`, `TODO(1.0.0)`, `TODO(v1)`.
OTHER_SPELLING = re.compile(r"TODO\((?!1\.0\))v?1(\.0)*\)")


def marker_errors(markers: list) -> list[str]:
    """Each `TODO(1.0)` must say when it goes and which issue tracks it."""
    errors = []
    for marker in markers:
        problems = []
        if "remove when" not in marker.text:
            problems.append('a "remove when" clause')
        if not ISSUE.search(marker.text):
            problems.append("an issue reference")
        if problems:
            errors.append(
                f"{marker.path}:{marker.line}: {TAG} without {' or '.join(problems)}; write "
                f"`{TAG}: <what this keeps compatible and why>; remove when <condition> (#<issue>)`"
            )
    return errors


def spelling_errors(path: str, source: str) -> list[str]:
    """Other spellings of the tag, anywhere in the file."""
    return [
        f"{path}:{number}: `{match.group(0)}` is spelled `{TAG}`"
        for number, line in enumerate(source.splitlines(), start=1)
        for match in OTHER_SPELLING.finditer(line)
    ]


def tracked_sources(root: Path) -> list[str]:
    files = subprocess.run(
        ["git", "ls-files", "-z", *(f"*{suffix}" for suffix in _markers.FIXME_SUFFIXES)],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    return sorted(filter(None, files))


def main() -> int:
    markers = _markers.tracked_fixmes(ROOT, TAG)
    for marker in markers:
        print(f"{TAG} {marker.path}:{marker.line}: {marker.text.removeprefix(TAG).lstrip(': ')}")
    errors = marker_errors(markers)
    for name in tracked_sources(ROOT):
        errors += spelling_errors(name, (ROOT / name).read_text(encoding="utf-8", errors="replace"))
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} {TAG} problem(s)", file=sys.stderr)
        return 1
    print(f"{TAG}: {len(markers)} pre-1.0 compatibility paths, each with its removal condition")
    return 0


if __name__ == "__main__":
    sys.exit(main())
