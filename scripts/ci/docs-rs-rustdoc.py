#!/usr/bin/env python3
"""Build rustdoc for workspace crates the way docs.rs will, with warnings denied.

docs.rs publishes the API reference (the documentation site links there), so each
crate is documented with the features and target its `[package.metadata.docs.rs]`
selects, or with default features when it has none. Every crate in the workspace is
checked: a crate without metadata is still published to docs.rs.

    docs-rs-rustdoc.py <package>...   document the named packages
    docs-rs-rustdoc.py --all          document every workspace member
    docs-rs-rustdoc.py --self-test    check the command construction only

`--toolchain stable` runs `cargo +stable`. A crate whose docs.rs target is not the
host target (aster_forge_cloud_files_windows) needs that target installed for the
toolchain; Rust CI checks it on the Windows runner and Full validation cross-builds it.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]


def docs_rs_config(package: dict) -> dict:
    return ((package.get("metadata") or {}).get("docs") or {}).get("rs") or {}


def rustdoc_command(package: dict, toolchain: str | None = None) -> list[str]:
    """Return the cargo doc invocation docs.rs uses for `package`, without docs.rs' nightly flags."""
    name = package["name"]
    config = docs_rs_config(package)
    command = [*cargo(toolchain), "doc", "--locked", "--no-deps", "-p", name]
    if config.get("all-features"):
        command.append("--all-features")
    if config.get("no-default-features"):
        command.append("--no-default-features")
    features = config.get("features") or []
    if features:
        # Bare names belong to the package; `dep/feature` entries are passed through as docs.rs does.
        command += ["--features", ",".join(f if "/" in f else f"{name}/{f}" for f in features)]
    target = config.get("default-target")
    if target:
        command += ["--target", target]
    return command


def cargo(toolchain: str | None) -> list[str]:
    return ["cargo", f"+{toolchain}"] if toolchain else ["cargo"]



def workspace_packages(toolchain: str | None = None) -> dict[str, dict]:
    metadata = json.loads(
        subprocess.check_output(
            [*cargo(toolchain), "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT
        )
    )
    members = set(metadata["workspace_members"])
    return {
        package["name"]: package for package in metadata["packages"] if package["id"] in members
    }


def self_test() -> None:
    plain = {"name": "aster_forge_xml", "metadata": None}
    assert rustdoc_command(plain) == ["cargo", "doc", "--locked", "--no-deps", "-p", "aster_forge_xml"]
    every = {"name": "a", "metadata": {"docs": {"rs": {"all-features": True}}}}
    assert rustdoc_command(every, "stable")[:2] == ["cargo", "+stable"]
    assert rustdoc_command(every)[-1] == "--all-features"
    listed = {
        "name": "aster_forge_middleware",
        "metadata": {
            "docs": {"rs": {"no-default-features": True, "features": ["axum", "aster_forge_auth/aws-lc-rs"]}}
        },
    }
    assert rustdoc_command(listed)[-3:] == [
        "--no-default-features",
        "--features",
        "aster_forge_middleware/axum,aster_forge_auth/aws-lc-rs",
    ]
    targeted = {"name": "w", "metadata": {"docs": {"rs": {"default-target": "x86_64-pc-windows-msvc"}}}}
    assert rustdoc_command(targeted)[-2:] == ["--target", "x86_64-pc-windows-msvc"]
    print("docs-rs-rustdoc self-test passed")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("packages", nargs="*")
    parser.add_argument("--all", action="store_true", help="document every workspace member")
    parser.add_argument("--toolchain", help="rustup toolchain, e.g. stable")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        self_test()
        return 0
    if args.all == bool(args.packages):
        parser.error("pass package names or --all")

    packages = workspace_packages(args.toolchain)
    unknown = [name for name in args.packages if name not in packages]
    if unknown:
        parser.error(f"not workspace members: {', '.join(unknown)}")
    selected = sorted(packages) if args.all else args.packages

    env = dict(os.environ, RUSTDOCFLAGS=f"{os.environ.get('RUSTDOCFLAGS', '')} -D warnings".strip())
    failed = []
    for name in selected:
        command = rustdoc_command(packages[name], args.toolchain)
        print(f"::group::{name}: {' '.join(command)}", flush=True)
        result = subprocess.run(command, cwd=ROOT, env=env)
        print("::endgroup::", flush=True)
        if result.returncode:
            print(f"::error::rustdoc failed for {name}", flush=True)
            failed.append(name)

    if failed:
        print(f"rustdoc failed: {', '.join(failed)}", file=sys.stderr)
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
