#!/usr/bin/env python3
"""Each Forge table's store works without the migration crate or a metrics backend.

A runtime-only consumer (a worker that only sends mail, a reader that only queries audit logs)
depends on the store alone; the component that owns the schema runs the migrations. For every
store on its own (a domain crate's `store` feature, and `aster_forge_db` itself with the default
TLS backend), the normal dependency tree must not contain `aster_forge_db_migration`
or `sea-orm-migration`, and the crate must build. The tree must not contain `aster_forge_metrics`
either: db owns its metrics hook and metrics implements it (RFC 0001). A domain crate's `store`
must not select a database TLS backend either: the product selects it once. Without a backend of
its own, its tree has no `rustls` or `native-tls` at all; a crate that needs another TLS backend
to build would be checked with that backend, and its manifest instead: no normal dependency on
the database crates may use default features or name a TLS feature. Nor does a domain crate's
`store` select a database backend (#293): its tree has no database driver, and `aster_forge_db`
alone, built without backend features, has none either.
"""

import json
import os
import subprocess
import sys

# Domain crates that own tables (RFC 0001), checked with `--features store` (or the crate's own
# `"store"` feature) plus each set of capabilities whose tables they own (every set is its own
# build: `""` is the store feature alone) and the non-database backend features the crate needs to
# build (empty: none).
DOMAIN_CRATES = {
    "aster_forge_audit": {"capabilities": [""], "backend": ""},
    "aster_forge_config": {"capabilities": [""], "backend": ""},
    # Its store feature is `accounts` (the account table and the lock-order witness), alone, with
    # the MFA tables of the `mfa` capability, with the verification token and cooldown tables of
    # the `verification` capability, and with the external sign-in's identity and flow tables of
    # the `external` capability (no provider driver: they need an HTTP client).
    "aster_forge_auth": {
        "store": "accounts",
        "capabilities": ["", "mfa", "verification", "external"],
        "backend": "",
    },
    # Builds without an SMTP TLS backend (#163), so its store alone reaches no TLS at all.
    "aster_forge_mail": {"capabilities": [""], "backend": ""},
    "aster_forge_runtime": {"capabilities": [""], "backend": ""},
    "aster_forge_tasks": {"capabilities": [""], "backend": ""},
}
# Dependencies through which a crate could select a database TLS backend.
DATABASE_CRATES = ["aster_forge_db", "aster_forge_db_migration", "sea-orm", "sea-orm-migration"]
FORBIDDEN = ["aster_forge_db_migration", "sea-orm-migration", "aster_forge_metrics"]
TLS = ["rustls", "native-tls"]
# The database drivers: the product selects them once, on aster_forge_db_migration or aster_forge_db.
DRIVERS = ["sqlx-sqlite", "sqlx-postgres", "sqlx-mysql", "libsqlite3-sys"]
# The default database TLS backend (RFC 0003).
BACKEND = "rustls-aws-lc-rs"


def cargo(*args):
    result = subprocess.run(["cargo", *args], text=True, capture_output=True, env=os.environ)
    if result.returncode:
        sys.exit(f"cargo {' '.join(args)} failed:\n{result.stdout}{result.stderr}")
    return result.stdout


def check(package, features, forbidden):
    tree = cargo(
        "tree",
        "--locked",
        "-e",
        "normal",
        "-p",
        package,
        "--no-default-features",
        "--features",
        features,
        "--prefix",
        "none",
    )
    crates = {line.split(" ")[0] for line in tree.splitlines() if line.strip()}
    leaked = sorted(set(forbidden) & crates)
    cargo("check", "--locked", "-p", package, "--no-default-features", "--features", features)
    if leaked:
        return f"{package} --features {features} pulls in {leaked}"
    print(f"ok: {package} --features {features}")
    return None


def database_tls_in_manifest(packages, package):
    """Normal dependencies of `package` that could select a database TLS backend."""
    manifest = next(candidate for candidate in packages if candidate["name"] == package)
    return [
        f"{package} -> {dependency['name']}"
        for dependency in manifest["dependencies"]
        if dependency["name"] in DATABASE_CRATES
        and dependency.get("kind") is None
        and (dependency["uses_default_features"] or any("tls" in feature for feature in dependency["features"]))
    ]


def check_domain(packages, package, store, capability_sets, backend):
    builds = [",".join(filter(None, [store, capabilities, backend])) for capabilities in capability_sets]
    if not backend:
        return [check(package, features, FORBIDDEN + TLS + DRIVERS) for features in builds]
    return [
        *(check(package, features, FORBIDDEN + DRIVERS) for features in builds),
        *(
            f"{leak}: selects a database TLS backend (default features or a TLS feature)"
            for leak in database_tls_in_manifest(packages, package)
        ),
    ]


def main():
    packages = json.loads(cargo("metadata", "--locked", "--no-deps", "--format-version", "1"))["packages"]
    failures = [
        check("aster_forge_db", BACKEND, FORBIDDEN + DRIVERS),
        *(
            failure
            for package, domain in DOMAIN_CRATES.items()
            for failure in check_domain(
                packages, package, domain.get("store", "store"), domain["capabilities"], domain["backend"]
            )
        ),
    ]
    failures = [failure for failure in failures if failure]
    if failures:
        sys.exit("\n".join(failures))


if __name__ == "__main__":
    main()
