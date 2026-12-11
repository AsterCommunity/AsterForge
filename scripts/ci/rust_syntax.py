"""Rust source as a tree-sitter syntax tree: the helpers the CI guards share.

The guards read items, attributes, `use` trees, types and macro calls from the tree that
`tree-sitter-rust` builds, never from the text: comments and literals are nodes of their own, and
brackets, generics and nesting come from the grammar. Macro bodies (`macro_rules!` rules and the
arguments of a macro call) stay token trees, as rustc sees them before expansion.
"""

from __future__ import annotations

from collections.abc import Iterator

import tree_sitter_rust
from tree_sitter import Language, Node, Parser, Query, QueryCursor, Tree

RUST = Language(tree_sitter_rust.language())
_PARSER = Parser(RUST)

COMMENTS = frozenset({"line_comment", "block_comment"})
# Nodes that hold items with their own `use` declarations.
ITEM_CONTAINERS = frozenset({"source_file", "declaration_list", "block"})


class UnparsableSource(Exception):
    """A file the grammar does not parse: a guard cannot see its items, so it fails."""

    def __init__(self, path: str, line: int, text: str) -> None:
        super().__init__(f"{path}:{line}: tree-sitter-rust cannot parse `{text}`")
        self.path = path
        self.line = line


def parse(source: str) -> Tree:
    return _PARSER.parse(source.encode())


def first_error(tree: Tree) -> Node | None:
    """The first node the grammar could not parse, in source order, or None."""
    if not tree.root_node.has_error:
        return None
    stack = [tree.root_node]
    while stack:
        node = stack.pop()
        if node.is_error or node.is_missing:
            return node
        stack.extend(child for child in reversed(node.children) if child.has_error or child.is_missing)
    return tree.root_node


def parse_checked(path: str, source: str) -> Tree:
    """The tree of `source`, or UnparsableSource naming the first syntax error."""
    tree = parse(source)
    error = first_error(tree)
    if error is not None:
        snippet = " ".join(text(error).split())[:60]
        raise UnparsableSource(path, line(error), snippet)
    return tree


def text(node: Node) -> str:
    return node.text.decode()


def line(node: Node) -> int:
    return node.start_point.row + 1


LITERALS = frozenset({"string_literal", "raw_string_literal", "char_literal"})


def tokens(node: Node) -> Iterator[Node]:
    """The leaf tokens under `node`, in source order, without comments; a string or character
    literal is one token."""
    stack = [node]
    while stack:
        current = stack.pop()
        if current.type in COMMENTS:
            continue
        if current.child_count == 0 or current.type in LITERALS:
            yield current
        else:
            stack.extend(reversed(current.children))


_QUERIES: dict[str, Query] = {}


def descendants(node: Node, node_type: str) -> list[Node]:
    """Every node of `node_type` under `node` (itself included), in source order."""
    query = _QUERIES.get(node_type)
    if query is None:
        query = _QUERIES[node_type] = Query(RUST, f"({node_type}) @node")
    return QueryCursor(query).captures(node).get("node", [])


def compact(node: Node) -> str:
    """The node's tokens without comments, joined with a space only between two words
    (`Option<String>`, `&'a mut T`, `dyn Fn(u8) -> X`)."""
    out = ""
    for token in tokens(node):
        value = text(token)
        if out and (out[-1].isalnum() or out[-1] == "_") and (value[0].isalnum() or value[0] in "_'"):
            out += " "
        out += value
    return out


def has_ancestor(node: Node, types: frozenset[str] | set[str]) -> bool:
    parent = node.parent
    while parent is not None:
        if parent.type in types:
            return True
        parent = parent.parent
    return False


# ---------------------------------------------------------------------------
# Attributes


def outer_attributes(node: Node) -> list[Node]:
    """The `attribute` nodes of the outer attributes directly before `node` (comments between them
    are skipped), in source order."""
    found = []
    sibling = node.prev_sibling
    while sibling is not None and (sibling.type == "attribute_item" or sibling.type in COMMENTS):
        if sibling.type == "attribute_item":
            found.extend(child for child in sibling.named_children if child.type == "attribute")
        sibling = sibling.prev_sibling
    return found[::-1]


def inner_attributes(container: Node) -> list[Node]:
    """The `attribute` nodes of the inner attributes (`#![...]`) of a file or module body."""
    return [
        attribute
        for item in container.named_children
        if item.type == "inner_attribute_item"
        for attribute in item.named_children
        if attribute.type == "attribute"
    ]


