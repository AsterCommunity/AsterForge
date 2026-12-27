#!/usr/bin/env python3
"""Count a crate's public API surface, the adoption-cost metric of #691.

The crate is documented with its product features: every feature that builds with the others
(`crate-test-plan.py`'s `compatible`, which keeps one member of each exclusive group, so a
`native-tls` choice is never built next to rustls), without the test-only features
(`test-support`, `test-support-*`, `*-tests`) and any feature that enables one. rustdoc writes its JSON output
(`cargo +nightly rustdoc -- -Z unstable-options --output-format json`) into a temporary target
directory, deleted afterwards (or into `CARGO_TARGET_DIR` when it is set, kept for warm reruns).
rustdoc's JSON format changes between nightlies: the script pins one nightly (`NIGHTLY`) and the
format it reads (`FORMAT_VERSION`), and refuses another format. Bump both here, in one place; the
CI job reads the pin from this file.

Counted are the items with a public path (`paths` entries of the crate itself, `crate_id == 0`),
by kind: struct, enum, union, type alias, trait, function, constant, static, macro (declarative,
derive and attribute) and enum variant; then the public methods and associated constants of
inherent impls on the public types, and the items of the public traits. Each count is broken down
by top-level module: `(root)` for items at the crate root, and for items whose path runs through a
private module (re-exported at the root, or through a glob). Not counted: public fields, items
re-exported from another crate, and trait impls.

    uv run --locked scripts/ci/public-api-count.py <crate> [--base <rev>] [--toolchain <nightly>]

prints a Markdown table. With `--base`, the crate is documented at `<rev>` too, in a temporary
worktree, and the table shows base, head and the change. A PR that changes a crate's public API
pastes that table into its body under "Adoption cost (#691)".
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

_spec = importlib.util.spec_from_file_location("crate_test_plan", HERE / "crate-test-plan.py")
crate_test_plan = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(crate_test_plan)

# The nightly whose rustdoc JSON this script reads, and that JSON's format version.
NIGHTLY = "nightly-2026-04-12"
FORMAT_VERSION = 57

# Item kinds with a public path, in table order, and how the table names them.
PATH_KINDS = {
    "struct": "structs",
    "enum": "enums",
    "union": "unions",
    "type_alias": "type aliases",
    "trait": "traits",
    "function": "functions",
    "constant": "constants",
    "static": "statics",
    "macro": "macros",
    "proc_derive": "derive macros",
    "proc_attribute": "attribute macros",
    "variant": "variants",
}
# Associated items, counted on the public types and traits.
METHODS = "inherent methods"
ASSOCIATED_CONSTANTS = "inherent constants"
TRAIT_ITEMS = "trait items"
KINDS = (*PATH_KINDS.values(), METHODS, ASSOCIATED_CONSTANTS, TRAIT_ITEMS)
TYPE_KINDS = ("struct", "enum", "union")
ROOT_MODULE = "(root)"

# (module, kind) -> count
Counts = Counter[tuple[str, str]]


def is_test_only(feature: str) -> bool:
    return (
        feature == "test-support"
        or feature.startswith("test-support-")
        or feature.endswith("-tests")
    )


def product_features(package: dict) -> list[str]:
    """The features the crate is documented with: every compatible feature that enables no
    test-only feature."""
    return [
        feature
        for feature in crate_test_plan.compatible(package)
        if not any(map(is_test_only, crate_test_plan.expand(package, [feature], False)))
    ]


class FormatMismatch(Exception):
    """rustdoc wrote a JSON format this script does not read."""


def module_of(path: list[str], kind: str, modules: set[str]) -> str:
    """The top-level module of an item's path (`[crate, module, .., name]`); a variant's path
    also names its enum (`[crate, .., Enum, Variant]`). `modules` are the crate's public top-level
    modules: a path through any other (a private module whose items the root re-exports) is the
    root's."""
    owner = path[:-1] if kind == "variant" else path
    return owner[1] if len(owner) > 2 and owner[1] in modules else ROOT_MODULE


def count(doc: dict) -> Counts:
    """The public surface of a rustdoc JSON document."""
    if doc.get("format_version") != FORMAT_VERSION:
        raise FormatMismatch(
            f"rustdoc JSON format {doc.get('format_version')}, this script reads {FORMAT_VERSION}: "
            f"use {NIGHTLY}, or bump NIGHTLY and FORMAT_VERSION together"
        )
    index, paths = doc["index"], doc["paths"]
    public = {key: entry for key, entry in paths.items() if entry["crate_id"] == 0}
    modules = {entry["path"][1] for entry in public.values() if entry["kind"] == "module" and len(entry["path"]) == 2}
    counts: Counts = Counter()
    for key, entry in public.items():
        name = PATH_KINDS.get(entry["kind"])
        if name is None:
            continue
        module = module_of(entry["path"], entry["kind"], modules)
        counts[module, name] += 1
        item = index.get(key)
        if item is None:
            continue
        if entry["kind"] in TYPE_KINDS:
            for impl_id in item["inner"][entry["kind"]]["impls"]:
                impl = index[str(impl_id)]["inner"]["impl"]
                if impl["trait"] is not None or impl["is_synthetic"] or impl["blanket_impl"] is not None:
                    continue
                for member in map(index.get, map(str, impl["items"])):
                    if member is None or member["visibility"] != "public":
                        continue
                    if "function" in member["inner"]:
                        counts[module, METHODS] += 1
                    elif "assoc_const" in member["inner"]:
                        counts[module, ASSOCIATED_CONSTANTS] += 1
        elif entry["kind"] == "trait":
            counts[module, TRAIT_ITEMS] += len(item["inner"]["trait"]["items"])
    return counts


