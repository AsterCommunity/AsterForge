#!/usr/bin/env python3
"""Each Forge table's store works without the migration crate or a metrics backend.

A runtime-only consumer (a worker that only sends mail, a reader that only queries audit logs)
depends on the store alone; the component that owns the schema runs the migrations. For every
store on its own (an `aster_forge_db` table feature with the default TLS backend, or a domain
crate's `store` feature), the normal dependency tree must not contain `aster_forge_db_migration`
or `sea-orm-migration`, and the crate must build. The tree must not contain `aster_forge_metrics`
either: db owns its metrics hook and metrics implements it (RFC 0001). A domain crate's `store`
must not select a database TLS backend either (no `rustls` or `native-tls` in its tree): the
product selects it once.
"""
import os
import subprocess
import sys

FEATURES = ["runtime-lease", "scheduled-task", "mail-outbox", "system-config"]
# Domain crates that own their table (RFC 0001), checked with `--features store` alone.
DOMAIN_CRATES = ["aster_forge_audit"]
FORBIDDEN = ["aster_forge_db_migration", "sea-orm-migration", "aster_forge_metrics"]
TLS = ["rustls", "native-tls"]
BACKEND = "rustls"


def cargo(*args):
    result = subprocess.run(
        ["cargo", *args], text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=os.environ
    )
    if result.returncode:
        sys.exit(f"cargo {' '.join(args)} failed:\n{result.stdout}{result.stderr}")
    return result.stdout


def check(package, features, forbidden):
    tree = cargo(
        "tree", "--locked", "-e", "normal", "-p", package,
        "--no-default-features", "--features", features, "--prefix", "none",
    )
    crates = {line.split(" ")[0] for line in tree.splitlines() if line.strip()}
    leaked = sorted(set(forbidden) & crates)
    cargo("check", "--locked", "-p", package, "--no-default-features", "--features", features)
    if leaked:
        return f"{package} --features {features} pulls in {leaked}"
    print(f"ok: {package} --features {features}")
    return None


def main():
    failures = [
        *(check("aster_forge_db", f"{BACKEND},{feature}", FORBIDDEN) for feature in FEATURES),
        *(check(package, "store", FORBIDDEN + TLS) for package in DOMAIN_CRATES),
    ]
    failures = [failure for failure in failures if failure]
    if failures:
        sys.exit("\n".join(failures))


if __name__ == "__main__":
    main()
