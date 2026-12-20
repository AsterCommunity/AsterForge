"""The findings in one file: R2, R3, R4 and R7 on its items, R6 in its logging macro calls."""

from __future__ import annotations

from collections.abc import Iterator

from rust_syntax import (
    COMMENTS,
    compact,
    enclosing_scopes,
    is_callback,
    is_test_file,
    is_test_item,
    line,
    name_of,
    parse_checked,
    resolutions,
    text,
    tokens,
    type_paths,
    visible_bindings,
)
from tree_sitter import Node

from error_types.items import item as read_item
from error_types.model import (
    ERROR_BINDINGS,
    ERROR_SUFFIXES,
    IDENTIFIER_FIELDS,
    LOG_MACROS,
    MESSAGE_FIELDS,
    NOT_SECRET_SUFFIX,
    OPERATOR_DETAIL_CALLERS,
    R7_NON_EXHAUSTIVE_ALLOWED,
    RAW_DRIVER_TYPES,
    SECRET_NAME,
    SECRET_TYPES,
    STRING_TYPES,
    TYPE_IDENTIFIER_FIELDS,
    Finding,
    Item,
)


def production_nodes(node: Node, modules: list[str]) -> Iterator[Node]:
    """Every node outside test-only items, in source order. Appends to `modules` the path
    (`inline/parents/name`) of each test-only `mod x;`, inside a test-only inline module too."""
    for child in node.children:
        if child.type in COMMENTS:
            continue
        if child.type == "mod_item" and is_test_item(child):
            test_modules(child, modules)
            continue
        if is_test_item(child):
            continue
        yield child
        yield from production_nodes(child, modules)


def test_modules(module: Node, modules: list[str]) -> None:
    """Record a test-only module's `mod x;` declarations: itself, or those in its body (a whole
    test-only file is passed as its root node)."""
    body = module if module.type == "source_file" else module.child_by_field_name("body")
    if body is None:
        modules.append("/".join([*enclosing_scopes(module, frozenset({"mod_item"})), name_of(module)]))
        return
    stack = [body]
    while stack:
        node = stack.pop()
        if node.type == "mod_item" and node.child_by_field_name("body") is None:
            modules.append("/".join([*enclosing_scopes(node, frozenset({"mod_item"})), name_of(node)]))
        stack.extend(node.named_children)


def is_raw_driver_type(field_type: Node, bindings: dict[str, str]) -> bool:
    """Whether a field's type holds a raw driver error, through its path, a `use` alias or a glob
    import visible at the field. A callback (`fn(..) -> Result<_, DbErr>`) holds none."""
    if is_callback(field_type):
        return False
    return any(resolutions(compact(path), bindings) & RAW_DRIVER_TYPES for path in type_paths(field_type))


def item_findings(path: str, item: Item) -> Iterator[Finding]:
    """R2, R3, R4 and R7 on one struct or enum."""
    error_type = item.name.endswith(ERROR_SUFFIXES) or "Error" in item.derives
    if item.kind == "enum" and item.name.endswith(ERROR_SUFFIXES) and item.non_exhaustive:
        yield Finding(path, item.line, "R7", item.name, f"enum {item.name} is #[non_exhaustive]")
    if (
        item.kind == "enum"
        and item.public
        and item.non_exhaustive
        and not item.name.endswith(ERROR_SUFFIXES)
        and (path, item.name) not in R7_NON_EXHAUSTIVE_ALLOWED
    ):
        yield Finding(
            path,
            item.line,
            "R7",
            item.name,
            "enum "
            f"{item.name} is #[non_exhaustive]; sign it in R7_NON_EXHAUSTIVE_ALLOWED (with its reason) or drop the attribute",
        )
    # Without a thiserror attribute, `Display` is hand-written and unseen: an unnamed String is
    # then assumed to be printed.
    hand_written = "Error" not in item.derives
    for variant in item.variants:
        label = item.name if variant.name is None else f"{item.name}::{variant.name}"
        shown = variant.displayed or set()
        for field in variant.fields:
            is_source = field.name == "source" or "source" in field.attrs or "from" in field.attrs
            if not hand_written and is_source and field.name in shown:
                yield Finding(path, field.line, "R2", label, f"`{field.name}` is the source and is interpolated")
        if error_type and item.public:
            messages = [
                field.name
                for field in variant.fields
                if STRING_TYPES.match(field.type)
                and (
                    (field.name.isdigit() and (hand_written or field.name in shown))
                    or field.name in MESSAGE_FIELDS
                    or (
                        field.name in shown
                        and field.name not in IDENTIFIER_FIELDS
                        and field.name not in TYPE_IDENTIFIER_FIELDS.get(item.name, ())
                    )
                )
            ]
            if messages:
                yield Finding(path, variant.line, "R3", label, f"message String field(s) {', '.join(messages)}")
    if "Debug" not in item.derives:
        return
    bindings = visible_bindings(item.node)
    for variant in item.variants:
        for field in variant.fields:
            if is_raw_driver_type(field.type_node, bindings):
                yield Finding(
                    path, field.line, "R4", item.name, f"field `{field.name}: {field.type}` is a raw driver error"
                )
            elif (
                not field.name.isdigit()
                and SECRET_NAME.search(field.name)
                and not NOT_SECRET_SUFFIX.search(field.name)
                and SECRET_TYPES.match(field.type)
            ):
                yield Finding(path, field.line, "R4", item.name, f"field `{field.name}: {field.type}` holds a secret")


