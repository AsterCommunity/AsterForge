#!/usr/bin/env python3
"""No test-only code inside production code (#490, root AGENTS.md "Rust Conventions").

In every crate's `src/` and in the service template (rendered as cargo-generate would), every
`cfg` is judged by when the code it guards is compiled, in test builds against non-test builds,
under every truth assignment of its other options (`unix`, `feature = "x"`, `debug_assertions`):

- **Test-only** (absent from every non-test build: `test`, `all(test, ..)`, `not(not(test))`):
  allowed only as `#[cfg(..)] mod <name>` at module level (in a file or an inline module's body)
  or inside a macro's tokens. A `use`, an item, a field, a statement or a module inside a
  function fails. Test modules import what they need by path: a test-only `use` could shadow a
  production name.
- **Skipped by tests** (present in some non-test build and absent from the test build with the
  same other options: `not(test)`, `not(all(test, unix))`, `any(not(test), miri)`): fails
  everywhere. Code the tests don't compile is code they don't test.
- A `cfg_attr` whose attributes are all lints (`expect`, `allow`, `warn`, `deny`, `forbid`)
  changes no code and is never a finding. Any other attribute a test-dependent `cfg_attr` adds
  is judged like a `cfg`: `cfg_attr(P, cfg(Q))` keeps the code where `not(P) or Q`, and nested
  `cfg_attr`s combine their predicates.
- `cfg!(P)` is judged the same way, also as `std::cfg!`, inside another macro's arguments and
  in `macro_rules!` bodies.
- Inner attributes (`#![..]`) and attributes inside a macro's tokens (`thread_local!`,
  `tokio::select!` arms, `macro_rules!` bodies) are judged too, except inside a `#[cfg(test)] mod
  name { .. }` a macro generates, which is test code.

A `cfg` that holds in some test and some non-test builds without ever leaving code out of the
tests (`any(test, feature = "test-support")`, `any(windows, test)`) is production code compiled
for tests too, and is not a finding.

Code that is already test code is not judged: files a test-only `mod x;` declares (and the files
under its directory), the single file a test module's `#[path = ".."]` names, files with
`#![cfg(test)]`, and everything inside a test-only module, function or other item. A file that a
test module's `#[path]` names and a production module also declares (or that lies under a test
module's directory) fails.

Scope: the guard stops mistakes and the usual mock patterns (a test-only method or field, a
`cfg(test)`/`cfg(not(test))` pair swapping an implementation, a check left out under test). It
does not stop deliberate obfuscation; review covers that (root AGENTS.md, 2026-12-11).

The sites still to remove are listed in PENDING, one entry per `(file, site)` with the reason and
the issue or PR that removes it; ALLOWED holds the sites that stay, with their reason. An entry
whose site is gone fails, so it is removed in the PR that removes the site;
test_check_test_only_code.py freezes both tables, so they only shrink.

The check reads the tree-sitter-rust syntax tree (`rust_syntax`): attributes and macro calls are
nodes, and inside macro tokens the attribute and `cfg!` tokens are matched, so comments and
string literals are never code. A file the grammar does not parse fails.

    uv run --locked scripts/ci/check-test-only-code.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import itertools
import posixpath
import subprocess
import sys
from pathlib import Path
from typing import NamedTuple

import service_template
from rust_syntax import (
    COMMENTS,
    UnparsableSource,
    attribute_arguments,
    attribute_path,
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

# Attributes a test-dependent `cfg_attr` may add: lints change no code.
LINTS = frozenset({"allow", "expect", "warn", "deny", "forbid"})
# An attribute inside these nodes belongs to the node itself (`S { #[cfg(test)] a: 0 }`).
OWNING_PARENTS = frozenset({"field_initializer", "match_arm"})
# The most options one predicate may name: each one doubles the assignments to check. A predicate
# with more fails the check with its file and line (`PredicateTooLarge`), whatever it says.
MAX_OPTIONS = 12


class PredicateTooLarge(Exception):
    """A `cfg` predicate with more than `MAX_OPTIONS` options: the guard does not enumerate it, so
    it fails, naming the file and line."""

    def __init__(self, options: int, path: str = "", line: int = 0) -> None:
        super().__init__(f"{path}:{line}: a cfg predicate with {options} options (more than {MAX_OPTIONS}); split it")
        self.options = options


# (file, site) -> why it stays. Frozen: only shrinks. test_check_test_only_code.py pins the
# `pause_point!` no-op's body, so the entry cannot grow code.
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


# ---------------------------------------------------------------------------
# Predicates


class Predicate(NamedTuple):
    """A `cfg` predicate: `op` is `test`, `option` (`name` is its text), `all`, `any`, `not`, or
    `true`; `args` its operands."""

    op: str
    name: str = ""
    args: tuple[Predicate, ...] = ()


TRUE = Predicate("true")
TEST = Predicate("test")


def predicate(tokens: list[Node]) -> Predicate:
    """The predicate written as `tokens` (one top-level group of a `cfg(..)`)."""
    if len(tokens) == 1 and tokens[0].type == "identifier" and text(tokens[0]) == "test":
        return TEST
    if len(tokens) == 2 and tokens[0].type == "identifier" and tokens[1].type == "token_tree":
        operator = text(tokens[0])
        if operator in ("all", "any", "not"):
            args = tuple(predicate(group) for group in token_groups(tokens[1]))
            if operator != "not" or len(args) == 1:
                return Predicate(operator, args=args)
    return Predicate("option", name=" ".join(text(token) for token in tokens))


def options(value: Predicate) -> set[str]:
    if value.op == "option":
        return {value.name}
    return set().union(*map(options, value.args)) if value.args else set()


def holds(value: Predicate, test: bool, assignment: dict[str, bool]) -> bool:
    if value.op == "test":
        return test
    if value.op == "option":
        return assignment[value.name]
    if value.op == "all":
        return all(holds(arg, test, assignment) for arg in value.args)
    if value.op == "any":
        return any(holds(arg, test, assignment) for arg in value.args)
    if value.op == "not":
        return not holds(value.args[0], test, assignment)
    return True


def assignments(value: Predicate) -> list[dict[str, bool]]:
    """Every truth assignment of the predicate's options."""
    names = sorted(options(value))
    if len(names) > MAX_OPTIONS:
        raise PredicateTooLarge(len(names))
    choices = itertools.product((False, True), repeat=len(names))
    return [dict(zip(names, choice, strict=True)) for choice in choices]