def attribute_path(attribute: Node) -> str:
    """`tokio::test` for `#[tokio::test(flavor = "x")]`."""
    return compact(attribute.named_children[0])


def attribute_arguments(attribute: Node) -> Node | None:
    """The token tree of `#[name(...)]`, or None for `#[name]` and `#[name = value]`."""
    return attribute.child_by_field_name("arguments")


def token_groups(token_tree: Node) -> list[list[Node]]:
    """The children of a token tree between its delimiters, split at its top-level commas; nested
    token trees stay single nodes."""
    groups: list[list[Node]] = [[]]
    for child in token_tree.children[1:-1]:
        if child.type in COMMENTS:
            continue
        if child.type == ",":
            groups.append([])
        else:
            groups[-1].append(child)
    return [group for group in groups if group]


def cfg_value(predicate: list[Node], test: bool) -> bool | None:
    """The value of a `cfg` predicate in a build where `test` is (or is not) set, every other
    option unknown: `True`, `False` or `None` (it depends on the others), with `all`, `any` and
    `not` in three-valued logic."""
    if len(predicate) == 1 and predicate[0].type == "identifier":
        return test if text(predicate[0]) == "test" else None
    if len(predicate) == 2 and predicate[0].type == "identifier" and predicate[1].type == "token_tree":
        operator, arguments = text(predicate[0]), token_groups(predicate[1])
        values = [cfg_value(argument, test) for argument in arguments]
        if operator == "all":
            return False if False in values else (True if all(values) else None)
        if operator == "any":
            return True if True in values else (False if all(value is False for value in values) else None)
        if operator == "not" and len(values) == 1:
            return None if values[0] is None else not values[0]
    return None


def cfg_requires_test(predicate: list[Node]) -> bool:
    """Whether a `cfg` predicate holds only in a test build: `test`, `all(.., test, ..)`, an
    `any(..)` whose every branch requires `test`, `not(not(test))`."""
    return cfg_value(predicate, test=False) is False


def cfg_excludes_test(predicate: list[Node]) -> bool:
    """Whether a `cfg` predicate never holds in a test build: `not(test)`,
    `not(any(test, ..))`, `all(.., not(test), ..)`."""
    return cfg_value(predicate, test=True) is False


def is_test_attribute(attribute: Node) -> bool:
    """`#[test]`, `#[tokio::test(..)]` and other `..::test` attributes, or a `#[cfg(..)]` that
    holds only in a test build."""
    path = attribute_path(attribute)
    if path == "test" or path.endswith("::test"):
        return attribute.child_by_field_name("value") is None
    arguments = attribute_arguments(attribute)
    if path != "cfg" or arguments is None:
        return False
    groups = token_groups(arguments)
    return len(groups) == 1 and cfg_requires_test(groups[0])


def is_test_item(node: Node) -> bool:
    """Whether an item compiles only in test builds, through its outer attributes or, for a module
    with a body, an inner `#![cfg(test)]`."""
    if any(map(is_test_attribute, outer_attributes(node))):
        return True
    body = node.child_by_field_name("body") if node.type == "mod_item" else None
    return body is not None and any(map(is_test_attribute, inner_attributes(body)))


def is_test_file(tree: Tree) -> bool:
    """Whether the file carries `#![cfg(test)]` (or another test-only inner attribute)."""
    return any(map(is_test_attribute, inner_attributes(tree.root_node)))


def name_of(node: Node) -> str:
    name = node.child_by_field_name("name")
    return text(name).removeprefix("r#") if name is not None else ""


def is_public(node: Node) -> bool:
    """Plain `pub`: `pub(crate)` and `pub(super)` are not public."""
    return any(child.type == "visibility_modifier" and text(child) == "pub" for child in node.children)


# ---------------------------------------------------------------------------
# Paths and `use`


def use_leaves(tree: Node, prefix: str = "") -> Iterator[tuple[str, str]]:
    """`(local name, full path)` for each leaf of a `use` tree (`a::{b, c as d}` -> `b, a::b` and
    `d, a::c`); a glob's local name is `*<path>::*`."""

    def join(path: str) -> str:
        full = f"{prefix}::{path}" if prefix and path else prefix or path
        return full.removeprefix("::")

    if tree.type == "use_list":
        for child in tree.named_children:
            yield from use_leaves(child, prefix)
    elif tree.type == "scoped_use_list":
        path = tree.child_by_field_name("path")
        yield from use_leaves(tree.child_by_field_name("list"), join(compact(path) if path else ""))
    elif tree.type == "use_as_clause":
        full = join(compact(tree.child_by_field_name("path"))).removesuffix("::self")
        yield compact(tree.child_by_field_name("alias")), full
    elif tree.type == "use_wildcard":
        full = join(compact(tree))
        yield f"*{full}", full
    elif tree.type not in COMMENTS:
        full = join(compact(tree)).removesuffix("::self")
        yield full.rsplit("::", 1)[-1], full


