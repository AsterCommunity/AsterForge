#!/usr/bin/env python3
"""Enforce the Forge error-type conventions (#307, root AGENTS.md "Error types").

Scans the library sources under `crates/` and fails on:

- R2: a `#[error("...")]` that interpolates a field which is also the error's source
  (`#[source]`, `#[from]`, or a field named `source`), as `{0}`, `{source}`, `{0:?}` or an extra
  argument `.0` / `.source`: a chain renderer then prints the cause twice.
- R3: a public error type (named `*Error`, `*Failure`, `*Rejection` or `*Problem`, or deriving
  `Error`) with a `String`, `Option<String>` or `Box<str>` field that carries a message: an
  unnamed field, a field named like a message (`message`, `msg`, `error`, `err`, `reason`,
  `detail`, `details`, `description`, `cause`, `text`), or a named field its `#[error]`
  interpolates that is not an identifier-like name (`IDENTIFIER_FIELDS`, or for one type
  `TYPE_IDENTIFIER_FIELDS`).
- R4: `#[derive(Debug)]` on a struct or enum with a field whose type names a raw driver error
  (`RAW_DRIVER_TYPES`, through its full path, or a `use` alias or glob import visible in the
  item's module or block) or a secret-named field (`password`, `secret`, `api_key`,
  `access_token`, ...) of type `String` or `Vec<u8>`. A callback's parameters and result hold no
  driver error. Also a `.operator_detail()` call outside the startup paths in
  `OPERATOR_DETAIL_CALLERS` and outside an `operator_detail` accessor that composes another
  error's detail. This part also scans the service template's sources under `templates/`
  (rendered as cargo-generate would), where the other rules do not apply (its errors are the
  product's).
- R6: `%error`, `?error` or `error.to_string()` (and the same for `err` and `e`) inside a logging
  macro call (`trace!` .. `error!`, `event!`, under any path), also inside another macro's
  arguments or a `macro_rules!` body.
- R7: `#[non_exhaustive]` on an enum named `*Error`, `*Problem`, `*Failure` or `*Rejection`; and
  on any other public enum, unless `(file, enum)` is signed with its reason in
  `R7_NON_EXHAUSTIVE_ALLOWED` (#901). An entry no scanned enum matches any more is stale and
  fails too, so the table only shrinks; #915 settled each entry's keep-or-drop call.

R1, R5 and R8 are left to review and the compiler (see AGENTS.md).

The scan reads the tree-sitter-rust syntax tree (`rust_syntax`, the `error_types` package): items,
attributes, `use` trees and types are nodes, so comments, literals, generics and nested inline
modules need no special handling. A file the grammar does not parse fails the check. Test code is
skipped: files under `tests`, `benches`, `examples`, `fuzz` or `test_support` directories,
`tests.rs`, `*_tests.rs` and `test_support.rs` files, files with `#![cfg(test)]`, items (and
fields and variants) whose attributes require a test build (`#[cfg(test)]`, `#[test]`,
`#[tokio::test]`, ...), files a test-only `mod x;` declares, and crates whose manifest declares
`layer = "test"`.

Known limits:

- Hand-written `Display` and `Error` impls are not read: R2 and the `{field}` part of R3 see only
  thiserror attributes.
- Types are matched by name, not resolved: a raw driver type behind a type alias, a re-export
  from another crate or a generic parameter is missed, and "public" means `pub`, even inside a
  private module.
- A plain `token` field is not treated as secret (it also names WebDAV lock tokens and template
  placeholders); only qualified forms such as `access_token` are.
- R6 sees only error values bound to `error`, `err` or `e`.
- Items inside `macro_rules!` bodies and other macro arguments are token trees, not items: R2,
  R3, R4's field checks and R7 do not see them.

Every finding fails; there are no exceptions. A finding names its file, line, rule and item:
`Type`, `Type::Variant` or, for R4's `operator_detail` and R6, the enclosing function
(`Type::method`).

    uv run --locked scripts/ci/check-error-types.py [--root .]
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from error_types.model import GUIDE
from error_types.repository import check, repository_findings
from rust_syntax import UnparsableSource


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    try:
        findings, scanned = repository_findings(args.root)
    except UnparsableSource as error:
        print(f"error: {error}; the error-type conventions cannot be checked ({GUIDE})", file=sys.stderr)
        return 1
    errors = check(findings)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} error-type convention problem(s); see {GUIDE}", file=sys.stderr)
        return 1
    print(f"error types: {scanned} files follow R2, R3, R4, R6 and R7")
    return 0


if __name__ == "__main__":
    sys.exit(main())
