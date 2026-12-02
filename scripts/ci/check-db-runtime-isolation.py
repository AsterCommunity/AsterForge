#!/usr/bin/env python3
"""Each `aster_forge_db` table feature works without the migration crate or a metrics backend.

A runtime-only consumer (a worker that only sends mail, a reader that only queries audit logs)
depends on `aster_forge_db` alone; the component that owns the schema runs the migrations. For
every table feature on its own, with the default TLS backend, the normal dependency tree must not
contain `aster_forge_db_migration` or `sea-orm-migration`, and the crate must build. The tree
must not contain `aster_forge_metrics` either: db owns its metrics hook and metrics implements it
(RFC 0001).
"""
import os
import subprocess
import sys

FEATURES = ["runtime-lease", "scheduled-task", "mail-outbox", "audit-log", "system-config"]
FORBIDDEN = ["aster_forge_db_migration", "sea-orm-migration", "aster_forge_metrics"]
BACKEND = "rustls"


def cargo(*args):
    result = subprocess.run(
        ["cargo", *args], text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=os.environ
    )
    if result.returncode:
        sys.exit(f"cargo {' '.join(args)} failed:\n{result.stdout}{result.stderr}")
    return result.stdout


def main():
    failures = []
    for feature in FEATURES:
        features = f"{BACKEND},{feature}"
        tree = cargo(
            "tree", "--locked", "-e", "normal", "-p", "aster_forge_db",
            "--no-default-features", "--features", features, "--prefix", "none",
        )
        crates = {line.split(" ")[0] for line in tree.splitlines() if line.strip()}
        leaked = sorted(set(FORBIDDEN) & crates)
        if leaked:
            failures.append(f"aster_forge_db --features {features} pulls in {leaked}")
        cargo("check", "--locked", "-p", "aster_forge_db", "--no-default-features", "--features", features)
        print(f"ok: aster_forge_db --features {features}")
    if failures:
        sys.exit("\n".join(failures))


if __name__ == "__main__":
    main()
