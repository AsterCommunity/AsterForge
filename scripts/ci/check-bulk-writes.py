#!/usr/bin/env python3
"""Writes to several rows in `aster_forge_auth` go through `aster_forge_db::lock::KeyOrdered` (#543).

A `delete_many()` or `update_many()` locks rows in whatever order its plan visits them, and on
`MySQL` a predicate over a small table can become a scan that locks every row it passes. The auth
stores lock in key order everywhere else (an account before its rows, rows by primary key), so
such a write can deadlock with them. `KeyOrdered` reads the keys, then writes one full primary
key at a time in key order.

This guard reads the non-test code of `crates/aster_forge_auth/src` from its tree-sitter syntax
tree and fails every call of a method named `delete_many` or `update_many` outside:

- EXEMPT: functions that write exactly one row by its full primary key under a lock the caller
  already holds, or that are otherwise allowed, each with its reason. A store keeps such writes
  in one named helper rather than scattered.
- PENDING: functions not yet converted (#543's second PR). The table only shrinks.

Both tables name `(file, function)`; an entry whose function no longer calls either method fails,
so a converted or removed function leaves the table in the same PR. Test code is exempt: files
named `tests.rs` or `*_tests.rs`, files under a `tests/` directory of `src/`, files with
`#![cfg(test)]`, and items under a test-only attribute.

    uv run --locked scripts/ci/check-bulk-writes.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

from rust_syntax import (
    UnparsableSource,
    descendants,
    is_test_file,
    is_test_item,
    line,
    name_of,
    parse_checked,
    text,
)

SCANNED = "crates/aster_forge_auth/src/"
METHODS = frozenset({"delete_many", "update_many"})

# One row by its full primary key under a lock the caller holds, or another allowed write.
EXEMPT: dict[tuple[str, str], str] = {
    (
        "crates/aster_forge_auth/src/accounts/rows/import.rs",
        "empty",
    ): "the account import's reset empties the whole table at migration time, with one writer (#543 Q6)",
}

# Not yet converted to `KeyOrdered` or moved into an exempt helper (#543, second PR). Only shrinks.
PENDING: frozenset[tuple[str, str]] = frozenset(
    (SCANNED + file, function)
    for file, function in (
        ("accounts/holds.rs", "hold"),
        ("accounts/holds.rs", "delete_batch"),
        ("accounts/rows.rs", "set_session_version"),
        ("accounts/rows.rs", "replace_hash"),
        ("credentials/login_backoff.rs", "record_success"),
        ("mfa/store.rs", "delete_account_in"),
        ("mfa/store/recovery.rs", "replace_recovery_codes_in"),
        ("mfa/store/recovery.rs", "use_recovery_code_in"),
        ("mfa/store/totp.rs", "stage_totp_in"),
        ("mfa/store/totp.rs", "confirm_totp_in"),
        ("mfa/store/totp.rs", "verify_totp_in"),
        ("sessions.rs", "revoke_in"),
        ("sessions/bearer.rs", "rotate_bearer_in"),
        ("sessions/bearer.rs", "revoke_bearer_in"),
        ("sessions/bearer.rs", "revoke_beyond"),
        ("sessions/cleanup.rs", "delete_batch"),
        ("sessions/pending.rs", "start"),
        ("sessions/refresh.rs", "refresh_locked"),
        ("sessions/refresh.rs", "rotate"),
        ("sessions/rows.rs", "revoke_live"),
        ("sign_in.rs", "complete"),
        ("verification/cleanup.rs", "delete_fenced"),
        ("verification/cooldown.rs", "delete_rows"),
        ("verification/cooldown.rs", "delete_account_in"),
        ("verification/cooldown/take.rs", "try_take_in"),
        ("verification/store.rs", "write_issue"),
        ("verification/store/code.rs", "consume_code_in"),
        ("verification/store/link.rs", "consume_link_in"),
        ("verification/store/link.rs", "shorten_expiry"),
        ("verification/store/upkeep.rs", "revoke_in"),
        ("verification/store/upkeep.rs", "delete_account_in"),
    )
)


def is_test_module_file(relative: str, tree) -> bool:
    """`tests.rs`, `*_tests.rs`, a file under a `tests/` directory, or one with `#![cfg(test)]`."""
    path = Path(relative)
    return path.stem == "tests" or path.stem.endswith("_tests") or "tests" in path.parts[:-1] or is_test_file(tree)


def called_method(call) -> str | None:
    """The method or associated function a call names: `x.delete_many()`,
    `Entity::delete_many()` and `x.delete_many::<T>()` all name `delete_many`."""
    function = call.child_by_field_name("function")
    if function is not None and function.type == "generic_function":
        function = function.child_by_field_name("function")
    if function is None:
        return None
    field = {"field_expression": "field", "scoped_identifier": "name"}.get(function.type)
    named = function.child_by_field_name(field) if field else None
    return text(named) if named is not None else None


def in_test_item(node) -> bool:
    parent = node.parent
    while parent is not None:
        if is_test_item(parent):
            return True
        parent = parent.parent
    return False


def enclosing_function(node) -> str:
    """The innermost function around `node`, or `<module>` outside every function."""
    parent = node.parent
    while parent is not None:
        if parent.type == "function_item":
            return name_of(parent)
        parent = parent.parent
    return "<module>"


def bulk_writes(relative: str, source: str) -> list[tuple[str, int, str]]:
    """`(function, line, method)` for each bulk write in non-test code, in source order."""
    tree = parse_checked(relative, source)
    if is_test_module_file(relative, tree):
        return []
    found = []
    for call in descendants(tree.root_node, "call_expression"):
        method = called_method(call)
        if method in METHODS and not in_test_item(call):
            found.append((enclosing_function(call), line(call), method))
    return found


def findings(files: dict[str, str]) -> list[str]:
    """Every bulk write outside EXEMPT and PENDING, and every entry that no longer matches one."""
    errors = []
    seen: set[tuple[str, str]] = set()
    for relative in sorted(files):
        if not relative.startswith(SCANNED):
            continue
        for function, number, method in bulk_writes(relative, files[relative]):
            key = (relative, function)
            seen.add(key)
            if key in EXEMPT or key in PENDING:
                continue
            errors.append(
                f"{relative}:{number}: `{method}()` in `{function}`; write several rows with "
                "aster_forge_db::lock::KeyOrdered, or keep a one-row write by the full primary key "
                "under a held lock in a helper listed in EXEMPT with its reason"
            )
    for table, entries in (("EXEMPT", EXEMPT), ("PENDING", PENDING)):
        for relative, function in sorted(entries):
            if (relative, function) not in seen:
                errors.append(
                    f"{table} lists `{function}` in {relative}, which writes no rows with "
                    "`delete_many()` or `update_many()`: remove the entry"
                )
    return errors


def tracked_rust_files(root: Path) -> dict[str, str]:
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", f"{SCANNED}*.rs"],
        cwd=root,
        capture_output=True,
        check=True,
    ).stdout.decode()
    return {
        path: (root / path).read_text(encoding="utf-8")
        for path in listed.split("\0")
        if path and (root / path).is_file()
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    arguments = parser.parse_args()
    try:
        errors = findings(tracked_rust_files(arguments.root))
    except UnparsableSource as error:
        print(error)
        return 1
    if errors:
        print("Bulk writes in aster_forge_auth outside aster_forge_db::lock::KeyOrdered (#543):")
        print("\n".join(errors))
        return 1
    print(f"bulk writes: {len(EXEMPT)} exempt, {len(PENDING)} pending conversion (#543)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
