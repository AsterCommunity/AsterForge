#!/usr/bin/env python3
"""Reject the backend bind-limit literals outside `aster_forge_db::bind_limit` (#902).

`bind_limit` is the one source of each backend's bind-parameter limit: SQLite 32,766, PostgreSQL
and MySQL 65,535. A statement binding more values than its backend accepts fails as a whole
before it does anything, so a store that hard-codes one of these numbers as a per-statement row
cap compiles everywhere and fails at runtime, on the backend it did not measure — the farthest
possible time and place for that failure (`--no-default-features --features sqlite` ships, and
the store's 65,535 row cap breaks it). The rule lives in `bind_limit.rs`'s docs; this guard
makes it mechanical.

The guard fails an integer literal spelled 65535 or 32766 (digit separators aside) in tracked
production Rust under `crates/`, outside the owner file `crates/aster_forge_db/src/bind_limit.rs`,
unless its site is signed in `EXEMPT` with its reason. It reads the tree-sitter-rust syntax tree
(`rust_syntax`, with the error-type check's test-file machinery): comments, string literals and
test-only code never count, and literals inside macro bodies are token trees a syntax tree does
not see. Its scope is exactly these two numbers: an arbitrary batch size (500, 999, ...) is a
statement-shape choice review judges, and computed or hex spellings (`u16::MAX`, `0xFFFF`) are
not chased — the guard stops realistic mistakes, review covers deliberate bypasses
(engineering-standards §1.6).

    uv run --locked scripts/ci/check-bind-limits.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

from error_types.repository import crate_dirs_with_layer, is_test_path, module_files
from error_types.rules import production_nodes, test_modules
from rust_syntax import UnparsableSource, is_test_file, line, name_of, parse_checked, text
from tree_sitter import Node

OWNER = "crates/aster_forge_db/src/bind_limit.rs"
LIMITS = frozenset({"32766", "65535"})
HOW = (
    "use aster_forge_db::bind_limit (`max_bind_parameters` / `items_per_statement`), or sign the "
    "site in EXEMPT with its reason (#902)"
)

# Sites where a backend limit legitimately reaches outside the owner file, `(file, binding)` ->
# why. A binding is the const or static the literal defines, or the function it sits in. Each
# entry must still match a scanned site: a stale entry fails the check, so this table only
# shrinks.
EXEMPT: dict[tuple[str, str], str] = {
    ("crates/aster_forge_audit/src/store.rs", "AUDIT_LOG_DETAILS_MAX_BYTES"): (
        "a value-size cap, not a row count: MySQL's TEXT holds 65,535 bytes, the cap applies on "
        "every backend so all three accept the same record, and the value is one bound parameter "
        "however long — no statement's parameter count scales with it"
    ),
    ("crates/aster_forge_config/src/system/store.rs", "SYSTEM_CONFIG_VALUE_MAX_BYTES"): (
        "a value-size cap, not a row count: the value column is sized to MySQL's TEXT, the cap "
        "applies on every backend so all three accept the same value, and the value is one bound "
        "parameter however long — no statement's parameter count scales with it"
    ),
    ("crates/aster_forge_mail/src/config.rs", "MAX"): (
        "an SMTP port range (1..=65535, u16's span), not a statement size; nothing binds rows with it"
    ),
    ("crates/aster_forge_tasks/src/queue/store/entity/task.rs", "LAST_ERROR_MAX_BYTES"): (
        "a value-size cap, not a row count: the longest failure message the store keeps (its own "
        "readable cap, at the TEXT byte width the other domains also size message caps to); the "
        "value is one bound parameter however long — no statement's parameter count scales with it"
    ),
}


def binding(literal: Node) -> str:
    """The declaration a literal sits in, for the EXEMPT key: the const or static it defines, or
    the function chain it appears in; `-` when neither holds."""
    chain: list[str] = []
    node = literal.parent
    while node is not None:
        if node.type in ("const_item", "static_item", "function_item"):
            chain.append(name_of(node))
            break
        node = node.parent
    return "::".join(reversed(chain)) or "-"


def literal_sites(name: str, source: str) -> tuple[list[Node], list[str]]:
    """The backend-limit literals of one file's production code, and the paths of the test-only
    `mod x;` it declares. Raises `rust_syntax.UnparsableSource` when the file does not parse."""
    tree = parse_checked(name, source)
    modules: list[str] = []
    nodes = list(production_nodes(tree.root_node, modules))
    if is_test_file(tree):
        # Every module such a file declares is test-only too.
        test_modules(tree.root_node, modules)
        return [], modules
    return [node for node in nodes if node.type == "integer_literal" and text(node).replace("_", "") in LIMITS], modules


def literal_error(name: str, literal: Node) -> str:
    """The one error an unsigned backend-limit literal produces."""
    return (
        f"{name}:{line(literal)}: `{text(literal)}` is a backend bind limit (SQLite 32,766, "
        f"PostgreSQL/MySQL 65,535) outside bind_limit.rs; {HOW}"
    )


def repository_errors(root: Path) -> tuple[list[str], set[tuple[str, str]], int]:
    """One error per literal outside a signed site and per stale EXEMPT entry, the signed sites
    seen, and the files scanned. Raises `rust_syntax.UnparsableSource` for a file the grammar
    does not parse."""
    listed = subprocess.run(
        ["git", "ls-files", "-z", "crates/*.rs"], cwd=root, check=True, capture_output=True, text=True
    ).stdout.split("\0")
    test_crates = tuple(crate_dirs_with_layer(root, "test"))
    results: dict[str, tuple[list[Node], list[str]]] = {}
    for name in sorted(filter(None, listed)):
        if name == OWNER or name.startswith(test_crates) or is_test_path(name):
            continue
        results[name] = literal_sites(name, (root / name).read_text(encoding="utf-8", errors="replace"))
    # Test-only `mod x;` declarations first, so the declared files (and their children) are skipped.
    test_prefixes = tuple(
        prefix for name, (_, modules) in results.items() for module in modules for prefix in module_files(name, module)
    )
    seen: set[tuple[str, str]] = set()
    errors: list[str] = []
    scanned = 0
    for name, (sites, _modules) in results.items():
        if name.startswith(test_prefixes):
            continue
        scanned += 1
        for literal in sites:
            site = (name, binding(literal))
            seen.add(site)
            if site not in EXEMPT:
                errors.append(literal_error(name, literal))
    for name, site in sorted(EXEMPT):
        if (name, site) not in seen:
            errors.append(f"{name}: stale EXEMPT entry `{site}`; remove it (the table only shrinks)")
    return errors, seen, scanned


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    try:
        errors, seen, scanned = repository_errors(args.root)
    except UnparsableSource as error:
        print(f"error: {error}; the bind-limit literals cannot be checked", file=sys.stderr)
        return 1
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} bind-limit problem(s); {HOW}", file=sys.stderr)
        return 1
    print(f"bind limits: {scanned} files follow the bind_limit rule; {len(seen)} exempt site(s) signed (#902)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
