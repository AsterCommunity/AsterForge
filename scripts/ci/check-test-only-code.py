#!/usr/bin/env python3
"""No test-only code inside production code (#490, root AGENTS.md "Rust Conventions").

In every crate's `src/` and in the service template (rendered as cargo-generate would), a `cfg`
that makes code differ between test and production builds is judged:

- one that holds only in a test build (`#[cfg(test)]`, `#[cfg(all(test, ..))]`,
  `#[cfg(not(not(test)))]`) may only sit on a module (`#[cfg(test)] mod tests;`) or on a `use`
  that brings something into scope for the test modules, both at module level (in a file or an
  inline module's body, never in a function);
- one that never holds in a test build (`#[cfg(not(test))]`, `#[cfg(not(any(test, ..)))]`) is
  production code the tests skip, and fails everywhere;
- `#[cfg_attr(P, ..)]` with either kind of `P` may only add lint attributes (`expect`, `allow`,
  `warn`, `deny`, `forbid`); a `cfg` or `cfg_attr` nested in it is judged with both predicates;
- `cfg!(P)` with either kind of `P` fails, also as `std::cfg!` and inside another macro's
  arguments.

Everywhere else such a `cfg` fails: on a function, method, constant, static, type, impl or
macro, on a field, variant, parameter, match arm, struct literal field or statement, as an inner
attribute (`#![..]`), and inside a macro's tokens (`thread_local!`, `tokio::select!` arms,
`macro_rules!` bodies). A test helper lives in its test module; a behaviour is proven from
outside, or through a value the caller passes in. A `cfg` that holds in some builds of both
kinds (`any(test, feature = "test-support")`, `any(windows, test)`) is production code compiled
for tests too, and is not a finding.

Code that is already test code is not judged: files a test-only `mod x;` declares (and the files
they declare), files with `#![cfg(test)]`, and everything inside a test-only module, function or
other item.

The sites still to remove are listed in PENDING, one entry per `(file, site)` with the reason and
the issue or PR that removes it; ALLOWED holds the sites that stay, with their reason. An entry
whose site is gone fails, so it is removed in the PR that removes the site;
test_check_test_only_code.py freezes both tables, so they only shrink.

The check reads the tree-sitter-rust syntax tree (`rust_syntax`): attributes and macro calls are
nodes, and inside macro arguments the attribute and `cfg!` tokens are matched, so comments and
string literals are never code. A file the grammar does not parse fails.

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
    cfg_value,
    descendants,
    enclosing_scopes,
    is_test_file,
    is_test_item,
    line,
    name_of,
    outer_attributes,
    parse_checked,
    text,
    token_groups,
)
from tree_sitter import Node

HOW = "move it into the test module, or prove the behaviour from outside (#490)"
FOLDERS = ("crates/*/src/*.rs", "crates/**/src/**/*.rs", "templates/**/src/**/*.rs")

# Where a `cfg` that holds only in test builds may stay: a module, and a `use` for the test
# modules, at module level.
ALLOWED_TARGETS = frozenset({"mod_item", "use_declaration"})
# Attributes a test-dependent `cfg_attr` may add: lints change no code.
LINTS = frozenset({"allow", "expect", "warn", "deny", "forbid"})
# An attribute inside these nodes belongs to the node itself (`S { #[cfg(test)] a: 0 }`).
OWNING_PARENTS = frozenset({"field_initializer", "match_arm"})

# (file, site) -> why it stays. Frozen: only shrinks.
ALLOWED: dict[tuple[str, str], str] = {
    ("crates/aster_forge_db/src/pause_point.rs", "macro pause_point"): (
        "the pause points' no-op expansion outside test and test-support builds, the counterpart of the hook #490 keeps"
    ),
}

# (file, site) -> why it is still there and the issue that removes it. Frozen: only shrinks
# (test_check_test_only_code.py holds the set this table started with).
PENDING: dict[tuple[str, str], str] = {
    # aster_forge_auth: the test-only items of the public API audit (#612).
    ("crates/aster_forge_auth/src/accounts/first_account.rs", "fn entity_table"): (
        "auth: a migration test's entity table, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/accounts/holds.rs", "fn entity_table"): (
        "auth: a migration test's entity table, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/credentials/password.rs", "fn PasswordHashRuntime::budget_for_tests"): (
        "auth: the hashing budget read back by tests; prove it from outside (#612, item 1)"
    ),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const login_flows::COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const identities::COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/external/store/migrations/names.rs", "const pending_flows::COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/mfa/migrations/names.rs", "const RECOVERY_COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/mfa/migrations/names.rs", "const TOTP_COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/mfa/totp.rs", "fn TotpSecret::code_for_time"): (
        "auth: a TOTP code for a chosen time, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/verification/migrations/names.rs", "const COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    ("crates/aster_forge_auth/src/verification/migrations/names.rs", "const COOLDOWN_COLUMNS"): (
        "auth: the column list a migration test pins, moves into the test module (#612)"
    ),
    # aster_forge_tasks: rewritten by PR #710 (#695).
    ("crates/aster_forge_tasks/src/scheduled/migrations/names.rs", "const COLUMNS"): (
        "tasks: the column list a migration test pins; moves into the test module in or after PR #710"
    ),
}


# A condition: the value of the `cfg`s around some code in a test build and in a non-test build
# (`True`, `False`, or `None` when other options decide).
Condition = tuple[bool | None, bool | None]
ALWAYS: Condition = (True, True)


def conjoin(one: bool | None, other: bool | None) -> bool | None:
    """Three-valued `and`."""
    if one is False or other is False:
        return False
    return True if one and other else None


def disjoin(one: bool | None, other: bool | None) -> bool | None:
    """Three-valued `or`."""
    if one is True or other is True:
        return True
    return False if one is False and other is False else None


def negate(value: bool | None) -> bool | None:
    return None if value is None else not value


def attribute_parts(tokens: list[Node]) -> tuple[str, Node | None]:
    """The name and the argument token tree of an attribute written as tokens (`expect(..)`,
    `cfg(test)`, `path = ".."`)."""
    name = ""
    for token in tokens:
        if token.type in ("token_tree", "="):
            arguments = token if token.type == "token_tree" else None
            return name, arguments
        name += text(token)
    return name, None


def effects(name: str, arguments: Node | None, condition: Condition = ALWAYS) -> list[tuple[Condition, str]]:
    """`(condition, kind)` for what an attribute applied under `condition` does, `kind` being
    `cfg`, `lint` or `other`. For `cfg(Q)` the condition is when the code is compiled: always
    where the attribute does not apply, else where `Q` holds (`cfg_attr(P, cfg(Q))` keeps the code
    where `not(P) or Q`); for the others it is when the attribute applies. A `cfg_attr(P, ..)`
    applies each of its attributes where `P` also holds, recursively."""
    groups = token_groups(arguments) if arguments is not None else []
    if name == "cfg" and len(groups) == 1:
        kept = tuple(
            disjoin(negate(applies), cfg_value(groups[0], test))
            for applies, test in zip(condition, (True, False), strict=True)
        )
        return [(kept, "cfg")]
    if name == "cfg_attr" and len(groups) >= 2:
        inner = tuple(
            conjoin(applies, cfg_value(groups[0], test)) for applies, test in zip(condition, (True, False), strict=True)
        )
        return [found for group in groups[1:] for found in effects(*attribute_parts(group), inner)]
    return [(condition, "lint" if name in LINTS else "other")]


def requires_test(condition: Condition) -> bool:
    return condition[1] is False


def excludes_test(condition: Condition) -> bool:
    return condition[0] is False


def is_module_level(node: Node) -> bool:
    """Whether `node` sits in a file or an inline module's body, not in a function or block."""
    parent = node.parent
    return parent is not None and (
        parent.type == "source_file"
        or (parent.type == "declaration_list" and parent.parent is not None and parent.parent.type == "mod_item")
    )


