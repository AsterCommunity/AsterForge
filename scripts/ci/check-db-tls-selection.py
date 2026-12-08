#!/usr/bin/env python3
"""Only the owner crates select the database backends, the database, Redis and HTTP TLS backends
and the rustls provider.

RFC 0003: driver crates (http, mail, db, redis) choose their backend at compile time; intermediate
crates never do, and depend on driver crates with `default-features = false` (a driver crate's
default selects `rustls-aws-lc-rs`). The rustls crypto provider (`aster_forge_tls/aws-lc-rs`, or
a provider feature of `rustls` itself) is selected only by driver crates and aster_forge_tls.


RFC 0001 (open question 1, extended by #166): a product picks each TLS backend once, on its owner
crate, and Cargo's feature unification carries the choice to the driver:

- the database runtime and TLS backend on `aster_forge_db` (`rustls-aws-lc-rs` or `native-tls`), which `aster_forge_db_migration` forwards; the driver is sqlx (directly for
  rustls, through sea-orm and sea-orm-migration otherwise);
- the Redis TLS backend on `aster_forge_redis` (same features); the driver is redis-rs. The
  Redis consumers `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` are the one
  exception to "intermediate crates never choose" (#386, RFC 0003 amendment of 2026-12-08): each
  has the default feature `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]`, so a product
  that keeps their defaults gets rustls, and one that wants native-tls or no TLS sets
  `default-features = false` on them. Every other crate, and each of them on the others, depends
  on them with `default-features = false` and never enables `redis-rustls`;
- the database backends (#293, RFC 0003 "Database backends") on `aster_forge_db_migration` when a
  product depends on it, else on `aster_forge_db` (`sqlite`, `postgres`, `mysql`); the drivers are
  sea-orm's, sea-orm-migration's and sqlx's per-database features (`sqlx-sqlite`, `postgres`, ...).

Any other workspace crate that selects one (a `runtime-*` or TLS feature of a driver, an owner's
backend feature, or an owner's default features) can put a second TLS stack into
a product, and a per-crate check cannot see a mix across crates once Cargo unifies them (#166).
This guard reads `cargo metadata` and fails on:

- a feature of the crate that enables such a feature (`sea-orm/runtime-tokio-rustls`,
  `aster_forge_db?/native-tls`, `redis/tokio-rustls-comp`, ...);
- a normal or build dependency declared with such a feature, or on an owner with default
  features.

An owner may select only its own family. Dev-dependencies are exempt (tests pick a backend as a
product would), and so is test support (`layer = "test"`). The selection check compares metadata
only and parses no source.

Members inherit the root manifest's `[workspace.dependencies]`, so the guard also fails a
workspace entry for sea-orm, sea-orm-migration or sqlx that uses its default features or names a
database backend, runtime or TLS feature: the owners add those to their own dependency.

It also lists every `FIXME(TLS)` comment in the tracked `.rs` and `.toml` files, read from their
tree-sitter syntax trees (informational,
so workarounds for upstream TLS gaps stay visible) and fails one without a "remove when" clause:
`FIXME(TLS): <what we bypass and why>; remove when <upstream condition> (<link or issue>)`.

    uv run --locked scripts/ci/check-db-tls-selection.py [--manifest-path Cargo.toml]
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path
from typing import NamedTuple

import rust_syntax
import tree_sitter_toml
from tree_sitter import Language, Node, Parser

TOML_PARSER = Parser(Language(tree_sitter_toml.language()))


class Family(NamedTuple):
    """One TLS choice: the crates allowed to make it (owners), the owners' features that make it,
    and the drivers whose features make it."""

    name: str
    owners: frozenset[str]
    drivers: frozenset[str]
    driver_runtime_prefix: str | None
    owner_features: frozenset[str] = frozenset()
    driver_features: frozenset[str] | None = None
    # Whether an owner's default features make the choice (a driver crate's default is a backend).
    default_selects: bool = True
    # Drivers whose own default features make the choice (reqwest's `default-tls`, rustls's
    # `aws_lc_rs`), so depending on them with defaults, or forwarding `<driver>/default`, selects.
    driver_defaults: frozenset[str] = frozenset()
    # Consumers whose default feature `default_feature` makes the choice through the one forward
    # `default_value` (#386): only that forward is theirs to write, and depending on them with
    # defaults, or enabling that feature or `default`, selects.
    defaulters: frozenset[str] = frozenset()
    default_feature: str = ""
    default_value: str = ""

    def selects(self, dependency: str, feature: str) -> bool:
        # A driver first: aster_forge_tls both selects the provider (an owner) and is selected.
        if dependency in self.drivers:
            if feature == "default" and dependency in self.driver_defaults:
                return True
            if self.driver_features is not None:
                return feature in self.driver_features
            prefix = self.driver_runtime_prefix
            return "tls" in feature or (prefix is not None and feature.startswith(prefix))
        if dependency in self.owners:
            return feature in self.owner_features
        if dependency in self.defaulters:
            return feature in (self.default_feature, "default")
        return False

    def allows(self, package: str, feature: str, value: str) -> bool:
        """Whether `value` in `package`'s feature `feature` is the one forward a defaulter may write."""
        return package in self.defaulters and feature == self.default_feature and value == self.default_value


