#!/usr/bin/env python3
"""One public path per item, and module files that match the module tree (RFC 0004, #561).

For every crate's `src/`:

1. **No item is public twice.** A `pub use` may not re-export from a `pub mod` declared next to
   it (`pub mod wire; pub use wire::Request;` makes `wire::Request` and `Request` both public).
   A module is either a public path, or private and re-exported by its parent; never both. A
   `#[doc(hidden)] pub mod` (macro support) is not documented, but it is a path all the same:
   re-exporting from it gives its items a second, documented path, so that fails too (#616).
   Likewise a crate re-exported whole (`pub use redis;`) next to a re-export of one of its items
   (`pub use redis::aio::ConnectionManager;`) is two paths for that item.
5. **No Forge crate re-exports another Forge crate's items** (`pub use aster_forge_cache::X`):
   the caller depends on the owning crate (#616). A crate's proc-macro companion
   (`aster_forge_config` re-exporting `aster_forge_config_macros`) is part of it and allowed.
   Neither rustc nor clippy has a lint for this (`clippy::pub_use` refuses every `pub use`).
2. **No `#[path]` on a module in `src/`**: the file tree and the module tree agree. Integration
   tests under `tests/` keep `#[path]`, since a test target's root resolves `mod x;` next to
   itself.
3. **No `mod.rs`**: a module with submodules is `x.rs` plus `x/`.
4. **No near-identical sibling names**: two modules declared side by side (in one file or one
   inline module body) may not differ only by an `s` (`account`/`accounts`), a prefix
   (`connection`/`native_connection`) or a suffix (`recovery`/`recovery_file`): one is renamed
   to say what it is, or both move under parents that say it. Test modules (`#[cfg(test)]`,
   `tests` and `*_tests`) are exempt. A pair related by design is listed in ALLOWED_PAIRS with
   its reason; an entry whose pair is gone fails, so the table only holds live pairs.

Crates still waiting for their layout issue are listed in PENDING with that issue. Their findings
are printed but don't fail; a listed crate with no findings fails, so the entry is removed in the
PR that fixes it. PENDING_REEXPORTS does the same per re-export for rules 1 and 5 (#616): an
entry is one `(file, name)` finding and the issue that removes it; an entry with no finding left
fails, and no entry may be added.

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
    is_test_file,
    is_test_item,
    line,
    name_of,
    outer_attributes,
    parse_checked,
    text,
    use_leaves,
)

# crate directory (relative to the repository) -> the layout issue that removes its findings.
PENDING: dict[str, int] = {}

# Sibling pairs rule 4 allows, related by design: (declaring file, one module, the other) -> why.
# A pair that only needs a better name is renamed instead.
ALLOWED_PAIRS: dict[tuple[str, str, str], str] = {
    ("crates/aster_forge_middleware/src/lib.rs", "metrics", "metrics_auth"): (
        "metrics_auth guards the scrape endpoint metrics serves: its own feature (`metrics-auth`,"
        " Actix only), related to metrics by design (RFC 0004 rule 4's example)"
    ),
}

# (file, re-exported name) -> the issue that removes the finding (rules 1 and 5). Only shrinks.
PENDING_REEXPORTS: dict[tuple[str, str], int] = {
    ("crates/aster_forge_db/src/lib.rs", "schema"): 611,
    ("crates/aster_forge_db/src/schema.rs", "ReverseDns"): 611,
    ("crates/aster_forge_db/src/sort.rs", "SortOrder"): 611,
    ("crates/aster_forge_db_migration/src/lib.rs", "ForgeReady"): 611,
    ("crates/aster_forge_redis/src/lib.rs", "ConnectionManager"): 611,
    ("crates/aster_forge_middleware/src/rate_limit.rs", "GcraLimitConfig"): 615,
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


def near_identical(one: str, other: str) -> bool:
    """Whether `other` is `one` plus `s`, or begins with `one_`, or ends with `_one`."""
    return other == f"{one}s" or other.startswith(f"{one}_") or other.endswith(f"_{one}")


def is_test_name(name: str) -> bool:
    return name == "tests" or name.endswith("_tests")


def sibling_pairs(container) -> list[tuple[str, str, object]]:
    """`(one, other, node of other)` for each near-identical pair declared directly in `container`."""
    modules = {}
    for child in container.named_children:
        if child.type == "mod_item" and not is_test_item(child) and not is_test_name(name_of(child)):
            modules.setdefault(name_of(child), child)
    return [
        (one, other, modules[other])
        for one in sorted(modules)
        for other in sorted(modules)
        if one != other and near_identical(one, other)
    ]


def is_test_module_file(relative: str, tree) -> bool:
    """Whether the file is a test module: `tests.rs`, `*_tests.rs`, a file under a `tests/`
    directory of `src/`, or one with `#![cfg(test)]`."""
    path = Path(relative)
    return is_test_name(path.stem) or "tests" in path.parts[:-1] or is_test_file(tree)


def sibling_findings(relative: str, container) -> list[str]:
    """Rule 4 for the modules declared directly in `container`."""
    return [
        f"{relative}:{line(node)}: modules `{one}` and `{other}` differ only by a plural, prefix or"
        " suffix; rename one to say what it is, or list the pair in ALLOWED_PAIRS with its reason"
        for one, other, node in sibling_pairs(container)
        if (relative, one, other) not in ALLOWED_PAIRS
    ]


def allowed_pair_exists(root: Path, declaring: str, one: str, other: str) -> bool:
    path = root / declaring
    if not path.is_file():
        return False
    tree = parse_checked(declaring, path.read_text(encoding="utf-8"))
    return any(
        (found_one, found_other) == (one, other)
        for container in containers(tree.root_node)
        for found_one, found_other, _ in sibling_pairs(container)
    )


def first_segment(path: str) -> str:
    segments = [segment for segment in path.split("::") if segment]
    while segments and segments[0] == "self":
        segments.pop(0)
    return segments[0] if segments else ""


def forge_crate(path: str) -> str:
    """The `aster_forge_*` crate a `use` path starts from, or `""`."""
    first = first_segment(path.removeprefix("::"))
    return first if first.startswith("aster_forge_") else ""


def file_findings(relative: str, source: str, is_crate_root: bool, crate_name: str = "") -> list[tuple[str, str]]:
    """`(re-exported name or "", message)` for each finding of one file."""
    findings = []
    tree = parse_checked(relative, source)
    test_module = is_test_module_file(relative, tree)
    for container in containers(tree.root_node):
        if not test_module:
            findings.extend(("", finding) for finding in sibling_findings(relative, container))
        public_modules, hidden_modules, declared = {}, {}, set()
        for child in container.named_children:
            if child.type != "mod_item" or is_test_item(child):
                continue
            declared.add(name_of(child))
            if has_path_attribute(child):
                findings.append(("", f"{relative}:{line(child)}: `#[path]` on `mod {name_of(child)}`; move the file"))
            if is_public(child):
                (hidden_modules if is_doc_hidden(child) else public_modules)[name_of(child)] = child
        leaves = [
            (child, local, full)
            for child in container.named_children
            if child.type == "use_declaration" and is_public(child) and not is_test_item(child)
            for local, full in use_leaves(child.child_by_field_name("argument"))
        ]
        # External crates re-exported whole here (`pub use redis;`).
        whole_crates = {
            full.removeprefix("::")
            for _, _, full in leaves
            if "::" not in full.removeprefix("::") and full not in declared and full not in ("self", "super", "crate")
        }
        for child, local, full in leaves:
            shown = local.lstrip("*") if local.startswith("*") else local
            owner = forge_crate(full)
            if owner and owner != crate_name and owner != f"{crate_name}_macros":
                findings.append(
                    (
                        shown,
                        f"{relative}:{line(child)}: `{shown}` belongs to `{owner}` and is re-exported here;"
                        f" callers import it from `{owner}`",
                    )
                )
                continue
            path = full
            if path.startswith("crate::"):
                if not (is_crate_root and container.type == "source_file"):
                    continue
                path = path.removeprefix("crate::")
            module = first_segment(path)
            if module in public_modules:
                findings.append(
                    (
                        shown,
                        f"{relative}:{line(child)}: `{shown}` is public at `{full}` and re-exported here;"
                        f" make `mod {module}` private or drop the re-export",
                    )
                )
            elif module in hidden_modules:
                findings.append(
                    (
                        module,
                        f"{relative}:{line(child)}: `{shown}` is re-exported here from `#[doc(hidden)] pub mod"
                        f" {module}`, which is a path too; make `mod {module}` private or drop the re-export",
                    )
                )
            elif module in whole_crates and "::" in path.removeprefix("::"):
                findings.append(
                    (
                        shown,
                        f"{relative}:{line(child)}: `{shown}` is re-exported here and through `pub use {module}`;"
                        " keep one path",
                    )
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


def crate_name(crate: Path) -> str:
    for manifest_line in (crate / "Cargo.toml").read_text(encoding="utf-8").splitlines():
        key, _, value = manifest_line.partition("=")
        if key.strip() == "name":
            return value.strip().strip('"')
    return crate.name


def crate_findings(root: Path, crate: Path) -> list[tuple[str, str, str]]:
    """`(file, re-exported name or "", message)` for each finding of one crate."""
    findings = []
    name_of_crate = crate_name(crate)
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
            findings.append(
                (relative, "", f"{relative}: `mod.rs`; use `{path.parent.name}.rs` next to `{path.parent.name}/`")
            )
        source = path.read_text(encoding="utf-8")
        is_crate_root = name in ("src/lib.rs", "src/main.rs")
        findings.extend(
            (relative, reexported, message)
            for reexported, message in file_findings(relative, source, is_crate_root, name_of_crate)
        )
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
    pending_seen = set()
    for crate, found in results.items():
        findings = []
        for relative, reexported, message in found:
            issue = PENDING_REEXPORTS.get((relative, reexported))
            if issue is None:
                findings.append(message)
            else:
                pending_seen.add((relative, reexported))
                pending_notes.append(f"{message} (pending #{issue})")
        issue = PENDING.get(crate)
        if issue is None:
            errors.extend(findings)
        elif findings:
            pending_notes.append(f"{crate}: {len(findings)} findings, pending #{issue}")
        else:
            errors.append(f"{crate}: no findings left; remove it from PENDING (#{issue})")
    for (relative, reexported), issue in PENDING_REEXPORTS.items():
        if (relative, reexported) not in pending_seen:
            errors.append(
                f"PENDING_REEXPORTS: `{reexported}` in {relative} is no longer re-exported; remove the entry (#{issue})"
            )
    for crate in PENDING:
        if crate not in results:
            errors.append(f"{crate}: listed in PENDING but not a crate")
    for declaring, one, other in ALLOWED_PAIRS:
        if not allowed_pair_exists(root, declaring, one, other):
            errors.append(f"ALLOWED_PAIRS: `{one}`/`{other}` is not declared in {declaring}; remove the entry")
    for note in pending_notes:
        print(f"note: {note}")
    for error in errors:
        print(f"error: {error}; {HOW}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