def use_bindings(container: Node) -> dict[str, str]:
    """Local name -> imported path for every `use` leaf directly in `container` (a file, module
    body or block), test-only `use` declarations excluded. A glob is keyed `*<path>::*`."""
    return {
        local: full
        for child in container.named_children
        if child.type == "use_declaration" and not is_test_item(child)
        for local, full in use_leaves(child.child_by_field_name("argument"))
    }


def visible_bindings(node: Node) -> dict[str, str]:
    """The `use` bindings visible at `node`: its enclosing blocks' and its module's own (Rust
    modules do not inherit their parent's imports), inner ones shadowing outer ones."""
    containers = []
    parent = node.parent
    while parent is not None:
        if parent.type in ITEM_CONTAINERS:
            containers.append(parent)
            if parent.type == "source_file" or (parent.parent is not None and parent.parent.type == "mod_item"):
                break
        parent = parent.parent
    bindings: dict[str, str] = {}
    for container in reversed(containers):
        bindings.update(use_bindings(container))
    return bindings


def resolutions(path: str, bindings: dict[str, str]) -> set[str]:
    """The full paths a path written in the source can name under `bindings`: as written, and
    through a `use` of its first segment or, when no `use` names it, under a glob import."""
    head, _, rest = path.partition("::")
    found = {path.removeprefix("::")}
    if head in bindings:
        # An explicit import shadows every glob import of the same name.
        found.add(bindings[head] + (f"::{rest}" if rest else ""))
        return found
    for local, imported in bindings.items():
        if local.startswith("*"):
            found.add(imported.removesuffix("*") + path)
    return found


def type_paths(type_node: Node) -> Iterator[Node]:
    """The type paths named in a type (`a::B`, `C`), outside function types: a callback's
    parameters and result hold no value of their type."""
    if type_node.type == "function_type":
        return
    if type_node.type in ("type_identifier", "scoped_type_identifier"):
        yield type_node
        return
    for child in type_node.named_children:
        yield from type_paths(child)


POINTERS = frozenset({"Option", "Box", "Arc", "Rc"})


def is_callback(type_node: Node) -> bool:
    """Whether a type is a function, possibly behind `Option`, `Box`, `Arc`, `Rc`, a reference,
    `dyn`/`impl` or extra bounds (`dyn Fn() + Send`)."""
    node = type_node
    while True:
        if node.type == "function_type":
            return True
        if node.type in ("reference_type", "dynamic_type", "abstract_type"):
            node = node.named_children[-1] if node.type == "reference_type" else node.named_children[0]
        elif node.type == "bounded_type":
            node = node.named_children[0]
        elif node.type == "generic_type":
            name = node.child_by_field_name("type")
            arguments = node.child_by_field_name("type_arguments")
            if name is None or text(name).rsplit("::", 1)[-1] not in POINTERS or arguments is None:
                return False
            node = arguments.named_children[0]
        else:
            return False


def scope_name(node: Node) -> str | None:
    """The name a function, impl, module or trait gives the code inside it: the implementing type
    of an impl (`impl<'a> Sink for &'a Writer` -> `Writer`)."""
    if node.type in ("function_item", "mod_item", "trait_item"):
        return name_of(node) or None
    if node.type != "impl_item":
        return None
    target = node.child_by_field_name("type")
    while target is not None:
        if target.type == "reference_type":
            target = target.child_by_field_name("type")
        elif target.type == "generic_type":
            target = target.child_by_field_name("type")
        elif target.type == "scoped_type_identifier":
            target = target.child_by_field_name("name")
        elif target.type in ("dynamic_type", "abstract_type"):
            target = target.child_by_field_name("trait")
        else:
            return compact(target)
    return None


def enclosing_scopes(node: Node, types: frozenset[str] | None = None) -> list[str]:
    """Names of the functions, impls, modules and traits around `node`, outermost first,
    optionally only of some node `types`."""
    names = []
    parent = node.parent
    while parent is not None:
        if types is None or parent.type in types:
            name = scope_name(parent)
            if name:
                names.append(name)
        parent = parent.parent
    return names[::-1]