def judged(found: list[tuple[Condition, str]], allowed_target: bool) -> bool:
    """Whether an attribute with these effects is a finding; `allowed_target` when it sits on a
    module or `use` at module level."""
    for condition, kind in found:
        requires, excludes = requires_test(condition), excludes_test(condition)
        if not (requires or excludes) or kind == "lint":
            continue
        if requires and not excludes and kind == "cfg" and allowed_target:
            continue
        return True
    return False


def is_allowed_target(target: Node | None) -> bool:
    return target is not None and target.type in ALLOWED_TARGETS and is_module_level(target)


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


def path_attribute(node: Node) -> str | None:
    """The file a `#[path = ".."]` on a module names, or None."""
    for attribute in outer_attributes(node):
        value = attribute.child_by_field_name("value")
        if attribute_path(attribute) == "path" and value is not None and value.type == "string_literal":
            return text(value).strip('"')
    return None


def module_files(path: str, node: Node) -> tuple[str, ...]:
    """The file and the directory of `mod x;` declared at `node` in `path`: next to a crate root
    (`lib.rs`, `main.rs`), else under the directory named after the declaring file, inside its
    inline modules; with `#[path = ".."]` (test modules only, RFC 0004), the file it names,
    relative to the declaring file's directory. `src/` has no `mod.rs`."""
    directory, file = path.rsplit("/", 1)
    named = path_attribute(node)
    if named is not None and not inline_modules(node):
        target = f"{directory}/{named}"
        return target, f"{target.removesuffix('.rs')}/"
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
    "mod_item": "mod",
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
    """The argument token tree of every `cfg!(..)` call (also `std::cfg!`): a call of its own, and
    one inside another macro's tokens (`assert!(cfg!(test))`, `vec![cfg!(test)]`)."""
    found = []
    for arguments in descendants(root, "token_tree"):
        bang = arguments.prev_sibling
        name = bang.prev_sibling if bang is not None else None
        if bang is None or bang.type != "!" or name is None:
            continue
        if name.type in ("identifier", "scoped_identifier") and text(name).rsplit("::", 1)[-1] == "cfg":
            found.append(arguments)
    return found


