#!/usr/bin/env python3
"""No test-only code inside production code (#490, root AGENTS.md "Rust Conventions").

In every crate's `src/` and in the service template (rendered as cargo-generate would), a `cfg`
that holds only in a test build (`#[cfg(test)]`, `#[cfg(all(test, ..))]`, `#[cfg_attr(test, ..)]`
and `cfg!(test)`) may only sit on a module (`#[cfg(test)] mod tests;`) or on a `use` that brings
something into scope for the test modules. Everywhere else it fails: on a function, method,
constant, static, type, impl or macro, and on a field, variant, parameter, match arm, struct
literal field or statement inside production code. A test helper lives in its test module; a
behaviour is proven from outside, or through a value the caller passes in.

Code that is already test code is not judged: files a test-only `mod x;` declares (and the files
they declare), files with `#![cfg(test)]`, and everything inside a test-only module, function or
other item. A `cfg` that also holds outside tests (`any(test, feature = "test-support")`,
`any(windows, test)`, `not(test)`) is production code compiled for tests too, and is not a
finding; the `pause_point!` hooks are such code.

The sites still to remove are listed in PENDING, one entry per `(file, site)` with the reason and
the issue that removes it. A listed site that is gone fails, so the entry is removed in the PR
that removes the site; test_check_test_only_code.py freezes the table, so it only shrinks.

The check reads the tree-sitter-rust syntax tree (`rust_syntax`): attributes and macro calls are
nodes, so comments and string literals are never code. A file the grammar does not parse fails.

    uv run --locked scripts/ci/check-test-only-code.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

import service_template
from rust_syntax import (
    COMMENTS,
    UnparsableSource,
    attribute_arguments,
    attribute_path,
    cfg_requires_test,
    descendants,
    enclosing_scopes,
    has_ancestor,
    is_test_file,
    is_test_item,
    line,
    name_of,
    parse_checked,
    text,
    token_groups,
)
from tree_sitter import Node

HOW = "move it into the test module, or prove the behaviour from outside (#490)"
FOLDERS = ("crates/*/src/*.rs", "crates/**/src/**/*.rs", "templates/**/src/**/*.rs")

# Where a test-only `cfg` may stay: a module, and a `use` for the test modules.
ALLOWED_TARGETS = frozenset({"mod_item", "use_declaration"})
# An attribute inside these nodes belongs to the node itself (`S { #[cfg(test)] a: 0 }`).
OWNING_PARENTS = frozenset({"field_initializer", "match_arm"})

# (file, site) -> why it is still there and the issue that removes it. Frozen: only shrinks
# (test_check_test_only_code.py holds the set this table started with).
PENDING: dict[tuple[str, str], str] = {
    # aster_forge_auth: the auth agents reshape these files (#490).
    ("crates/aster_forge_auth/src/accounts/first_account.rs", "fn entity_table"): (
        "auth: a migration test's entity table, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/accounts/holds.rs", "fn entity_table"): (
        "auth: a migration test's entity table, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/credentials/password.rs", "fn PasswordHashRuntime::budget_for_tests"): (
        "auth: the hashing budget read back by tests; prove it from outside (#490)"
    ),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const login_flows::COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const identities::COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const pending_flows::COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/mfa/migrations/names.rs", "const RECOVERY_COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/mfa/migrations/names.rs", "const TOTP_COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/mfa/totp.rs", "fn TotpSecret::code_for_time"): (
        "auth: a TOTP code for a chosen time, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/verification/migrations/names.rs", "const COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    ("crates/aster_forge_auth/src/verification/migrations/names.rs", "const COOLDOWN_COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#490)"
    ),
    # aster_forge_tasks: being rewritten in PR #710 (#695).
    ("crates/aster_forge_tasks/src/scheduled/migrations/names.rs", "const COLUMNS"): (
        "tasks: the column list a migration test pins; moves into the test module after PR #710 (#695, #490)"
    ),
}


def is_test_cfg(attribute: Node) -> bool:
    """`#[cfg(P)]` or `#[cfg_attr(P, ..)]` whose predicate `P` holds only in a test build."""
    path = attribute_path(attribute)
    arguments = attribute_arguments(attribute)
    if path not in ("cfg", "cfg_attr") or arguments is None:
        return False
    groups = token_groups(arguments)
    if not groups or (path == "cfg" and len(groups) != 1):
        return False
    return cfg_requires_test(groups[0])


def in_test_code(node: Node) -> bool:
    """Whether `node` is, or sits inside, an item that compiles only in test builds."""
    current: Node | None = node
    while current is not None:
        if current.type not in COMMENTS and is_test_item(current):
            return True
        current = current.parent
    return False


def inline_modules(node: Node) -> list[str]:
    """The inline modules around `node`, outermost first (`a/b` for `mod a { mod b { .. } }`)."""
    names = []
    parent = node.parent
    while parent is not None:
        if parent.type == "mod_item":
            names.append(name_of(parent))
        parent = parent.parent
    return names[::-1]


def module_files(path: str, node: Node) -> tuple[str, str]:
    """The file and the directory of `mod x;` declared at `node` in `path`: next to a crate root
    (`lib.rs`, `main.rs`), else under the directory named after the declaring file, inside its
    inline modules. `src/` has no `mod.rs` and no `#[path]` (RFC 0004)."""
    directory, file = path.rsplit("/", 1)
    if file not in ("lib.rs", "main.rs"):
        directory = f"{directory}/{file.removesuffix('.rs')}"
    module = "/".join([*inline_modules(node), name_of(node)])
    return f"{directory}/{module}.rs", f"{directory}/{module}/"


def test_module_files(path: str, root: Node) -> list[str]:
    """The files and directories of the test-only `mod x;` declarations in a file."""
    found = []
    for module in descendants(root, "mod_item"):
        if module.child_by_field_name("body") is None and in_test_code(module):
            found.extend(module_files(path, module))
    return found


def target_of(attribute_item: Node) -> Node | None:
    """What an outer attribute applies to: the next item, field, statement, ... after it (other
    attributes and comments skipped), or the node that holds it (a struct literal field, an arm)."""
    if attribute_item.parent is not None and attribute_item.parent.type in OWNING_PARENTS:
        return attribute_item.parent
    sibling = attribute_item.next_sibling
    while sibling is not None and (sibling.type == "attribute_item" or sibling.type in COMMENTS):
        sibling = sibling.next_sibling
    return sibling


ITEM_KINDS = {
    "function_item": "fn",
    "function_signature_item": "fn",
    "const_item": "const",
    "static_item": "static",
    "struct_item": "struct",
    "enum_item": "enum",
    "union_item": "union",
    "type_item": "type",
    "trait_item": "trait",
    "macro_definition": "macro",
    "field_declaration": "field",
    "enum_variant": "variant",
}


SCOPES = frozenset({"function_item", "impl_item", "mod_item", "trait_item"})
TYPES = frozenset({"struct_item", "enum_item", "union_item"})


def scopes_of(node: Node) -> list[str]:
    """The functions, impls, modules, traits and types around `node`, outermost first."""
    names = enclosing_scopes(node, SCOPES)
    parent = node.parent
    while parent is not None and parent.type not in SCOPES:
        if parent.type in TYPES:
            return [*names, name_of(parent)]
        parent = parent.parent
    return names


def site(target: Node) -> str:
    """How a finding names its site: `fn Type::method`, `const COLUMNS`, `field Type::name`,
    `impl Sealed for X`, or the statement's kind in its function (`let_declaration in f`)."""
    scopes = scopes_of(target)
    kind = ITEM_KINDS.get(target.type)
    if kind is not None and name_of(target):
        return f"{kind} {'::'.join([*scopes, name_of(target)])}"
    if target.type == "impl_item":
        body = target.child_by_field_name("body")
        header = text(target)[: body.start_byte - target.start_byte] if body is not None else text(target)
        return " ".join(header.split())
    return f"{target.type} in {'::'.join(scopes) or 'the file'}"


