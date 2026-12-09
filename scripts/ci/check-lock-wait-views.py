#!/usr/bin/env python3
"""Lock-wait views only in the shared probe (#270).

`aster_forge_db::testing::lock_wait` is the one place that observes lock waits in tests. On `MySQL` it reads
`performance_schema.data_lock_waits` and `metadata_locks` (PENDING), joined through
`performance_schema.threads.PROCESSLIST_ID`. It never reads `information_schema.innodb_trx`, nor
`sys.innodb_lock_waits`, which joins it: `InnoDB` serves that table from a cache refreshed only when
its last read is more than 100 ms old, so a probe polling faster keeps seeing its first snapshot and
misses a wait that starts later. A hand-written probe elsewhere brought that bug back once; this
guard fails any tracked `.rs` file outside the module that names `innodb_trx`, `innodb_lock_waits`
or `data_lock_waits` (in any case), so a test uses the module instead.

    uv run --locked scripts/ci/check-lock-wait-views.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

# The views only the probe may name.
VIEWS = re.compile(r"\b(innodb_trx|innodb_lock_waits|data_lock_waits)\b", re.IGNORECASE)

# The probe: `src/testing/lock_wait.rs` and its submodules.
PROBE_FILE = "crates/aster_forge_db/src/testing/lock_wait.rs"
PROBE_DIRECTORY = "crates/aster_forge_db/src/testing/lock_wait/"


def in_probe(path: str) -> bool:
    return path == PROBE_FILE or path.startswith(PROBE_DIRECTORY)


def violations(files: dict[str, str]) -> list[str]:
    """`path:line: view` for every forbidden view named outside the probe, in path order."""
    found = []
    for path in sorted(files):
        if in_probe(path):
            continue
        for number, line in enumerate(files[path].splitlines(), start=1):
            for match in VIEWS.finditer(line):
                found.append(f"{path}:{number}: {match.group(1)}")
    return found


def tracked_rust_files(root: Path) -> dict[str, str]:
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs"],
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
    found = violations(tracked_rust_files(arguments.root))
    if found:
        print(
            "Lock-wait views outside aster_forge_db::testing::lock_wait (use its Session, is_waiting and "
            "wait_for_lock_waiter instead):"
        )
        print("\n".join(found))
        return 1
    print("lock-wait views: only aster_forge_db::testing::lock_wait names them")
    return 0


if __name__ == "__main__":
    sys.exit(main())
