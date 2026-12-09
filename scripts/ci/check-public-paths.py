#!/usr/bin/env python3
"""One public path per item, and module files that match the module tree (RFC 0004, #561).

For every crate's `src/`:

1. **No item is public twice.** A `pub use` may not re-export from a `pub mod` declared next to
   it (`pub mod wire; pub use wire::Request;` makes `wire::Request` and `Request` both public).
   A module is either a public path, or private and re-exported by its parent; never both. A
   `#[doc(hidden)] pub mod` is not a public path (macro support) and is exempt.
2. **No `#[path]` on a module in `src/`**: the file tree and the module tree agree. Integration
   tests under `tests/` keep `#[path]`, since a test target's root resolves `mod x;` next to
   itself.
3. **No `mod.rs`**: a module with submodules is `x.rs` plus `x/`.

Crates still waiting for their layout issue are listed in PENDING with that issue. Their findings
are printed but don't fail; a listed crate with no findings fails, so the entry is removed in the
PR that fixes it.

    uv run --locked scripts/ci/check-public-paths.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

from rust_syntax import (
    UnparsableSource,
    attribute_path,
    is_public,
    is_test_item,
    line,
    name_of,
    outer_attributes,
    parse_checked,
    text,
    use_leaves,
)

# crate directory (relative to the repository) -> the layout issue that removes its findings.
PENDING: dict[str, int] = {
    "crates/aster_forge_audit": 557,
    "crates/aster_forge_auth": 548,
    "crates/aster_forge_cloud_files/core": 556,
    "crates/aster_forge_config": 550,
    "crates/aster_forge_db": 549,
    "crates/aster_forge_db_migration": 557,
    "crates/aster_forge_external_auth": 552,
    "crates/aster_forge_mail": 557,
    "crates/aster_forge_middleware": 554,
    "crates/aster_forge_observability": 557,
    "crates/aster_forge_process": 557,
    "crates/aster_forge_runtime": 557,
    "crates/aster_forge_storage_core": 557,
    "crates/aster_forge_tasks": 551,
    "crates/aster_forge_webdav": 553,
}

HOW = "RFC 0004 (docs/src/content/docs/en/rfcs/0004-public-paths-and-module-layout.md)"


def is_doc_hidden(node) -> bool:
    for attribute in outer_attributes(node):
        if attribute_path(attribute) == "doc":
            arguments = attribute.child_by_field_name("arguments")
            if arguments is not None and "hidden" in text(arguments):
                return True
    return False


def has_path_attribute(node) -> bool:
    return any(attribute_path(attribute) == "path" for attribute in outer_attributes(node))


def containers(root):
    """The file and every inline module body in it, outermost first."""
    stack = [root]
    while stack:
        node = stack.pop()
        yield node
        for child in node.named_children:
            if child.type == "mod_item" and not is_test_item(child):
                body = child.child_by_field_name("body")
                if body is not None:
                    stack.append(body)


def first_segment(path: str) -> str:
    segments = [segment for segment in path.split("::") if segment]
    while segments and segments[0] == "self":
        segments.pop(0)
    return segments[0] if segments else ""


def file_findings(relative: str, source: str, is_crate_root: bool) -> list[str]:
    findings = []
    tree = parse_checked(relative, source)
    for container in containers(tree.root_node):
        public_modules = {}
        for child in container.named_children:
            if child.type != "mod_item" or is_test_item(child):
                continue
            if has_path_attribute(child):
                findings.append(f"{relative}:{line(child)}: `#[path]` on `mod {name_of(child)}`; move the file")
            if is_public(child) and not is_doc_hidden(child):
                public_modules[name_of(child)] = child
        for child in container.named_children:
            if child.type != "use_declaration" or not is_public(child) or is_test_item(child):
                continue
            for local, full in use_leaves(child.child_by_field_name("argument")):
                path = full
                if path.startswith("crate::"):
                    if not (is_crate_root and container.type == "source_file"):
                        continue
                    path = path.removeprefix("crate::")
                module = first_segment(path)
                if module in public_modules:
                    shown = local.lstrip("*") if local.startswith("*") else local
                    findings.append(
                        f"{relative}:{line(child)}: `{shown}` is public at `{full}` and re-exported here;"
                        f" make `mod {module}` private or drop the re-export"
                    )
    return findings


def crate_dirs(root: Path) -> list[Path]:
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", "crates/*Cargo.toml", "crates/**/Cargo.toml"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    return sorted(
        {(root / name).parent for name in filter(None, listed) if (root / name).parent.joinpath("src").is_dir()}
    )


def crate_findings(root: Path, crate: Path) -> list[str]:
    findings = []
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", "src/*.rs", "src/**/*.rs"],
        cwd=crate,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    for name in sorted(filter(None, listed)):
        path = crate / name
        relative = str(path.relative_to(root))
        if path.name == "mod.rs":
            findings.append(f"{relative}: `mod.rs`; use `{path.parent.name}.rs` next to `{path.parent.name}/`")
        source = path.read_text(encoding="utf-8")
        is_crate_root = name in ("src/lib.rs", "src/main.rs")
        findings.extend(file_findings(relative, source, is_crate_root))
    return findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    root = args.root.resolve()
    errors, pending_notes = [], []
    try:
        results = {str(crate.relative_to(root)): crate_findings(root, crate) for crate in crate_dirs(root)}
    except UnparsableSource as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    for crate, findings in results.items():
        issue = PENDING.get(crate)
        if issue is None:
            errors.extend(findings)
        elif findings:
            pending_notes.append(f"{crate}: {len(findings)} findings, pending #{issue}")
        else:
            errors.append(f"{crate}: no findings left; remove it from PENDING (#{issue})")
    for crate in PENDING:
        if crate not in results:
            errors.append(f"{crate}: listed in PENDING but not a crate")
    for note in pending_notes:
        print(f"note: {note}")
    for error in errors:
        print(f"error: {error}; {HOW}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
