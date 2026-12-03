#!/usr/bin/env python3
"""Only the owner crates select the database and Redis TLS backends.

RFC 0001 (open question 1, extended by #166): a product picks each TLS backend once, on its owner
crate, and Cargo's feature unification carries the choice to the driver:

- the database runtime and TLS backend on `aster_forge_db` (`rustls` or `native-tls`), which
  `aster_forge_db_migration` forwards; the driver is sqlx (through sea-orm and
  sea-orm-migration);
- the Redis TLS backend on `aster_forge_redis` (`rustls` or `native-tls`); the driver is redis-rs.

Any other workspace crate that selects one (a `runtime-tokio-*` or TLS feature of a driver, an
owner's `rustls` / `native-tls`, or an owner's default features) can put a second TLS stack into
a product, and a per-crate check cannot see a mix across crates once Cargo unifies them (#166).
This guard reads `cargo metadata` and fails on:

- a feature of the crate that enables such a feature (`sea-orm/runtime-tokio-rustls`,
  `aster_forge_db?/native-tls`, `redis/tokio-rustls-comp`, ...);
- a normal or build dependency declared with such a feature, or on an owner with default
  features.

An owner may select only its own family. Dev-dependencies are exempt (tests pick a backend as a
product would), and so is test support (`layer = "test"`). It compares metadata only and parses
no source.

    check-db-tls-selection.py [--manifest-path Cargo.toml]
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from typing import NamedTuple


class Family(NamedTuple):
    """One TLS backend choice: the crates that own it and the drivers whose features select it."""

    name: str
    owners: frozenset[str]
    drivers: frozenset[str]
    driver_runtime_prefix: str | None

    def selects(self, dependency: str, feature: str) -> bool:
        if dependency in self.owners:
            # `default` turns on `rustls`.
            return feature in {"rustls", "native-tls", "default"}
        if dependency in self.drivers:
            prefix = self.driver_runtime_prefix
            return "tls" in feature or (prefix is not None and feature.startswith(prefix))
        return False


FAMILIES = (
    Family(
        "database",
        frozenset({"aster_forge_db", "aster_forge_db_migration"}),
        frozenset({"sea-orm", "sea-orm-migration", "sqlx", "sqlx-core"}),
        "runtime-",
    ),
    Family("Redis", frozenset({"aster_forge_redis"}), frozenset({"redis"}), None),
)
# Kept for callers that name the database owners.
OWNERS = FAMILIES[0].owners
# Current violations that a tracked change removes. Each must still match a violation: a stale
# entry fails the check, so this list only shrinks.
# Keyed by crate and family: an exception excuses only that family's selections.
EXCEPTIONS = {
    ("aster_forge_config", "database"): "TODO(RFC-0001 phase 3, #172 D7): the config move drops the sea-orm features",
}


def family_of(dependency: str, feature: str) -> Family | None:
    """The family whose backend `feature` of `dependency` selects, if any."""
    return next((family for family in FAMILIES if family.selects(dependency, feature)), None)


def selects_tls(dependency: str, feature: str) -> bool:
    """Whether `feature` of `dependency` selects a database runtime or a database or Redis TLS backend."""
    return family_of(dependency, feature) is not None


def bindings(package: dict) -> dict[str, tuple[str, set]]:
    """Each dependency key a feature can name (the rename, else the package name), with the
    package it resolves to and the dependency kinds it is declared under."""
    keys: dict[str, tuple[str, set]] = {}
    for dependency in package.get("dependencies", []):
        key = dependency.get("rename") or dependency["name"]
        _, kinds = keys.setdefault(key, (dependency["name"], set()))
        kinds.add(dependency.get("kind"))
    return keys


def owns(package: dict, family: Family) -> bool:
    return package["name"] in family.owners


def feature_violations(package: dict) -> list[tuple[Family, str]]:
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
            family = family_of(dependency, feature)
            if family is not None and not owns(package, family):
                found.append((family, f"feature `{name}` enables `{value}`"))
    return found


def dependency_violations(package: dict) -> list[tuple[Family, str]]:
    found = []
    for dependency in package.get("dependencies", []):
        name = dependency["name"]
        if dependency.get("kind") not in (None, "build"):
            continue
        for family in FAMILIES:
            if owns(package, family):
                continue
            tls = sorted(feature for feature in dependency.get("features", []) if family.selects(name, feature))
            if tls:
                found.append((family, f"dependency `{name}` is declared with {tls}"))
            elif name in family.owners and dependency.get("uses_default_features"):
                found.append((family, f"dependency `{name}` uses its default features (which select `rustls`)"))
    return found


def advice(family: Family) -> str:
    owners = " and ".join(sorted(family.owners))
    drivers = "/".join(sorted(family.drivers))
    return (
        f"only {owners} {'select' if len(family.owners) > 1 else 'selects'} the {family.name} TLS "
        "backend (RFC 0001, #166): depend on "
        f"{'them' if len(family.owners) > 1 else 'it'} with default-features = false and no TLS feature, "
        f"and use {drivers} without runtime or TLS features"
    )


def is_test_support(package: dict) -> bool:
    return ((package.get("metadata") or {}).get("aster-forge") or {}).get("layer") == "test"


def tls_errors(packages: list[dict], exceptions: dict = EXCEPTIONS) -> list[str]:
    """Return every database or Redis TLS selection outside its owners among workspace `packages`."""
    errors: list[str] = []
    excused: set[str] = set()
    for package in sorted(packages, key=lambda p: p["name"]):
        name = package["name"]
        if is_test_support(package):
            continue
        for family, problem in feature_violations(package) + dependency_violations(package):
            if (name, family.name) in exceptions:
                excused.add((name, family.name))
                continue
            errors.append(f"{name}: {problem}; {advice(family)}")
    for (name, family), reason in sorted(exceptions.items()):
        if (name, family) not in excused:
            errors.append(
                f"{name}: {family} exception no longer needed ({reason}); delete it from EXCEPTIONS in "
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
        print(f"{len(errors)} TLS selection(s) outside aster_forge_db / aster_forge_redis", file=sys.stderr)
        return 1
    print(
        f"database and Redis TLS: {len(packages)} crates leave the choice to aster_forge_db and "
        f"aster_forge_redis ({len(EXCEPTIONS)} TODO exceptions left)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
