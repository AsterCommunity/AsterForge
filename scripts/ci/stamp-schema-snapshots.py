#!/usr/bin/env python3
"""Mark the schema snapshots of the crates a release publishes as released (#169).

For each crate in `release-plan.json`'s `publish_order` that has a `schema/` directory, every
snapshot (`schema/<backend>/<table>.sql`, written by aster_forge_db_migration's
`test_support::assert_schema_snapshot`) gets each entry marked `(released)` and its released schema
set to its current schema. From then on `assert_schema_snapshot` fails when a released entry changes
the schema it shipped, and a schema change needs a new entry. Text only: no database, no build.

    stamp-schema-snapshots.py [--plan release-plan.json] [--manifest-path Cargo.toml]
    stamp-schema-snapshots.py --snapshot PATH...   stamp these files (aster_forge_db_migration's tests)

The release-PR workflow runs it after `forge-release prepare` and commits the result.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

ENTRY = "-- entry "
RELEASED_MARK = " (released)"
RELEASED = "-- released schema"
CURRENT = "-- current schema"


def stamp(text: str) -> str:
    """The snapshot with every entry released and the released schema equal to the current one."""
    header: list[str] = []
    entries: list[str] = []
    current: list[str] | None = None
    section = "header"
    for line in text.splitlines():
        if line.startswith(ENTRY):
            if section != "header":
                raise ValueError(f"entry after the schema: {line}")
            entries.append(line.removesuffix(RELEASED_MARK))
        elif line == RELEASED:
            section = "released"
        elif line == CURRENT:
            section = "current"
            current = []
        elif section == "current":
            current.append(line)
        elif section == "header":
            header.append(line)
    if current is None:
        raise ValueError(f"no `{CURRENT}` section")
    if not entries:
        raise ValueError("no entry")
    lines = [*header, *(entry + RELEASED_MARK for entry in entries), RELEASED, *current, CURRENT, *current]
    return "\n".join(lines) + "\n"


def published(plan: dict) -> list[str]:
    return [crate["name"] for crate in plan["plan"]["publish_order"]]


def crate_directories(manifest_path: str | None) -> dict[str, Path]:
    command = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    if manifest_path:
        command += ["--manifest-path", manifest_path]
    metadata = json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)
    members = set(metadata["workspace_members"])
    return {p["name"]: Path(p["manifest_path"]).parent for p in metadata["packages"] if p["id"] in members}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--plan", default="release-plan.json")
    parser.add_argument("--manifest-path")
    parser.add_argument("--snapshot", nargs="+", type=Path, help="stamp these files only")
    args = parser.parse_args(argv)
    if args.snapshot:
        snapshots = args.snapshot
    else:
        plan = json.loads(Path(args.plan).read_text())
        directories = crate_directories(args.manifest_path)
        snapshots = [
            snapshot
            for name in published(plan)
            for snapshot in sorted((directories[name] / "schema").glob("*/*.sql"))
        ]
    stamped = 0
    for snapshot in snapshots:
        text = snapshot.read_text()
        new = stamp(text)
        if new != text:
            snapshot.write_text(new)
            stamped += 1
            print(f"stamped {snapshot}")
    print(f"{stamped} schema snapshot(s) stamped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
