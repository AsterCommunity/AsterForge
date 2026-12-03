#!/usr/bin/env python3
"""Only `aster_forge_db` and `aster_forge_db_migration` select the database TLS backend.

RFC 0001 (open question 1): a product picks the database runtime and TLS backend once, on
`aster_forge_db` (`rustls` or `native-tls`); Cargo's feature unification carries the choice to
sqlx. Any other workspace crate that selects one (a `runtime-tokio-*` or TLS feature of sea-orm,
sea-orm-migration or sqlx, `aster_forge_db/rustls`, or `aster_forge_db`'s default features) can
put a second TLS stack into a product (#166). This guard reads `cargo metadata` and fails on:

- a feature of the crate that enables such a feature (`sea-orm/runtime-tokio-rustls`,
  `aster_forge_db?/native-tls`, ...);
- a normal or build dependency declared with such a feature, or on `aster_forge_db` /
  `aster_forge_db_migration` with default features.

Dev-dependencies are exempt (tests pick a backend as a product would), and so is test support
(`layer = "test"`). It compares metadata only and parses no source.

    check-db-tls-selection.py [--manifest-path Cargo.toml]
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys

# The crates that own the database TLS choice.
OWNERS = {"aster_forge_db", "aster_forge_db_migration"}
# Crates whose features select a database runtime or TLS backend.
DRIVERS = {"sea-orm", "sea-orm-migration", "sqlx", "sqlx-core"}
# Current violations that a tracked change removes. Each must still match a violation: a stale
# entry fails the check, so this list only shrinks.
EXCEPTIONS = {
    "aster_forge_audit": "TODO(RFC-0001 phase 2, #202): the audit table move drops db-writer's TLS",
    "aster_forge_config": "TODO(RFC-0001 phase 3, #172 D7): the config move drops the sea-orm features",
}


def selects_tls(dependency: str, feature: str) -> bool:
    """Whether `feature` of `dependency` selects a database runtime or TLS backend."""
    if dependency in OWNERS:
        # `default` turns on `rustls`.
        return feature in {"rustls", "native-tls", "default"}
    if dependency in DRIVERS:
        return feature.startswith("runtime-") or "tls" in feature
    return False


def bindings(package: dict) -> dict[str, tuple[str, set]]:
    """Each dependency key a feature can name (the rename, else the package name), with the
    package it resolves to and the dependency kinds it is declared under."""
    keys: dict[str, tuple[str, set]] = {}
    for dependency in package.get("dependencies", []):
        key = dependency.get("rename") or dependency["name"]
        _, kinds = keys.setdefault(key, (dependency["name"], set()))
        kinds.add(dependency.get("kind"))
    return keys


def feature_violations(package: dict) -> list[str]:
    found = []
    keys = bindings(package)
    for name, values in sorted(package.get("features", {}).items()):
        for value in values:
            key, separator, feature = value.partition("/")
            if not separator:
                continue
            key = key.removesuffix("?")
            dependency, kinds = keys.get(key, (key, {None}))
            if kinds and kinds <= {"dev"}:
                # A forward to a dev-only dependency selects nothing in a shipping build.
                continue
            if selects_tls(dependency, feature):
                found.append(f"feature `{name}` enables `{value}`")
    return found


def dependency_violations(package: dict) -> list[str]:
    found = []
    for dependency in package.get("dependencies", []):
        name = dependency["name"]
        if dependency.get("kind") not in (None, "build"):
            continue
        tls = sorted(feature for feature in dependency.get("features", []) if selects_tls(name, feature))
        if tls:
            found.append(f"dependency `{name}` is declared with {tls}")
        elif name in OWNERS and dependency.get("uses_default_features"):
            found.append(f"dependency `{name}` uses its default features (which select `rustls`)")
    return found


def is_test_support(package: dict) -> bool:
    return ((package.get("metadata") or {}).get("aster-forge") or {}).get("layer") == "test"


def tls_errors(packages: list[dict], exceptions: dict = EXCEPTIONS) -> list[str]:
    """Return every database TLS selection outside the owners among workspace `packages`."""
    errors: list[str] = []
    excused: set[str] = set()
    for package in sorted(packages, key=lambda p: p["name"]):
        name = package["name"]
        if name in OWNERS or is_test_support(package):
            continue
        found = feature_violations(package) + dependency_violations(package)
        if not found:
            continue
        if name in exceptions:
            excused.add(name)
            continue
        for problem in found:
            errors.append(
                f"{name}: {problem}; only aster_forge_db and aster_forge_db_migration select the "
                "database TLS backend (RFC 0001): depend on them with default-features = false and "
                "no TLS feature, and use sea-orm/sqlx without runtime-* or TLS features"
            )
    for name, reason in sorted(exceptions.items()):
        if name not in excused:
            errors.append(
                f"{name}: exception no longer needed ({reason}); delete it from EXCEPTIONS in "
                "scripts/ci/check-db-tls-selection.py"
            )
    return errors


def workspace_packages(manifest_path: str | None) -> list[dict]:
    command = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    if manifest_path:
        command += ["--manifest-path", manifest_path]
    metadata = json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)
    members = set(metadata["workspace_members"])
    return [package for package in metadata["packages"] if package["id"] in members]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest-path")
    args = parser.parse_args(argv)
    packages = workspace_packages(args.manifest_path)
    errors = tls_errors(packages)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} database TLS selection(s) outside aster_forge_db", file=sys.stderr)
        return 1
    print(
        f"database TLS: {len(packages)} crates leave the choice to aster_forge_db "
        f"({len(EXCEPTIONS)} TODO exceptions left)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
