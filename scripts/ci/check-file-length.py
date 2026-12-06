#!/usr/bin/env python3
"""Limit every tracked Rust file to 1000 lines, counting the whole file (#303).

A long file is hard to review, and clippy has no per-file limit (`too_many_lines` counts per
function), so the rule is a CI guard. Once a source file goes over the limit, its inline
`#[cfg(test)] mod tests` moves to `x/tests.rs`; production code over the limit on its own is
split into private submodules by responsibility, re-exported from the parent so public paths
stay; an integration test file is split into submodules of the same target (`tests/foo.rs`
declares `#[path = "foo/group.rs"] mod group;`: a test target's root resolves `mod group;` next to
itself, not in `tests/foo/`).

`EXCEPTIONS` holds the files that were over the limit when the guard came in, each with its
line count then. The guard fails on a new file over the limit, an excepted file that grew past
its recorded count, and an exception for a file that is no longer over the limit or no longer
exists: the list only shrinks.

    uv run --locked scripts/ci/check-file-length.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

LIMIT = 1000
SCRIPT = "scripts/ci/check-file-length.py"
HOW = 'split it (#303, root AGENTS.md "Rust Conventions")'

# Files over the limit when the guard came in (#303), `path` -> its line count then. TODO(#303):
# the split removes every entry. Never add one: split the file. A file may shrink below its
# count; delete its entry once it is at most LIMIT lines.
EXCEPTIONS: dict[str, int] = {
    "crates/aster_forge_audit/src/store/mod.rs": 1135,
    "crates/aster_forge_audit/tests/audit_table.rs": 2365,
    "crates/aster_forge_audit/tests/writer.rs": 1019,
    "crates/aster_forge_auth/src/credentials/tests.rs": 1013,
    "crates/aster_forge_auth/tests/cooldown.rs": 1252,
    "crates/aster_forge_auth/tests/login_backoff_support/mod.rs": 1079,
    "crates/aster_forge_auth/tests/mfa.rs": 2340,
    "crates/aster_forge_auth/tests/verification.rs": 1503,
    "crates/aster_forge_cache/src/redis_cache.rs": 3416,
    "crates/aster_forge_cloud_files/core/src/content_storage.rs": 1160,
    "crates/aster_forge_cloud_files/core/src/hydration.rs": 1113,
    "crates/aster_forge_cloud_files/core/src/mutation.rs": 1072,
    "crates/aster_forge_cloud_files/core/src/upload.rs": 1092,
    "crates/aster_forge_cloud_files/core/tests/contract_hydration.rs": 1238,
    "crates/aster_forge_cloud_files/core/tests/contract_mutation_runner.rs": 1338,
    "crates/aster_forge_cloud_files/core/tests/contract_upload_recovery.rs": 1058,
    "crates/aster_forge_cloud_files/core/tests/contract_upload_runner.rs": 1362,
    "crates/aster_forge_cloud_files/core/tests/support/content_storage.rs": 1173,
    "crates/aster_forge_cloud_files/linux/examples/memory_cloud_drive/namespace_tests.rs": 1013,
    "crates/aster_forge_cloud_files/linux/src/native.rs": 1332,
    "crates/aster_forge_cloud_files/linux/src/writeback.rs": 2553,
    "crates/aster_forge_cloud_files/linux/tests/create_contract.rs": 1287,
    "crates/aster_forge_cloud_files/linux/tests/writeback_contract.rs": 1037,
    "crates/aster_forge_cloud_files/windows/src/connection.rs": 2176,
    "crates/aster_forge_cloud_files/windows/src/native_connection.rs": 2083,
    "crates/aster_forge_cloud_files/windows/tests/connection_contract.rs": 1551,
    "crates/aster_forge_config/src/generated_secrets/tests.rs": 1087,
    "crates/aster_forge_config/src/notification/tests.rs": 1296,
    "crates/aster_forge_config/tests/system_config_table.rs": 1501,
    "crates/aster_forge_db/src/connection.rs": 1553,
    "crates/aster_forge_db/src/schema.rs": 1280,
    "crates/aster_forge_db/src/transaction.rs": 1050,
    "crates/aster_forge_external_auth/src/store/tests/flows.rs": 1205,
    "crates/aster_forge_mail/src/outbox.rs": 1140,
    "crates/aster_forge_mail/src/store/mod.rs": 1005,
    "crates/aster_forge_mail/tests/mail_outbox_table.rs": 2949,
    "crates/aster_forge_middleware/src/actix/rate_limit.rs": 1214,
    "crates/aster_forge_runtime/src/component.rs": 1297,
    "crates/aster_forge_runtime/src/health.rs": 1393,
    "crates/aster_forge_runtime/tests/buffered_lifecycle.rs": 1309,
    "crates/aster_forge_tasks/src/consumer.rs": 1432,
    "crates/aster_forge_tasks/src/store/tests.rs": 1005,
    "crates/aster_forge_tasks/tests/scheduled_task_table.rs": 1300,
    "crates/aster_forge_webdav/src/capability.rs": 1684,
    "crates/aster_forge_webdav/src/deltav.rs": 1126,
    "crates/aster_forge_webdav/src/extension.rs": 1016,
    "crates/aster_forge_webdav/src/mutation.rs": 1246,
    "crates/aster_forge_webdav/src/property.rs": 1265,
    "crates/aster_forge_webdav/src/response.rs": 1143,
    "crates/aster_forge_webdav/tests/capability.rs": 1568,
    "crates/aster_forge_webdav/tests/deltav.rs": 1449,
    "crates/aster_forge_webdav/tests/property.rs": 1473,
    "crates/aster_forge_webdav/tests/response.rs": 1356,
    "crates/aster_forge_xml/src/document.rs": 1350,
}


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


def errors(lengths: dict[str, int], exceptions: dict[str, int]) -> list[str]:
    """Files over the limit without an exception, excepted files that grew, stale exceptions."""
    found = []
    for name, lines in sorted(lengths.items()):
        allowed = exceptions.get(name)
        if lines <= LIMIT:
            continue
        if allowed is None:
            found.append(f"{name}: {lines} lines, over the {LIMIT}-line limit; {HOW}")
        elif lines > allowed:
            found.append(f"{name}: grew from {allowed} to {lines} lines while over the {LIMIT}-line limit; {HOW}")
    for name, allowed in sorted(exceptions.items()):
        lines = lengths.get(name)
        if lines is None:
            found.append(
                f"{name}: excepted ({allowed} lines) but no longer tracked; delete it from EXCEPTIONS in {SCRIPT}"
            )
        elif lines <= LIMIT:
            found.append(
                f"{name}: excepted ({allowed} lines) but now {lines} lines, within the limit; delete it from "
                f"EXCEPTIONS in {SCRIPT} (the list only shrinks)"
            )
    return found


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    lengths = tracked_lengths(args.root)
    problems = errors(lengths, EXCEPTIONS)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        print(f"{len(problems)} file length problem(s); the limit is {LIMIT} lines (#303)", file=sys.stderr)
        return 1
    within = len(lengths) - len(EXCEPTIONS)
    print(
        f"file length: {within} of {len(lengths)} Rust files within {LIMIT} lines ({len(EXCEPTIONS)} TODO exceptions left)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
