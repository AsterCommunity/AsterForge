#!/usr/bin/env python3
"""One public path per item, and module files that match the module tree (RFC 0004, #561).

For every crate's `src/`:

1. **No item is public twice.** A `pub use` may not re-export an item reachable through public
   modules (`pub mod wire; pub use wire::Request;` makes `wire::Request` and `Request` both
   public). A module is either a public path, or private and re-exported by its parent; never
   both. The path is followed through the crate's module tree from `crate::`, `self::`,
   `super::` or a module declared next to the `pub use`, so a re-export from another file of the
   crate counts too, and a private module re-exported under another name (`mod wire_impl; pub use
   wire_impl as wire;`) is public under that name. A `#[doc(hidden)] pub mod` (macro support) is
   not documented, but it is a path all the same: re-exporting from it gives its items a second,
   documented path, so that fails too (#616).
2. **A crate re-exported whole is not re-exported by item too**: `pub use redis;` next to
   `pub use redis::aio::ConnectionManager;` in the same module is two paths for that item. Only
   re-exports in one module are compared.
3. **No Forge crate re-exports another Forge crate's items** (`pub use aster_forge_cache::X`,
   also through a private alias: `use aster_forge_cache as cache; pub use cache::X;`): the caller
   depends on the owning crate (#616). A crate's proc-macro companion (`aster_forge_config`
   re-exporting `aster_forge_config_macros`, which has `proc-macro = true`) is part of it and
   allowed. A `pub use` in a private module is judged too, although its item may never become
   public: the guard does not follow re-exports of re-exports. Neither rustc nor clippy has a lint
   for this (`clippy::pub_use` refuses every `pub use`).
4. **No `#[path]` on a module in `src/`**: the file tree and the module tree agree. Integration
   tests under `tests/` keep `#[path]`, since a test target's root resolves `mod x;` next to
   itself.
5. **No `mod.rs`**: a module with submodules is `x.rs` plus `x/`.
6. **No near-identical sibling names**: two modules declared side by side (in one file or one
   inline module body) may not differ only by an `s` (`account`/`accounts`), a prefix
   (`connection`/`native_connection`) or a suffix (`recovery`/`recovery_file`): one is renamed
   to say what it is, or both move under parents that say it. Test modules (`#[cfg(test)]`,
   `tests` and `*_tests`) are exempt. A pair related by design is listed in ALLOWED_PAIRS with
   its reason; an entry whose pair is gone fails, so the table only holds live pairs.

Known gaps, left to review: macros exported with `#[macro_export]` and re-exported by module,
and paths through `use` bindings other than a crate alias.

Crates still waiting for their layout issue are listed in PENDING with that issue (empty now).
Their findings are printed but don't fail; a listed crate with no findings fails, so the entry is
removed in the PR that fixes it. PENDING_REEXPORTS does the same for rules 1 to 3, one entry per
`(file, re-exported item)` finding with the issue that removes it (#611, #615). Both tables are
frozen: a test asserts each is a subset of its set at #616, so no entry can be added.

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
    descendants,
    is_public,
    is_test_file,
    is_test_item,
    line,
    name_of,
    outer_attributes,
    parse_checked,
    text,
    use_bindings,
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

# (file, re-exported item) -> the issue that removes the finding (rules 1 to 3). Frozen: only
# shrinks (test_check_public_paths.py holds the set at #616).
PENDING_REEXPORTS: dict[tuple[str, str], int] = {
    **{
        ("crates/aster_forge_db/src/lib.rs", item): 611
        for item in (
            "ForgeReady",
            "ForgeStore",
            "NotUtf8",
            "PacketTooSmall",
            "SchemaCheckError",
            "SchemaGap",
            "SchemaOutdated",
            "SchemaPreflight",
            "SchemaPreflightError",
            "StoreNotReady",
            "TableSpec",
            "Utf8Gap",
            "Verified",
        )
    },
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


def module_path(relative: str) -> tuple[str, ...]:
    """The module a file of `src/` holds: `src/lib.rs` -> `()`, `src/a/b.rs` -> `("a", "b")`."""
    inner = relative.split("src/", 1)[-1].removesuffix(".rs")
    parts = tuple(inner.split("/"))
    return () if parts in (("lib",), ("main",)) else parts


def scopes(root, path: tuple[str, ...]):
    """`(container, module path)` for the file and every non-test inline module body in it."""
    stack = [(root, path)]
    while stack:
        node, here = stack.pop()
        yield node, here
        for child in node.named_children:
            if child.type == "mod_item" and not is_test_item(child):
                body = child.child_by_field_name("body")
                if body is not None:
                    stack.append((body, (*here, name_of(child))))


def public_use_leaves(container) -> list[tuple[object, str, str]]:
    return [
        (child, local, full)
        for child in container.named_children
        if child.type == "use_declaration" and is_public(child) and not is_test_item(child)
        for local, full in use_leaves(child.child_by_field_name("argument"))
    ]


def crate_aliases(container) -> dict[str, str]:
    """Local name -> path of the private `use` and `extern crate ... as` bindings of `container`."""
    bindings = {local: full for local, full in use_bindings(container).items() if not local.startswith("*")}
    for node in descendants(container, "extern_crate_declaration"):
        if node.parent == container:
            name, alias = node.child_by_field_name("name"), node.child_by_field_name("alias")
            if name is not None:
                bindings[text(alias) if alias is not None else text(name)] = text(name)
    return bindings


def resolve(full: str, aliases: dict[str, str]) -> list[str]:
    """`full` as segments, its first segment replaced by what a private binding names."""
    segments = [segment for segment in full.split("::") if segment]
    for _ in range(4):
        if not segments or segments[0] not in aliases:
            break
        target = [segment for segment in aliases[segments[0]].split("::") if segment]
        if target == segments[:1] or target == segments:
            break
        segments = target + segments[1:]
    return segments


# Module path -> {child module: "pub" | "hidden" | "private"}.
Modules = dict[tuple[str, ...], dict[str, str]]


def module_tree(trees: dict[str, object]) -> Modules:
    """Every module the crate declares and how it is visible; a private module re-exported by name
    (`pub use wire_impl as wire;`) is public there."""
    modules: Modules = {}
    for relative, tree in trees.items():
        for container, here in scopes(tree.root_node, module_path(relative)):
            declared = modules.setdefault(here, {})
            for child in container.named_children:
                if child.type == "mod_item" and not is_test_item(child):
                    if not is_public(child):
                        declared.setdefault(name_of(child), "private")
                    else:
                        declared[name_of(child)] = "hidden" if is_doc_hidden(child) else "pub"
    for relative, tree in trees.items():
        for container, here in scopes(tree.root_node, module_path(relative)):
            for _, _, full in public_use_leaves(container):
                segments = [segment for segment in full.split("::") if segment and segment != "self"]
                if len(segments) == 1 and modules.get(here, {}).get(segments[0]) == "private":
                    modules[here][segments[0]] = "pub"
    return modules


def twin(segments: list[str], here: tuple[str, ...], modules: Modules) -> tuple[str, str] | None:
    """`(first module, "pub" | "hidden")` when `segments` names an item reachable through public
    modules of this crate, else None."""
    if not segments:
        return None
    if segments[0] == "crate":
        base, rest = (), segments[1:]
    elif segments[0] in ("self", "super"):
        base, rest = here, segments
        while rest and rest[0] in ("self", "super"):
            if rest[0] == "super":
                if not base:
                    return None
                base = base[:-1]
            rest = rest[1:]
    elif segments[0] in modules.get(here, {}):
        base, rest = here, segments
    else:
        return None
    chain = rest[:-1]
    if not chain:
        return None
    # Walk the modules the path names; past the last one (a type, an enum) the item hangs off the
    # module reached, so a public prefix is enough. A private module on the way hides it.
    seen, current = [], base
    for segment in chain:
        visibility = modules.get(current, {}).get(segment)
        if visibility is None:
            break
        if visibility == "private":
            return None
        seen.append(visibility)
        current = (*current, segment)
    if not seen:
        return None
    return chain[0], "hidden" if "hidden" in seen else "pub"


def file_findings(
    relative: str,
    tree,
    crate_name: str,
    modules: Modules,
    proc_macros: frozenset[str] = frozenset(),
) -> list[tuple[str, str]]:
    """`(re-exported item or "", message)` for each finding of one file."""
    findings = []
    test_module = is_test_module_file(relative, tree)
    for container, here in scopes(tree.root_node, module_path(relative)):
        if not test_module:
            findings.extend(("", finding) for finding in sibling_findings(relative, container))
        for child in container.named_children:
            if child.type == "mod_item" and not is_test_item(child) and has_path_attribute(child):
                findings.append(("", f"{relative}:{line(child)}: `#[path]` on `mod {name_of(child)}`; move the file"))
        leaves = public_use_leaves(container)
        aliases = crate_aliases(container)
        declared = modules.get(here, {})
        # External crates re-exported whole here (`pub use redis;`).
        whole_crates = {
            full.removeprefix("::")
            for _, _, full in leaves
            if "::" not in full.removeprefix("::") and full not in declared and full not in ("self", "super", "crate")
        }
        for child, local, full in leaves:
            shown = local.lstrip("*") if local.startswith("*") else local
            segments = resolve(full, aliases)
            owner = segments[0] if segments and segments[0].startswith("aster_forge_") else ""
            companion = owner == f"{crate_name}_macros" and owner in proc_macros
            if owner == crate_name:
                segments = ["crate", *segments[1:]]
            elif owner and not companion:
                findings.append(
                    (
                        shown,
                        f"{relative}:{line(child)}: `{shown}` belongs to `{owner}` and is re-exported here;"
                        f" callers import it from `{owner}`",
                    )
                )
                continue
            found = twin(segments, here, modules)
            if found is not None:
                module, visibility = found
                if visibility == "hidden":
                    message = (
                        f"`{shown}` is re-exported here from `#[doc(hidden)] pub mod {module}`, which is a path"
                        f" too; make `mod {module}` private or drop the re-export"
                    )
                else:
                    message = (
                        f"`{shown}` is public at `{full}` and re-exported here;"
                        f" make `mod {module}` private or drop the re-export"
                    )
                findings.append((shown, f"{relative}:{line(child)}: {message}"))
            elif segments and segments[0] in whole_crates and len(segments) > 1:
                findings.append(
                    (
                        shown,
                        f"{relative}:{line(child)}: `{shown}` is re-exported here and through `pub use {segments[0]}`;"
                        " keep one path",
                    )
                )
    return findings


def source_findings(
    sources: dict[str, str], crate_name: str, proc_macros: frozenset[str] = frozenset()
) -> list[tuple[str, str, str]]:
    """`(file, re-exported item or "", message)` for each finding of one crate's sources."""
    trees = {relative: parse_checked(relative, source) for relative, source in sources.items()}
    modules = module_tree(trees)
    return [
        (relative, item, message)
        for relative, tree in trees.items()
        for item, message in file_findings(relative, tree, crate_name, modules, proc_macros)
    ]


def manifest_value(crate: Path, key: str) -> str:
    """The first `key = value` of the crate's Cargo.toml, unquoted, or `""`."""
    for manifest_line in (crate / "Cargo.toml").read_text(encoding="utf-8").splitlines():
        name, _, value = manifest_line.partition("=")
        if name.strip() == key:
            return value.strip().strip('"')
    return ""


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


def crate_findings(root: Path, crate: Path, proc_macros: frozenset[str] = frozenset()) -> list[tuple[str, str, str]]:
    """`(file, re-exported item or "", message)` for each finding of one crate."""
    findings, sources = [], {}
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
        sources[relative] = path.read_text(encoding="utf-8")
    findings.extend(source_findings(sources, manifest_value(crate, "name") or crate.name, proc_macros))
    return findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    root = args.root.resolve()
    errors, pending_notes = [], []
    crates = crate_dirs(root)
    proc_macros = frozenset(
        manifest_value(crate, "name") for crate in crates if manifest_value(crate, "proc-macro") == "true"
    )
    try:
        results = {str(crate.relative_to(root)): crate_findings(root, crate, proc_macros) for crate in crates}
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