# RFC 0003: a driver crate's backend features (its default selects `rustls-aws-lc-rs`).
DRIVER_TLS_FEATURES = frozenset({"rustls-aws-lc-rs", "native-tls", "native-tls-vendored", "default"})
# The crates that choose a TLS backend (RFC 0003): only they may select the rustls provider.
DRIVER_CRATES = frozenset({"aster_forge_http", "aster_forge_mail", "aster_forge_db", "aster_forge_redis"})


# The database backend features of the owners (#293).
DATABASE_BACKENDS = frozenset({"sqlite", "postgres", "mysql"})
# The driver features that compile a database driver: sea-orm's and sea-orm-migration's
# `sqlx-*` (and sea-orm's synchronous `rusqlite`), sqlx's per-database features.
DATABASE_DRIVER_FEATURES = frozenset(
    {
        "sqlx-sqlite",
        "sqlx-postgres",
        "sqlx-mysql",
        "sqlx-all",
        "rusqlite",
        "sqlite",
        "sqlite-bundled",
        "sqlite-unbundled",
        "postgres",
        "mysql",
        "mysql-rsa",
        "any",
        "all-databases",
    }
)
DATABASE_OWNERS = frozenset({"aster_forge_db", "aster_forge_db_migration"})
# The Redis consumers whose default feature `redis-rustls` selects rustls on aster_forge_redis
# (#386).
REDIS_DEFAULTERS = frozenset({"aster_forge_cache", "aster_forge_events", "aster_forge_config"})
DATABASE_DRIVERS = frozenset({"sea-orm", "sea-orm-migration", "sqlx", "sqlx-core"})


FAMILIES = (
    Family(
        "database",
        DATABASE_OWNERS,
        DATABASE_DRIVERS,
        "runtime-",
        owner_features=DRIVER_TLS_FEATURES,
    ),
    # The owners' default features select backends too, but the database TLS family above already
    # reports a dependency on them with defaults.
    Family(
        "database backend",
        DATABASE_OWNERS,
        DATABASE_DRIVERS,
        None,
        owner_features=DATABASE_BACKENDS,
        driver_features=DATABASE_DRIVER_FEATURES,
        default_selects=False,
    ),
    Family(
        "Redis",
        frozenset({"aster_forge_redis"}),
        frozenset({"redis"}),
        None,
        owner_features=DRIVER_TLS_FEATURES,
        defaulters=REDIS_DEFAULTERS,
        default_feature="redis-rustls",
        default_value="aster_forge_redis?/rustls-aws-lc-rs",
    ),
    Family(
        "HTTP",
        frozenset({"aster_forge_http"}),
        frozenset({"reqwest"}),
        None,
        owner_features=DRIVER_TLS_FEATURES,
        driver_defaults=frozenset({"reqwest"}),
    ),
    # The product-wide rustls crypto provider: driver crates select it through aster_forge_tls,
    # which alone puts it into rustls. `ring` stays listed so that any crate enabling rustls's ring
    # provider, which Forge does not support (RFC 0003), is flagged.
    Family(
        "rustls provider",
        DRIVER_CRATES | {"aster_forge_tls"},
        frozenset({"aster_forge_tls", "rustls"}),
        None,
        owner_features=frozenset(),
        driver_features=frozenset({"aws-lc-rs", "aws_lc_rs", "ring"}),
        default_selects=False,
        driver_defaults=frozenset({"rustls"}),
    ),
)
# Kept for callers that name the database owners.
OWNERS = FAMILIES[0].owners
# Current violations that a tracked change removes. Each must still match a violation: a stale
# entry fails the check, so this list only shrinks.
# Keyed by crate and family: an exception excuses only that family's selections.
EXCEPTIONS: dict = {}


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
            if family is not None and not owns(package, family) and not family.allows(package["name"], name, value):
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
            elif dependency.get("uses_default_features") and (
                (family.default_selects and name in family.owners and name not in family.drivers)
                or name in family.driver_defaults
                or name in family.defaulters
            ):
                found.append((family, f"dependency `{name}` uses its default features (which select a backend)"))
    return found


