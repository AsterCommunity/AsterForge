#!/usr/bin/env python3
"""`aster_forge_logging` is the only logging API of Forge crates (#295).

Every Forge crate logs through `aster_forge_logging`'s macros. `tracing` is that crate's internal
event bus: it does not re-export it, and no other crate may name it, so a crate that depends on
`tracing`, `log` or a subscriber crate could log around the facade's field-name denylist and
redaction rules, or install its own subscriber. This guard reads `cargo metadata` and fails on:

- a workspace member other than `aster_forge_logging` that depends (normal, build or dev) on
  `tracing`, `tracing-core`, `tracing-subscriber`, `tracing-appender`, `tracing-log`,
  `tracing-attributes`, `tracing-futures` or `log`. A dev-dependency is allowed only through
  `DEV_EXCEPTIONS`, for a test that cannot use `aster_forge_logging::test_support::CapturedLogs`,
  each with its reason; the list holds only dependencies that exist, so it only shrinks;
- a member that selects a logging output (`fmt`, `log`) or `test-support`, or keeps the default
  features (which select `fmt`), through a normal or build dependency on `aster_forge_logging`,
  or through one of its own features: only the product selects outputs, and Forge crates depend
  with `default-features = false`. Dev-dependencies may select them (a test or an example acts
  as the product);
- `tracing`'s `log-always` feature anywhere in the resolved graph: it would send every event to
  the `log` output twice;
- the text `aster_forge_logging::__` (the macros' hidden support: `__private`, `__fields!`,
  `__check_name!`, `__record!`) in a tracked `.rs` file outside `crates/aster_forge_logging`.
  Clippy cannot ban it, because it reports a disallowed path inside another crate's macro
  expansion at the caller, where every facade call would be flagged.

    check-logging-deps.py [--manifest-path Cargo.toml] [--root <repository>]
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

FACADE = "aster_forge_logging"
LOGGING_CRATES = frozenset(
    {
        "tracing",
        "tracing-core",
        "tracing-subscriber",
        "tracing-appender",
        "tracing-log",
        "tracing-attributes",
        "tracing-futures",
        "log",
    }
)
# The facade's features a Forge crate must not select outside dev-dependencies.
SELECTING_FEATURES = frozenset({"default", "fmt", "log", "test-support"})
# `(package, dependency)` -> why the test cannot use `CapturedLogs`. Only dev-dependencies on
# `tracing` or `tracing-subscriber` may be listed. Never add an entry without that reason; an entry
# that matches no dependency fails the check.
DEV_EXCEPTIONS: dict[tuple[str, str], str] = {}
PRIVATE_PATH = re.compile(r"\baster_forge_logging\s*::\s*__")
FACADE_SOURCES = "crates/aster_forge_logging/"


def bindings(package: dict) -> dict[str, tuple[str, set]]:
    """Each dependency key a feature can name (the rename, else the package name), with the
    package it resolves to and the dependency kinds it is declared under."""
    keys: dict[str, tuple[str, set]] = {}
    for dependency in package.get("dependencies", []):
        key = dependency.get("rename") or dependency["name"]
        _, kinds = keys.setdefault(key, (dependency["name"], set()))
        kinds.add(dependency.get("kind"))
    return keys


def dependency_errors(packages: list[dict], exceptions: dict = DEV_EXCEPTIONS) -> list[str]:
    """Direct logging dependencies and facade output selections of workspace `packages`."""
    errors: list[str] = []
    used: set[tuple[str, str]] = set()
    for package in sorted(packages, key=lambda p: p["name"]):
        name = package["name"]
        if name == FACADE:
            continue
        for dependency in package.get("dependencies", []):
            target, kind = dependency["name"], dependency.get("kind")
            if target in LOGGING_CRATES:
                if kind == "dev" and (name, target) in exceptions:
                    used.add((name, target))
                    continue
                errors.append(
                    f"{name}: {kind or 'normal'} dependency on `{target}`; log through "
                    f"{FACADE}'s macros, and capture test logs with "
                    f"{FACADE}::test_support::CapturedLogs (#295)"
                )
            elif target == FACADE and kind != "dev":
                selected = sorted(set(dependency.get("features", [])) & SELECTING_FEATURES)
                if dependency.get("uses_default_features"):
                    selected = ["default", *selected]
                if selected:
                    errors.append(
                        f"{name}: {kind or 'normal'} dependency on `{FACADE}` selects {selected}; "
                        "depend with default-features = false and no output or test-support "
                        "feature: only the product selects outputs (#295)"
                    )
        keys = bindings(package)
        for feature, values in sorted(package.get("features", {}).items()):
            for value in values:
                key, separator, enabled = value.partition("/")
                if not separator or enabled not in SELECTING_FEATURES:
                    continue
                target, kinds = keys.get(key.removesuffix("?"), (key, {None}))
                if target == FACADE and not kinds <= {"dev"}:
                    errors.append(
                        f"{name}: feature `{feature}` enables `{value}`; only the product selects "
                        f"{FACADE}'s outputs (#295)"
                    )
    for package, target in sorted(set(exceptions) - used):
        errors.append(
            f"stale DEV_EXCEPTIONS entry ({package}, {target}): it matches no dev-dependency; "
            "delete it"
        )
    for (package, target), reason in sorted(exceptions.items()):
        if target not in {"tracing", "tracing-subscriber"} or not reason.strip():
            errors.append(
                f"DEV_EXCEPTIONS entry ({package}, {target}) must name `tracing` or "
                "`tracing-subscriber` and give the reason CapturedLogs cannot serve"
            )
    return errors


def log_always_errors(metadata: dict) -> list[str]:
    """`tracing/log-always` anywhere in the resolve graph of a full `cargo metadata`."""
    names = {package["id"]: package["name"] for package in metadata.get("packages", [])}
    return [
        f"{node['id']}: `tracing` is built with `log-always`, which sends every event to the `log` "
        "output twice; no crate may enable it (#295)"
        for node in (metadata.get("resolve") or {}).get("nodes", [])
        if names.get(node["id"]) == "tracing" and "log-always" in node.get("features", [])
    ]


def private_path_errors(files: dict[str, str]) -> list[str]:
    """`path:line` for every use of the facade's hidden macro support outside the facade."""
    found = []
    for path in sorted(files):
        if path.startswith(FACADE_SOURCES):
            continue
        for number, line in enumerate(files[path].splitlines(), start=1):
            if PRIVATE_PATH.search(line):
                found.append(
                    f"{path}:{number}: names {FACADE}'s hidden macro support; use its public "
                    "macros and types (#295)"
                )
    return found


def tracked_rust_files(root: Path) -> dict[str, str]:
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs"], cwd=root, capture_output=True, check=True
    ).stdout.decode()
    return {
        path: (root / path).read_text(encoding="utf-8")
        for path in listed.split("\0")
        if path and (root / path).is_file()
    }


def metadata(manifest_path: str | None, no_deps: bool) -> dict:
    command = ["cargo", "metadata", "--format-version", "1", "--all-features"]
    if no_deps:
        command.append("--no-deps")
    if manifest_path:
        command += ["--manifest-path", manifest_path]
    return json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest-path")
    parser.add_argument("--root", type=Path)
    args = parser.parse_args(argv)
    full = metadata(args.manifest_path, no_deps=False)
    members = set(full["workspace_members"])
    packages = [package for package in full["packages"] if package["id"] in members]
    root = args.root or Path(full["workspace_root"])
    errors = (
        dependency_errors(packages)
        + log_always_errors(full)
        + private_path_errors(tracked_rust_files(root))
    )
    if errors:
        print("Logging dependency policy (#295) violations:")
        print("\n".join(f"- {error}" for error in errors))
        return 1
    print(
        f"logging dependencies: {len(packages) - 1} workspace crates log only through {FACADE} "
        "and select no output"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