def test_only(value: Predicate) -> bool:
    """Absent from every non-test build."""
    return not any(holds(value, False, assignment) for assignment in assignments(value))


def skipped_by_tests(value: Predicate) -> bool:
    """Present in some non-test build and absent from the test build with the same options."""
    return any(
        holds(value, False, assignment) and not holds(value, True, assignment) for assignment in assignments(value)
    )


def attribute_parts(tokens: list[Node]) -> tuple[str, Node | None]:
    """The name and the argument token tree of an attribute written as tokens (`expect(..)`,
    `cfg(test)`, `path = ".."`)."""
    name = ""
    for token in tokens:
        if token.type in ("token_tree", "="):
            return name, token if token.type == "token_tree" else None
        name += text(token)
    return name, None


def effects(name: str, arguments: Node | None, applies: Predicate = TRUE) -> list[tuple[Predicate, str]]:
    """`(predicate, kind)` for what an attribute that applies where `applies` holds does, `kind`
    being `cfg`, `lint` or `other`. For a `cfg(Q)` the predicate is where the code is compiled
    (`not(applies) or Q`); for the others it is where the attribute applies. A `cfg_attr(P, ..)`
    applies its attributes where `P` also holds, recursively."""
    groups = token_groups(arguments) if arguments is not None else []
    if name == "cfg" and len(groups) == 1:
        kept = (
            predicate(groups[0])
            if applies == TRUE
            else Predicate("any", args=(Predicate("not", args=(applies,)), predicate(groups[0])))
        )
        return [(kept, "cfg")]
    if name == "cfg_attr" and len(groups) >= 2:
        inner = Predicate("all", args=(applies, predicate(groups[0])))
        return [found for group in groups[1:] for found in effects(*attribute_parts(group), inner)]
    return [(applies, "lint" if name in LINTS else "other")]


