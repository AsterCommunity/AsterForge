#!/usr/bin/env python3
"""Enforce the RFC 0001 crate layers from `cargo metadata`.

Every workspace crate declares its layer in its manifest:

    [package.metadata.aster-forge]
    layer = "L1"                      # "L0".."L3", or "test" for dev-only test support
    same-layer-deps = ["aster_forge_config"]

Each normal or build dependency on a workspace crate (optional ones included,
dev-dependencies ignored) must point to a lower layer or to a listed same-layer
crate, and `test` crates may only be dev-dependencies. The rules and the layer
table live in docs/src/content/docs/rfcs/0001-crate-layers-and-domain-owned-tables.md.
This compares metadata only; it parses no source.

    check-crate-layers.py [--manifest-path Cargo.toml]
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys

LAYERS = {"L0": 0, "L1": 1, "L2": 2, "L3": 3}
TEST = "test"
RFC = "RFC 0001"

# Current violations the RFC 0001 phases (or tracking issues) remove. Exceptions are per
# dependency edge, as Cargo's cycle check is: every feature enabling one dependency shares its
# entry, which names the phase or issue removing each part. Each must still match a violation:
# a stale entry fails the check, so this list only shrinks.
EXCEPTIONS = {
    ("aster_forge_db", "aster_forge_metrics"): "TODO(RFC-0001 phase 1): the DB query-metrics trait moves into db",
    ("aster_forge_db", "aster_forge_config"): "TODO(RFC-0001 phase 3): the system config table moves to config",
    ("aster_forge_db", "aster_forge_runtime"): (
        "TODO(RFC-0001 phase 3, #180): the runtime-lease table moves to runtime in phase 3; "
        "the runtime-component adapter and the `all` umbrella feature per #180"
    ),
    ("aster_forge_db", "aster_forge_tasks"): "TODO(RFC-0001 phase 3): the scheduled task table moves to tasks",
    ("aster_forge_db", "aster_forge_mail"): "TODO(RFC-0001 phase 3): the mail outbox table moves to mail",
    ("aster_forge_audit", "aster_forge_mail"): "TODO(RFC-0001 phase 2): products pass the shutdown order explicitly",
}


def declared(package: dict) -> dict:
    return (package.get("metadata") or {}).get("aster-forge") or {}


def layer_of(package: dict) -> str | None:
    """The package's declared layer, or None when it is missing or malformed."""
    layer = declared(package).get("layer")
    return layer if isinstance(layer, str) and (layer in LAYERS or layer == TEST) else None


def violation(name: str, layer: str, dep: str, dep_layer: str | None, listed: list) -> str | None:
    """Describe why `name` (at `layer`) may not depend on `dep`, or return None when it may."""
    if dep_layer == TEST:
        return f"{name} -> {dep}: {dep} is test support ({TEST}); move it to [dev-dependencies]"
    if layer == TEST or dep_layer is None:
        return None  # test support sits outside the layers; a dep without a layer is reported on its own
    if LAYERS[dep_layer] > LAYERS[layer]:
        return (
            f"{name} ({layer}) -> {dep} ({dep_layer}): depends on a higher layer; "
            f"invert the dependency or move the code into a lower crate ({RFC})"
        )
    if dep_layer == layer and dep not in listed:
        return (
            f"{name} ({layer}) -> {dep} ({dep_layer}): unlisted same-layer dependency; record it in the "
            f"{RFC} layer table and in {name}'s same-layer-deps, or remove it"
        )
    return None


def layer_errors(packages: list[dict], exceptions: dict = EXCEPTIONS) -> list[str]:
    """Return every layer-rule violation among the workspace `packages` (cargo metadata entries)."""
    by_name = {package["name"]: package for package in packages}
    errors: list[str] = []
    excused: set[tuple[str, str]] = set()
    for package in sorted(packages, key=lambda p: p["name"]):
        name, config = package["name"], declared(package)
        layer, listed = layer_of(package), config.get("same-layer-deps", [])
        if layer is None:
            errors.append(
                f"{name}: missing or invalid layer {config.get('layer')!r}; add [package.metadata.aster-forge] "
                f'layer = "L0" | "L1" | "L2" | "L3" | "{TEST}" as the {RFC} layer table assigns'
            )
            continue
        if not isinstance(listed, list) or not all(isinstance(dep, str) for dep in listed):
            errors.append(f"{name}: same-layer-deps must be a list of crate names, got {listed!r}")
            continue
        deps = {
            dep["name"]
            for dep in package.get("dependencies", [])
            if dep["name"] in by_name and dep.get("kind") in (None, "build")
        }
        for dep in sorted(deps):
            problem = violation(name, layer, dep, layer_of(by_name[dep]), listed)
            if problem is None:
                continue
            if (name, dep) in exceptions:
                excused.add((name, dep))
            else:
                errors.append(problem)
        for dep in listed:
            if dep not in deps or layer_of(by_name[dep]) != layer:
                errors.append(
                    f"{name}: same-layer-deps lists {dep}, which is not a normal or build dependency "
                    f"at layer {layer}; remove the stale entry"
                )
    for (name, dep), reason in sorted(exceptions.items()):
        if (name, dep) not in excused:
            errors.append(
                f"{name} -> {dep}: exception no longer needed ({reason}); delete it from EXCEPTIONS "
                "in scripts/ci/check-crate-layers.py"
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
    errors = layer_errors(packages)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} crate layer violation(s); see {RFC}", file=sys.stderr)
        return 1
    print(f"crate layers: {len(packages)} crates follow {RFC} ({len(EXCEPTIONS)} TODO exceptions left)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