def token_attributes(root: Node) -> list[tuple[Node, str, Node | None]]:
    """`(node, name, arguments)` for every attribute written inside a macro's tokens (`#[..]` or
    `#![..]`), where the grammar keeps only tokens."""
    found = []
    for tree in descendants(root, "token_tree"):
        if not tree.children or tree.children[0].type != "[":
            continue
        before = tree.prev_sibling
        if before is not None and before.type == "!":
            before = before.prev_sibling
        if before is None or before.type != "#":
            continue
        tokens = [child for child in tree.children[1:-1] if child.type not in COMMENTS]
        found.append((tree, *attribute_parts(tokens)))
    return found


def token_target_is_module(tree: Node) -> bool:
    """Whether the tokens after an attribute written as tokens start a `mod` or `use` (other
    attributes and a visibility skipped): a macro that generates a test module."""
    token = tree.next_sibling
    while token is not None:
        if token.type in COMMENTS or token.type == "#" or text(token) == "pub":
            token = token.next_sibling
        elif token.type == "token_tree" and token.children and token.children[0].type in ("[", "("):
            token = token.next_sibling
        else:
            return text(token) in ("mod", "use")
    return False


def scope_text(node: Node) -> str:
    return "::".join(enclosing_scopes(node, SCOPES)) or "the file"


def violations(path: str, root: Node) -> list[tuple[int, str]]:
    """`(line, site)` for each test-dependent `cfg` outside test code in one file."""
    found = []
    for attribute_item in descendants(root, "attribute_item"):
        if in_test_code(attribute_item.parent):
            continue
        target = target_of(attribute_item)
        attributes = [child for child in attribute_item.named_children if child.type == "attribute"]
        effect = [e for a in attributes for e in effects(attribute_path(a), attribute_arguments(a))]
        if judged(effect, is_allowed_target(target)):
            found.append((line(attribute_item), site(target) if target is not None else "attribute"))
    for attribute_item in descendants(root, "inner_attribute_item"):
        if in_test_code(attribute_item.parent):
            continue
        attributes = [child for child in attribute_item.named_children if child.type == "attribute"]
        effect = [e for a in attributes for e in effects(attribute_path(a), attribute_arguments(a))]
        if judged(effect, False):
            found.append((line(attribute_item), f"inner attribute in {scope_text(attribute_item)}"))
    for tree, name, arguments in token_attributes(root):
        if not in_test_code(tree) and judged(effects(name, arguments), token_target_is_module(tree)):
            found.append((line(tree), f"#[{name}] in macro tokens in {scope_text(tree)}"))
    for arguments in cfg_macro_arguments(root):
        if in_test_code(arguments):
            continue
        groups = token_groups(arguments)
        if len(groups) == 1 and judged(effects("cfg", arguments), False):
            found.append((line(arguments), f"cfg!(test) in {scope_text(arguments)}"))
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


def errors(
    found: list[tuple[str, int, str]],
    pending: dict[tuple[str, str], str],
    allowed: dict[tuple[str, str], str] | None = None,
) -> tuple[list[str], list[str]]:
    """The errors (findings in neither table, and entries whose site is gone) and the notes for the
    pending findings."""
    allowed = allowed or {}
    failures, notes, seen = [], [], set()
    for path, number, where in found:
        if (path, where) in allowed:
            seen.add((path, where))
            continue
        reason = pending.get((path, where))
        if reason is None:
            failures.append(f"{path}:{number}: test-only code in production: {where}; {HOW}")
        else:
            seen.add((path, where))
            notes.append(f"{path}:{number}: {where} (pending: {reason})")
    for table, label in ((pending, "PENDING"), (allowed, "ALLOWED")):
        for path, where in sorted(set(table) - seen):
            failures.append(f"{label}: `{where}` in {path} is gone; remove the entry ({table[(path, where)]})")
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
    failures, notes = errors(found, PENDING, ALLOWED)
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
