"""Struct and enum items, their fields and their `#[error(...)]` texts, from the syntax tree."""

from __future__ import annotations

import re

from rust_syntax import (
    attribute_arguments,
    attribute_path,
    compact,
    is_public,
    is_test_attribute,
    is_test_item,
    line,
    name_of,
    outer_attributes,
    text,
    token_groups,
)
from tree_sitter import Node

from error_types.model import Field, Item, Variant

# A `{..}` placeholder of a format string, or an escaped brace (std::fmt syntax).
PLACEHOLDER = re.compile(r"\{\{|\}\}|\{([^{}]*)\}")


def derives(attributes: list[Node]) -> set[str]:
    """The last path segment of every `#[derive(..)]` entry (`thiserror::Error` -> `Error`)."""
    names = set()
    for attribute in attributes:
        arguments = attribute_arguments(attribute)
        if attribute_path(attribute) == "derive" and arguments is not None:
            names |= {text(group[-1]) for group in token_groups(arguments)}
    return names


def literal_value(node: Node) -> str | None:
    """The text between the quotes of a string literal (escapes kept as written), or None."""
    if node.type == "string_literal":
        return "".join(text(child) for child in node.children if child.type != '"')
    if node.type == "raw_string_literal":
        return "".join(text(child) for child in node.named_children if child.type == "string_content")
    return None


def field_of(expression: list[Node]) -> str | None:
    """The field an `#[error]` argument names directly (`.0`, `.source`, `&source`, `source`;
    thiserror 2 accepts both forms), or None for any other expression."""
    rest = expression
    for prefix in ("&", "."):
        if rest and rest[0].type == prefix:
            rest = rest[1:]
    if len(rest) != 1 or rest[0].type not in ("identifier", "integer_literal"):
        return None
    return text(rest[0])


def displayed_fields(attributes: list[Node]) -> set[str] | None:
    """The fields an `#[error("...")]` prints directly, or None for none or `transparent`."""
    for attribute in attributes:
        arguments = attribute_arguments(attribute)
        if attribute_path(attribute) != "error" or arguments is None:
            continue
        groups = token_groups(arguments)
        template = literal_value(groups[0][0]) if groups and len(groups[0]) == 1 else None
        if template is None:
            return None
        named: dict[str, list[Node]] = {}
        positional: list[list[Node]] = []
        for extra in groups[1:]:
            if len(extra) > 2 and extra[0].type == "identifier" and extra[1].type == "=":
                named[text(extra[0])] = extra[2:]
            else:
                positional.append(extra)
        shown: set[str] = set()
        next_positional = 0
        for placeholder in PLACEHOLDER.finditer(template):
            if placeholder.group(1) is None:
                continue
            argument = placeholder.group(1).split(":", 1)[0].strip()
            if argument == "":
                expression = positional[next_positional] if next_positional < len(positional) else []
                next_positional += 1
                field = field_of(expression)
            elif argument in named:
                field = field_of(named[argument])
            else:  # a field name, or a tuple index (`{0}` is field 0 in thiserror)
                field = argument
            if field is not None:
                shown.add(field)
        shown |= {field for field in map(field_of, [*named.values(), *positional]) if field is not None}
        return shown
    return None


def fields(body: Node | None) -> list[Field]:
    """The fields of a `{ .. }` or `( .. )` body; none for a unit struct or variant."""
    if body is None:
        return []
    found = []
    if body.type == "field_declaration_list":
        for declaration in body.named_children:
            if declaration.type != "field_declaration" or is_test_item(declaration):
                continue
            attrs = [attribute_path(attribute) for attribute in outer_attributes(declaration)]
            type_node = declaration.child_by_field_name("type")
            found.append(Field(name_of(declaration), compact(type_node), attrs, line(declaration), type_node))
        return found
    # `( #[attr] pub Type, .. )`: attributes, a visibility and a type per position.
    attributes: list[Node] = []
    start = None
    for child in body.children:
        if child.type == "attribute_item":
            attributes += [attribute for attribute in child.named_children if attribute.type == "attribute"]
        elif child.type == "visibility_modifier":
            start = start or child
        elif child.is_named and child.type not in ("line_comment", "block_comment"):
            # A test-only position does not exist in a production build, so it takes no index.
            if not any(map(is_test_attribute, attributes)):
                attrs = [attribute_path(attribute) for attribute in attributes]
                found.append(Field(str(len(found)), compact(child), attrs, line(start or child), child))
            attributes, start = [], None
    return found


def item(node: Node) -> Item:
    """A `struct_item` or `enum_item` with its variants (a struct is one variant named None)."""
    attributes = outer_attributes(node)
    item_line = line(node.child_by_field_name("name"))
    variants: list[Variant] = []
    if node.type == "struct_item":
        body = node.child_by_field_name("body")
        if body is not None:
            variants.append(Variant(None, displayed_fields(attributes), fields(body), item_line))
    else:
        body = node.child_by_field_name("body")
        for variant in body.named_children if body is not None else []:
            if variant.type != "enum_variant" or is_test_item(variant):
                continue
            shown = displayed_fields(outer_attributes(variant))
            variants.append(
                Variant(
                    name_of(variant),
                    shown if shown is not None else displayed_fields(attributes),
                    fields(variant.child_by_field_name("body")),
                    line(variant),
                )
            )
    return Item(
        "struct" if node.type == "struct_item" else "enum",
        name_of(node),
        is_public(node),
        derives(attributes),
        any(attribute_path(attribute) == "non_exhaustive" for attribute in attributes),
        variants,
        item_line,
        node,
    )