def judged(found: list[tuple[Predicate, str]], test_module: bool) -> bool:
    """Whether an attribute with these effects is a finding; `test_module` when it sits on a
    module declared at module level, or before `mod` in a macro's tokens."""
    for value, kind in found:
        if kind == "lint" or value == TRUE:
            continue
        if skipped_by_tests(value):
            return True
        if test_only(value) and not (kind == "cfg" and test_module):
            return True
    return False


# ---------------------------------------------------------------------------
# Where code is


def is_module_level(node: Node) -> bool:
    """Whether `node` sits in a file or an inline module's body, not in a function or block."""
    parent = node.parent
    return parent is not None and (
        parent.type == "source_file"
        or (parent.type == "declaration_list" and parent.parent is not None and parent.parent.type == "mod_item")
    )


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


class Declared(NamedTuple):
    """The files of one `mod x;`: its file, and its directory unless `#[path]` names the file."""

    file: str
    directory: str | None


def module_files(path: str, node: Node) -> Declared:
    """Where `mod x;` declared at `node` in `path` lives: next to a crate root (`lib.rs`,
    `main.rs`), else under the directory named after the declaring file, inside its inline
    modules; with `#[path = ".."]` (test modules only, RFC 0004), the one file it names, relative
    to the declaring file's directory. Paths are normalized (`./`, `..`), as the tracked file names
    are. `src/` has no `mod.rs`."""
    directory, file = path.rsplit("/", 1)
    named = path_attribute(node)
    if named is not None and not inline_modules(node):
        return Declared(posixpath.normpath(f"{directory}/{named}"), None)
    if file not in ("lib.rs", "main.rs"):
        directory = f"{directory}/{file.removesuffix('.rs')}"
    module = "/".join([*inline_modules(node), name_of(node)])
    base = posixpath.normpath(f"{directory}/{module}")
    return Declared(f"{base}.rs", f"{base}/")


def declarations(path: str, root: Node) -> list[tuple[Node, Declared, bool]]:
    """`(node, files, test)` for every `mod x;` in a file."""
    return [
        (module, module_files(path, module), in_test_code(module))
        for module in descendants(root, "mod_item")
        if module.child_by_field_name("body") is None
    ]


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


def scope_text(node: Node) -> str:
    return "::".join(enclosing_scopes(node, SCOPES)) or "the file"


# ---------------------------------------------------------------------------
# Macro tokens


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


def token_module(tree: Node) -> Node | None:
    """When the tokens after an attribute written as tokens declare a module (`mod name;` or
    `mod name { .. }`, other attributes and a visibility skipped), its `mod` token; else None."""
    token = tree.next_sibling
    while token is not None:
        if token.type in COMMENTS or token.type == "#" or text(token) == "pub":
            token = token.next_sibling
        elif token.type == "token_tree" and token.children and token.children[0].type in ("[", "("):
            token = token.next_sibling
        else:
            name = token.next_sibling
            return token if text(token) == "mod" and name is not None and name.type == "identifier" else None
    return None


def token_module_body(module: Node) -> Node | None:
    """The `{ .. }` body after `mod name` in a macro's tokens, or None for `mod name;`."""
    body = module.next_sibling.next_sibling if module.next_sibling is not None else None
    return body if body is not None and body.type == "token_tree" and body.children[0].type == "{" else None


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


# ---------------------------------------------------------------------------
# The check