def totals(counts: Counts) -> Counter[str]:
    by_kind: Counter[str] = Counter()
    for (_, kind), value in counts.items():
        by_kind[kind] += value
    return by_kind


def by_module(counts: Counts) -> dict[str, Counter[str]]:
    modules: dict[str, Counter[str]] = {}
    for (module, kind), value in counts.items():
        modules.setdefault(module, Counter())[kind] += value
    return modules


def signed(value: int) -> str:
    return f"+{value}" if value > 0 else str(value)


def table(crate: str, head: Counts, base: Counts | None = None, base_rev: str = "") -> str:
    """The Markdown report: totals by kind, then each module's counts (and changes)."""
    kinds = [kind for kind in KINDS if totals(head)[kind] or (base is not None and totals(base)[kind])]
    lines = [f"Public API of `{crate}`" + (f" (base `{base_rev}`)" if base is not None else ""), ""]
    if base is None:
        lines += ["| kind | count |", "|---|---:|"]
        lines += [f"| {kind} | {totals(head)[kind]} |" for kind in kinds]
    else:
        lines += ["| kind | base | head | Δ |", "|---|---:|---:|---:|"]
        for kind in kinds:
            old, new = totals(base)[kind], totals(head)[kind]
            lines.append(f"| {kind} | {old} | {new} | {signed(new - old)} |")
    head_modules = by_module(head)
    base_modules = by_module(base) if base is not None else {}
    modules = sorted(set(head_modules) | set(base_modules), key=lambda m: (m != ROOT_MODULE, m))
    lines += ["", "| module | " + " | ".join(kinds) + " |", "|---|" + "---:|" * len(kinds)]
    for module in modules:
        new = head_modules.get(module, Counter())
        old = base_modules.get(module, Counter())
        if base is None:
            cells = [str(new[kind]) for kind in kinds]
        else:
            cells = [
                f"{new[kind]} ({signed(new[kind] - old[kind])})" if new[kind] != old[kind] else str(new[kind])
                for kind in kinds
            ]
        lines.append(f"| `{module}` | " + " | ".join(cells) + " |")
    return "\n".join(lines) + "\n"


def document(root: Path, crate: str, toolchain: str, target: Path) -> Counts | None:
    """The public surface of `crate` in the workspace at `root`, or None when it has no such
    crate. Raises CalledProcessError when rustdoc fails."""
    packages = {package["name"]: package for package in crate_test_plan.workspace(str(root / "Cargo.toml"))[0]}
    package = packages.get(crate)
    if package is None:
        return None
    features = product_features(package)
    command = ["cargo", f"+{toolchain}", "rustdoc", "--locked", "-p", crate, "--no-default-features"]
    command += ["--features", ",".join(features)] if features else []
    command += ["--", "-Z", "unstable-options", "--output-format", "json"]
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    subprocess.run(command, cwd=root, env=env, check=True, stdout=sys.stderr)
    output = target / "doc" / f"{crate_test_plan.lib_name(package)}.json"
    return count(json.loads(output.read_text(encoding="utf-8")))


@contextmanager
def worktree(rev: str) -> Iterator[Path]:
    """A temporary detached worktree of the repository at `rev`, removed afterwards."""
    parent = Path(tempfile.mkdtemp(prefix="public-api-base-"))
    path = parent / "checkout"
    try:
        subprocess.run(["git", "worktree", "add", "--detach", "--quiet", str(path), rev], cwd=ROOT, check=True)
        yield path
    finally:
        if path.exists():
            subprocess.run(["git", "worktree", "remove", "--force", str(path)], cwd=ROOT, check=False)
        shutil.rmtree(parent, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("crate")
    parser.add_argument("--base", help="a revision to compare with (built in a temporary worktree)")
    parser.add_argument("--toolchain", default=NIGHTLY, help=f"the toolchain with rustdoc JSON (default: {NIGHTLY})")
    args = parser.parse_args(argv)
    kept = os.environ.get("CARGO_TARGET_DIR")
    target = Path(kept) if kept else Path(tempfile.mkdtemp(prefix="public-api-target-"))
    try:
        head = document(ROOT, args.crate, args.toolchain, target)
        if head is None:
            print(f"error: no workspace crate `{args.crate}`", file=sys.stderr)
            return 1
        base = None
        if args.base:
            with worktree(args.base) as checkout:
                base = document(checkout, args.crate, args.toolchain, target) or Counter()
    except subprocess.CalledProcessError as error:
        print(f"error: `{' '.join(map(str, error.cmd))}` failed", file=sys.stderr)
        return 1
    except FormatMismatch as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    finally:
        if not kept:
            shutil.rmtree(target, ignore_errors=True)
    print(table(args.crate, head, base, args.base or ""), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