def log_arguments(node: Node) -> Node | None:
    """The argument token tree of a logging macro call at `node`: a `macro_invocation`, or the
    `!` of `name!(..)` inside a token tree (a macro body or another macro's arguments)."""
    if node.type == "macro_invocation":
        name = node.child_by_field_name("macro")
        if name is not None and compact(name).rsplit("::", 1)[-1] in LOG_MACROS:
            return next((child for child in node.children if child.type == "token_tree"), None)
        return None
    if node.type == "!" and node.parent is not None and node.parent.type == "token_tree":
        before, after = node.prev_sibling, node.next_sibling
        if before is not None and before.type == "identifier" and text(before) in LOG_MACROS:
            return after if after is not None and after.type == "token_tree" else None
    return None


def logged_displays(arguments: Node) -> Iterator[tuple[Node, str]]:
    """`%error`, `?err` and `e.to_string()` (and the same for each name in ERROR_BINDINGS) in a
    logging macro's arguments, with their text."""
    flat = list(tokens(arguments))
    for index, token in enumerate(flat):
        following = flat[index + 1 : index + 5]
        kinds = [text(next_token) for next_token in following]
        if (
            token.type in ("%", "?")
            and following
            and following[0].type == "identifier"
            and kinds[0] in ERROR_BINDINGS
            and kinds[1:2] != ["."]
        ):
            yield token, f"{text(token)}{kinds[0]}"
        elif token.type == "identifier" and text(token) in ERROR_BINDINGS and kinds[:4] == [".", "to_string", "(", ")"]:
            yield token, f"{text(token)}.to_string()"


def operator_detail_sites(nodes: list[Node]) -> Iterator[Node]:
    """The `.` of each `.operator_detail(..)` call among `nodes` (macro arguments included) outside
    an `operator_detail` accessor, which may compose another error's detail."""
    for node in nodes:
        if node.child_count or text(node) != "operator_detail":
            continue
        dot = node.prev_sibling
        if dot is None or dot.type != ".":
            continue
        parent = node.parent
        if parent is not None and parent.type == "field_expression":
            call = parent.parent
            called = (
                call is not None and call.type == "call_expression" and call.child_by_field_name("function") == parent
            )
        else:
            following = node.next_sibling
            called = following is not None and following.type == "token_tree" and text(following).startswith("(")
        if called and enclosing_scopes(node, frozenset({"function_item"}))[-1:] != ["operator_detail"]:
            yield dot


def r7_non_exhaustive_key(path: str, item: Item) -> tuple[str, str] | None:
    """The `R7_NON_EXHAUSTIVE_ALLOWED` key of a public `#[non_exhaustive]` enum whose name
    carries no error suffix, for the stale-entry check; None for any other item."""
    if item.kind == "enum" and item.public and item.non_exhaustive and not item.name.endswith(ERROR_SUFFIXES):
        return (path, item.name)
    return None


def r7_stale_entries(seen: set[tuple[str, str]]) -> list[Finding]:
    """A finding per `R7_NON_EXHAUSTIVE_ALLOWED` entry no scanned enum matches any more (the
    enum was removed, renamed, made private, or the attribute dropped): the table only shrinks."""
    return [
        Finding(path, 0, "R7", name, "stale R7_NON_EXHAUSTIVE_ALLOWED entry; remove it (the table only shrinks)")
        for path, name in sorted(R7_NON_EXHAUSTIVE_ALLOWED)
        if (path, name) not in seen
    ]


def file_findings(
    path: str, source: str, test_file: bool = False
) -> tuple[list[Finding], list[str], set[tuple[str, str]]]:
    """The violations in one file, its test-only `mod x;` declarations, and the
    `R7_NON_EXHAUSTIVE_ALLOWED` keys its public `#[non_exhaustive]` enums hold. A file under
    `templates/` is product code (rendered as cargo-generate would first): only R4's
    `operator_detail` reads apply to it. Raises `rust_syntax.UnparsableSource` when the grammar
    does not parse the file."""
    tree = parse_checked(path, source)
    modules: list[str] = []
    nodes = list(production_nodes(tree.root_node, modules))
    if test_file or is_test_file(tree):
        # Every module such a file declares is test-only too.
        test_modules(tree.root_node, modules)
        return [], modules, set()
    findings: list[Finding] = []
    r7_keys: set[tuple[str, str]] = set()
    if path not in OPERATOR_DETAIL_CALLERS:
        findings += [
            Finding(
                path,
                line(site),
                "R4",
                "::".join(enclosing_scopes(site)) or "-",
                "`.operator_detail()` outside the startup paths (OPERATOR_DETAIL_CALLERS)",
            )
            for site in operator_detail_sites(nodes)
        ]
    if path.startswith("templates/"):
        return findings, modules, set()
    for node in nodes:
        if node.type in ("struct_item", "enum_item"):
            item = read_item(node)
            findings += item_findings(path, item)
            key = r7_non_exhaustive_key(path, item)
            if key is not None:
                r7_keys.add(key)
        arguments = log_arguments(node)
        if arguments is None:
            continue
        for site, shown in logged_displays(arguments):
            scope = "::".join(enclosing_scopes(site)) or "-"
            findings.append(Finding(path, line(site), "R6", scope, f"`{shown}` in a log macro"))
    return findings, modules, r7_keys