def advice(family: Family) -> str:
    owners = " and ".join(sorted(family.owners))
    drivers = "/".join(sorted(family.drivers))
    if family.name == "database backend":
        return (
            f"only {owners} select the database backends (RFC 0003, #293): a product selects them on "
            "aster_forge_db_migration if it depends on it, otherwise on aster_forge_db; depend on them "
            f"with default-features = false and no backend feature, and use {drivers} without "
            "database driver features"
        )
    if family.defaulters:
        consumers = ", ".join(sorted(family.defaulters))
        return (
            f"only {owners} selects the {family.name} TLS backend (RFC 0001, #166), and {consumers} "
            f"only through their default `{family.default_feature}` (#386): depend on {owners} and on "
            f"them with default-features = false and no TLS feature, and use {drivers} without runtime "
            "or TLS features"
        )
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


def workspace_dependency_errors(workspace_dependencies: dict) -> list[str]:
    """Root `[workspace.dependencies]` entries of the database drivers that select something for
    every member inheriting them: default features, or a backend, runtime or TLS feature."""
    errors = []
    for name in sorted(DATABASE_DRIVERS):
        entry = workspace_dependencies.get(name)
        if entry is None:
            continue
        if isinstance(entry, str) or entry.get("default-features", entry.get("default_features", True)):
            errors.append(
                f"workspace dependency `{name}` uses its default features; declare it with "
                "default-features = false: members inherit it, and only aster_forge_db and "
                "aster_forge_db_migration select database backends and TLS (RFC 0003, #293)"
            )
            continue
        selected = sorted(
            feature
            for feature in entry.get("features", [])
            if any(family.selects(name, feature) for family in FAMILIES[:2])
        )
        if selected:
            errors.append(
                f"workspace dependency `{name}` is declared with {selected}; members inherit it, and "
                "only aster_forge_db and aster_forge_db_migration select database backends, runtimes "
                "and TLS, on their own dependency (RFC 0003, #293)"
            )
    return errors


def root_workspace_dependencies(root: Path) -> dict:
    with open(root / "Cargo.toml", "rb") as manifest:
        return tomllib.load(manifest).get("workspace", {}).get("dependencies", {})


FIXME_TAG = "FIXME(TLS)"
# Any tagged marker (`FIXME(TLS)`, `TODO(1.0)`, `TODO(AsterFS)`): one ends the marker before it.
ANY_TAG = re.compile(r"\b(?:TODO|FIXME)\(")
FIXME_SUFFIXES = (".rs", ".toml")


class Fixme(NamedTuple):
    """A `FIXME(TLS)` comment: where it is and its text, continuation lines joined."""

    path: str
    line: int
    text: str


class Comment(NamedTuple):
    """A comment: its first line, whether only whitespace precedes it on that line, whether it is
    a block comment, and its text line by line without the comment markers."""

    line: int
    full_line: bool
    block: bool
    lines: list[str]


def comment_lines(node: Node, source: list[str]) -> Comment:
    raw = node.text.decode()
    row, column = node.start_point
    block = raw.startswith("/*")
    if block:
        lines = [
            part.strip().removeprefix("*").strip() for part in raw.removeprefix("/*").removesuffix("*/").split("\n")
        ]
        # `/** doc` and `/*! doc` keep their marker after `/*`.
        lines[0] = lines[0].removeprefix("!").strip()
    else:
        lines = [raw.lstrip("/#").removeprefix("!").strip()]
    return Comment(row + 1, not source[row][:column].strip(), block, lines)