def cfg_macro_arguments(root: Node) -> list[Node]:
    """The argument token tree of every `cfg!(..)` call: a call of its own, and one inside another
    macro's arguments (`assert!(cfg!(test))`, `vec![cfg!(test)]`), where the grammar keeps only
    tokens. `macro_rules!` bodies are not read (their tokens are a pattern, not code yet)."""
    found = []
    for arguments in descendants(root, "token_tree"):
        bang = arguments.prev_sibling
        name = bang.prev_sibling if bang is not None else None
        if bang is None or bang.type != "!" or name is None or text(name) != "cfg":
            continue
        if name.type == "identifier" and not has_ancestor(arguments, frozenset({"macro_definition"})):
            found.append(arguments)
    return found


def violations(path: str, root: Node) -> list[tuple[int, str]]:
    """`(line, site)` for each test-only `cfg` outside test code in one file."""
    found = []
    for attribute_item in descendants(root, "attribute_item"):
        attributes = [child for child in attribute_item.named_children if child.type == "attribute"]
        if not any(map(is_test_cfg, attributes)):
            continue
        target = target_of(attribute_item)
        if target is None or target.type in ALLOWED_TARGETS or in_test_code(attribute_item.parent):
            continue
        found.append((line(attribute_item), site(target)))
    for arguments in cfg_macro_arguments(root):
        if in_test_code(arguments):
            continue
        groups = token_groups(arguments)
        if len(groups) == 1 and cfg_requires_test(groups[0]):
            scopes = enclosing_scopes(arguments, SCOPES)
            found.append((line(arguments), f"cfg!(test) in {'::'.join(scopes) or 'the file'}"))
    return sorted(found)


