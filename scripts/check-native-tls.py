#!/usr/bin/env python3
"""Rustls by default; native TLS only by explicit choice, and then native TLS alone.

Rustls is the baseline (#166): native TLS is used only when a product chooses it, with a driver
crate's `native-tls` feature (RFC 0003: `aster_forge_http`, `aster_forge_mail`, `aster_forge_db`,
`aster_forge_redis`). A default feature that enabled it, directly or through a
forward, would make that choice for every product. For each workspace member this resolves its
normal and build dependency tree with default features on every target (`cargo tree -p <crate>
--target all -e normal,build`) and fails, naming the crate, if a native TLS crate is in it.

The reverse also holds: a crate's `*native-tls*` feature, enabled alone, must reach no rustls
stack. Cargo makes `dep/feature` also enable a crate feature named `dep`, so a
`redis-native-tls = ["redis/tokio-native-tls-comp"]` next to a rustls `redis` feature silently
selected both (and redis-rs then used rustls); such forwards must use `dep?/feature`.

Dev-dependencies are exempt: tests pick a backend as a product would. So is test support
(`layer = "test"`), whose container clients bring their own TLS.

    check-native-tls.py [--manifest-path Cargo.toml]
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys

# Crates that exist in a dependency tree only when something selected native TLS.
NATIVE_TLS_CRATES = frozenset(
    {"native-tls", "tokio-native-tls", "hyper-tls", "async-native-tls", "openssl", "openssl-sys"}
)


# Crates that exist in a dependency tree only when something selected rustls.
RUSTLS_CRATES = frozenset({"rustls", "tokio-rustls", "hyper-rustls", "rustls-platform-verifier"})


def crates_in(tree: str, names: frozenset[str]) -> list[str]:
    """The `names` in `cargo tree --prefix none -f '{p}'` output (`name vX.Y.Z ...`)."""
    return sorted({line.split()[0] for line in tree.splitlines() if line.split() and line.split()[0] in names})


def native_crates(tree: str) -> list[str]:
    return crates_in(tree, NATIVE_TLS_CRATES)


def rustls_crates(tree: str) -> list[str]:
    return crates_in(tree, RUSTLS_CRATES)


def tree(manifest_path: str | None, package: str, *features: str) -> str:
    selection = ["--no-default-features", "--features", ",".join(features)] if features else []
    return cargo(
        manifest_path,
        "tree",
        "--locked",
        "-p",
        package,
        *selection,
        "--target",
        "all",
        "-e",
        "normal,build",
        "--prefix",
        "none",
        "-f",
        "{p}",
    )


def cargo(manifest_path: str | None, *args: str) -> str:
    command = ["cargo", *args, *(["--manifest-path", manifest_path] if manifest_path else [])]
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode:
        sys.stderr.write(result.stderr)
        raise SystemExit(f"error: `{' '.join(command)}` exited with {result.returncode}")
    return result.stdout


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest-path")
    args = parser.parse_args(argv)
    metadata = json.loads(cargo(args.manifest_path, "metadata", "--format-version", "1", "--no-deps"))
    members = set(metadata["workspace_members"])
    errors = []
    for package in sorted((p for p in metadata["packages"] if p["id"] in members), key=lambda p: p["name"]):
        if found := native_crates(tree(args.manifest_path, package["name"])):
            errors.append(
                f"{package['name']}: default features pull native TLS ({', '.join(found)}); rustls is the "
                f"default and native TLS must be an explicit product choice (#166). Find the edge with "
                f"`cargo tree -p {package['name']} -e features -i {found[0]}`"
            )
        if ((package.get("metadata") or {}).get("aster-forge") or {}).get("layer") == "test":
            continue
        for feature in sorted(f for f in package["features"] if "native-tls" in f):
            if found := rustls_crates(tree(args.manifest_path, package["name"], feature)):
                errors.append(
                    f"{package['name']}: feature {feature} alone also pulls rustls ({', '.join(found)}), so "
                    f"choosing native TLS still compiles (and may use) rustls; forward with `dep?/feature` "
                    f"when the crate has a feature named like the dependency. Find the edge with "
                    f"`cargo tree -p {package['name']} --no-default-features --features {feature} -e features -i {found[0]}`"
                )
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if not errors:
        print(
            f"TLS selection: {len(members)} workspace crates reach no native TLS by default, and each "
            "native-tls feature reaches no rustls"
        )
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