def comments_in(path: str, source: str) -> list[Comment]:
    """The comments of a Rust or TOML file, in source order, read from its syntax tree."""
    tree = TOML_PARSER.parse(source.encode()) if path.endswith(".toml") else rust_syntax.parse(source)
    kinds = ("comment",) if path.endswith(".toml") else ("line_comment", "block_comment")
    stack, found = [tree.root_node], []
    while stack:
        node = stack.pop()
        if node.type in kinds:
            found.append(node)
        else:
            stack.extend(node.children)
    lines = source.splitlines()
    return [comment_lines(node, lines) for node in sorted(found, key=lambda node: node.start_byte)]


def fixmes_in(path: str, source: str, tag: str = FIXME_TAG) -> list[Fixme]:
    """Every `tag` comment (`FIXME(TLS)` by default) in `source`: the rest of its comment from
    the tag, and, after a line comment, the full-line comments on the lines right after it, up to
    an empty one or the next tagged marker of any kind. `scripts/ci/check-todo-markers.py` reads
    `TODO(1.0)` with it."""
    comments = comments_in(path, source)
    found = []
    for index, comment in enumerate(comments):
        for offset, line in enumerate(comment.lines):
            start = line.find(tag)
            if start < 0:
                continue
            parts = [line[start:]]
            for text in comment.lines[offset + 1 :]:
                if ANY_TAG.search(text):
                    break
                if text:
                    parts.append(text)
            else:
                row = comment.line
                for successor in [] if comment.block else comments[index + 1 :]:
                    text = successor.lines[0]
                    if successor.line != row + 1 or successor.block or not successor.full_line:
                        break
                    if not text or ANY_TAG.search(text):
                        break
                    parts.append(text)
                    row += 1
            found.append(Fixme(path, comment.line + offset, " ".join(parts)))
    return found


def fixme_errors(fixmes: list[Fixme]) -> list[str]:
    """Each `FIXME(TLS)` must say when it goes: `<what we bypass and why>; remove when <condition>
    (<upstream link or tracking issue>)`."""
    return [
        f'{fixme.path}:{fixme.line}: {FIXME_TAG} without a "remove when" clause; write '
        f"`{FIXME_TAG}: <what we bypass and why>; remove when <upstream condition> (<link or issue>)`"
        for fixme in fixmes
        if "remove when" not in fixme.text
    ]


def tracked_fixmes(root: Path, tag: str = FIXME_TAG) -> list[Fixme]:
    """`tag` comments (`FIXME(TLS)` by default) in the repository's tracked Rust sources and
    manifests."""
    files = subprocess.run(
        ["git", "ls-files", "-z", *(f"*{suffix}" for suffix in FIXME_SUFFIXES)],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    found: list[Fixme] = []
    for name in sorted(filter(None, files)):
        text = (root / name).read_text(encoding="utf-8", errors="replace")
        if tag in text:
            found += fixmes_in(name, text, tag)
    return found


def workspace_metadata(manifest_path: str | None) -> tuple[list[dict], Path]:
    """The workspace's member packages and its root directory, as Cargo resolves them."""
    command = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    if manifest_path:
        command += ["--manifest-path", manifest_path]
    metadata = json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)
    members = set(metadata["workspace_members"])
    packages = [package for package in metadata["packages"] if package["id"] in members]
    return packages, Path(metadata["workspace_root"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest-path")
    args = parser.parse_args(argv)
    packages, root = workspace_metadata(args.manifest_path)
    errors = tls_errors(packages)
    errors += workspace_dependency_errors(root_workspace_dependencies(root))
    # Workarounds for upstream TLS gaps stay visible in every run (informational), and each one
    # must say when it goes.
    fixmes = tracked_fixmes(root)
    for fixme in fixmes:
        print(f"{FIXME_TAG} {fixme.path}:{fixme.line}: {fixme.text.removeprefix(FIXME_TAG).lstrip(': ')}")
    errors += fixme_errors(fixmes)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} TLS selection or {FIXME_TAG} problem(s)", file=sys.stderr)
        return 1
    print(
        f"TLS selection: {len(packages)} crates leave the database backends and the database, Redis "
        "and HTTP TLS backends to their driver crates and the rustls provider to driver crates "
        f"({len(EXCEPTIONS)} TODO exceptions left)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