def violations(path: str, root: Node) -> list[tuple[int, str]]:
    """`(line, site)` for each test-dependent `cfg` outside test code in one file. Raises
    `PredicateTooLarge`, with the file and line, for a predicate with too many options."""

    def judged_at(node: Node, effect: list[tuple[Predicate, str]], test_module: bool) -> bool:
        try:
            return judged(effect, test_module)
        except PredicateTooLarge as error:
            raise PredicateTooLarge(error.options, path, line(node)) from None

    def test_only_at(node: Node, value: Predicate) -> bool:
        try:
            return test_only(value)
        except PredicateTooLarge as error:
            raise PredicateTooLarge(error.options, path, line(node)) from None

    found = []
    for attribute_item in descendants(root, "attribute_item"):
        if in_test_code(attribute_item.parent):
            continue
        target = target_of(attribute_item)
        attributes = [child for child in attribute_item.named_children if child.type == "attribute"]
        effect = [e for a in attributes for e in effects(attribute_path(a), attribute_arguments(a))]
        test_module = target is not None and target.type == "mod_item" and is_module_level(target)
        if judged_at(attribute_item, effect, test_module):
            found.append((line(attribute_item), site(target) if target is not None else "attribute"))
    for attribute_item in descendants(root, "inner_attribute_item"):
        if in_test_code(attribute_item.parent):
            continue
        attributes = [child for child in attribute_item.named_children if child.type == "attribute"]
        effect = [e for a in attributes for e in effects(attribute_path(a), attribute_arguments(a))]
        if judged_at(attribute_item, effect, False):
            found.append((line(attribute_item), f"inner attribute in {scope_text(attribute_item)}"))
    # A `#[cfg(test)] mod name { .. }` a macro generates is test code: nothing inside is judged.
    test_bodies: list[Node] = []
    token_findings = []
    for tree, name, arguments in token_attributes(root):
        if in_test_code(tree):
            continue
        effect = effects(name, arguments)
        module = token_module(tree)
        if judged_at(tree, effect, module is not None):
            token_findings.append((tree, f"#[{name}] in macro tokens in {scope_text(tree)}"))
        elif module is not None and any(kind == "cfg" and test_only_at(tree, value) for value, kind in effect):
            body = token_module_body(module)
            if body is not None:
                test_bodies.append(body)

    def in_test_body(node: Node) -> bool:
        return any(body.start_byte <= node.start_byte and node.end_byte <= body.end_byte for body in test_bodies)

    found += [(line(tree), where) for tree, where in token_findings if not in_test_body(tree)]
    for arguments in cfg_macro_arguments(root):
        if in_test_code(arguments) or in_test_body(arguments):
            continue
        if len(token_groups(arguments)) == 1 and judged_at(arguments, effects("cfg", arguments), False):
            found.append((line(arguments), f"cfg!(test) in {scope_text(arguments)}"))
    return sorted(found)


def findings(sources: dict[str, str]) -> list[tuple[str, int, str]]:
    """`(file, line, site)` for every test-dependent `cfg` outside test code, and for every file
    both a test module and a production module declare. Raises `rust_syntax.UnparsableSource` for
    a file the grammar does not parse and `PredicateTooLarge` for a predicate it does not
    enumerate. File names are normalized like the files modules declare."""
    trees = {posixpath.normpath(path): parse_checked(path, source) for path, source in sources.items()}
    declared = {path: declarations(path, tree.root_node) for path, tree in trees.items()}
    test_files, test_directories = set(), []
    for modules in declared.values():
        for _, files, test in modules:
            if test:
                test_files.add(files.file)
                if files.directory is not None:
                    test_directories.append(files.directory)
    under_test = tuple(test_directories)

    def is_test_path(path: str) -> bool:
        return path in test_files or path.startswith(under_test)

    found = []
    for path, tree in sorted(trees.items()):
        if is_test_path(path) or is_test_file(tree):
            continue
        found.extend((path, number, where) for number, where in violations(path, tree.root_node))
        for module, files, test in declared[path]:
            if not test and is_test_path(files.file):
                found.append((path, line(module), f"mod {name_of(module)} declares test file {files.file}"))
    return sorted(found)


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
    except (UnparsableSource, PredicateTooLarge) as error:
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