def findings(sources: dict[str, str]) -> list[tuple[str, int, str]]:
    """`(file, line, site)` for every test-only `cfg` outside test code. Raises
    `rust_syntax.UnparsableSource` for a file the grammar does not parse."""
    trees = {path: parse_checked(path, source) for path, source in sources.items()}
    test_prefixes = tuple(prefix for path, tree in trees.items() for prefix in test_module_files(path, tree.root_node))
    found = []
    for path, tree in sorted(trees.items()):
        if path.startswith(test_prefixes) or is_test_file(tree):
            continue
        found.extend((path, number, where) for number, where in violations(path, tree.root_node))
    return found


def tracked_sources(root: Path) -> dict[str, str]:
    """The tracked `src/` files of the crates and the service template, the template rendered."""
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", *FOLDERS],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    sources = {}
    for name in sorted(set(filter(None, listed))):
        source = (root / name).read_text(encoding="utf-8")
        sources[name] = service_template.render(source, root) if name.startswith("templates/") else source
    return sources


def errors(found: list[tuple[str, int, str]], pending: dict[tuple[str, str], str]) -> tuple[list[str], list[str]]:
    """The errors (findings not in `pending`, and `pending` entries whose site is gone) and the
    notes for the pending findings."""
    failures, notes, seen = [], [], set()
    for path, number, where in found:
        reason = pending.get((path, where))
        if reason is None:
            failures.append(f"{path}:{number}: test-only code in production: {where}; {HOW}")
        else:
            seen.add((path, where))
            notes.append(f"{path}:{number}: {where} (pending: {reason})")
    for path, where in sorted(set(pending) - seen):
        failures.append(f"PENDING: `{where}` in {path} is gone; remove the entry ({pending[(path, where)]})")
    return failures, notes


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    try:
        found = findings(tracked_sources(args.root.resolve()))
    except UnparsableSource as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    failures, notes = errors(found, PENDING)
    for note in notes:
        print(f"note: {note}")
    for failure in failures:
        print(f"error: {failure}", file=sys.stderr)
    if failures:
        return 1
    print(f"Test-only code: none in production code outside {len(PENDING)} pending sites.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
