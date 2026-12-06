#!/usr/bin/env python3
"""Reject raw reqwest constructors outside the Forge transport factory, including fixtures.

Every tracked `.rs` file under `crates/`, `templates/` (rendered as cargo-generate would),
`src/`, `tests/` and `examples/`, except `aster_forge_http`'s builder, fails on:

- a call through a path ending in `Client::{builder,new,default}` or
  `ClientBuilder::{builder,new,default}` (any `Client`, not only reqwest's), also as a qualified
  path (`<reqwest::Client>::new()`, `<Client as Default>::default()`);
- a call to `reqwest::get` or `reqwest::blocking::get`, also through a module alias
  (`use reqwest as r; r::get(..)`, `use reqwest::{blocking as b}; b::get(..)`);
- a `use` that imports reqwest's `Client`, `ClientBuilder` or `get`, also through an alias.

The check reads the tree-sitter-rust syntax tree (`rust_syntax`): calls are found in the token
stream, so they are seen inside macro arguments too, and comments and string literals are never
code.

    uv run --locked scripts/ci/check-http-construction.py
"""

from __future__ import annotations

import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path

import service_template
from rust_syntax import descendants, parse, resolutions, text, tokens, use_leaves, visible_bindings
from tree_sitter import Node

ROOT = Path(__file__).resolve().parents[2]
ALLOWED = "crates/aster_forge_http/src/builder.rs"
FOLDERS = ("crates", "templates", "src", "tests", "examples")
CONSTRUCTED = frozenset({"Client", "ClientBuilder"})
CONSTRUCTORS = frozenset({"builder", "new", "default"})
FREE_FUNCTIONS = frozenset({"reqwest::get", "reqwest::blocking::get"})
IMPORTS = FREE_FUNCTIONS | {
    f"reqwest::{module}{name}" for module in ("", "blocking::") for name in ("Client", "ClientBuilder")
}


# Path segments: a name in expression position, or a type name inside `<..>`.
NAMES = ("identifier", "type_identifier")


def path_at(toks: list[Node], index: int) -> tuple[list[Node], int] | None:
    """The path starting at `toks[index]` and the index after it: `a::b::c`, or a qualified
    `<a::B>::c` / `<a::B as Trait>::c` whose segments are the type's then the item's."""
    size = len(toks)
    if toks[index].type == "<":
        segments, cursor = [], index + 1
        while cursor < size and toks[cursor].type in (*NAMES, "::"):
            if toks[cursor].type in NAMES:
                segments.append(toks[cursor])
            cursor += 1
        if cursor < size and toks[cursor].type == "as":
            depth = 1
            while cursor < size and depth:
                cursor += 1
                kind = toks[cursor].type if cursor < size else ""
                depth += {"<": 1, ">": -1}.get(kind, 0)
        if not segments or cursor + 1 >= size or toks[cursor].type != ">" or toks[cursor + 1].type != "::":
            return None
        cursor += 1
    elif toks[index].type in NAMES:
        segments, cursor = [toks[index]], index + 1
    else:
        return None
    while cursor + 1 < size and toks[cursor].type == "::" and toks[cursor + 1].type in NAMES:
        segments.append(toks[cursor + 1])
        cursor += 2
    return segments, cursor


def called_paths(root: Node) -> Iterator[tuple[list[Node], str]]:
    """Each path called in the token stream (`a::b::c(`, `<a::B>::c(`), with its text, macro
    arguments included. A method call (`value.get(`) is not a path."""
    toks = list(tokens(root))
    index = 0
    while index < len(toks):
        before = toks[index - 1].type if index else ""
        # `x.get(` is a method; `Vec<Client>` is a type's generic argument, not a qualified path.
        generic = toks[index].type == "<" and before in (*NAMES, ">")
        found = None if before in (".", "::") or generic else path_at(toks, index)
        if found is None:
            index += 1
            continue
        segments, after = found
        if after < len(toks) and toks[after].type == "(":
            yield segments, "::".join(text(segment) for segment in segments)
        index = max(after, index + 1)


def violations(source: str) -> list[tuple[int, str]]:
    """`(line, expression)` for every forbidden constructor, call and import in `source`."""
    tree = parse(source)
    found = set()
    for run, path in called_paths(tree.root_node):
        segments = path.split("::")
        if len(segments) >= 2 and segments[-2] in CONSTRUCTED and segments[-1] in CONSTRUCTORS:
            found.add((run[0].start_point.row + 1, f"{path}("))
        elif segments[-1] == "get" and resolutions(path, visible_bindings(run[0])) & FREE_FUNCTIONS:
            found.add((run[0].start_point.row + 1, f"{path}("))
    for declaration in descendants(tree.root_node, "use_declaration"):
        visible = visible_bindings(declaration)
        leaves = use_leaves(declaration.child_by_field_name("argument"))
        if any(resolutions(full, visible) & IMPORTS for _, full in leaves):
            found.add((declaration.start_point.row + 1, " ".join(text(declaration).split())))
    return sorted(found)


def tracked_sources(root: Path) -> dict[str, str]:
    """The files to check and their text, templates rendered."""
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", *(f"{folder}/*.rs" for folder in FOLDERS)],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    sources = {}
    for name in sorted(filter(None, listed)):
        if name == ALLOWED:
            continue
        source = (root / name).read_text(encoding="utf-8")
        sources[name] = service_template.render(source, root) if name.startswith("templates/") else source
    return sources


def main() -> int:
    count = 0
    for name, source in tracked_sources(ROOT).items():
        for line, expression in violations(source):
            print(f"{name}:{line}: use aster_forge_http factory: {expression}", file=sys.stderr)
            count += 1
    if count:
        return 1
    print("HTTP construction inventory: no raw constructors outside Forge factory (including tests).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
