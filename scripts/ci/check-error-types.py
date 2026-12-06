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
  interpolates that is not an identifier-like name (`IDENTIFIER_FIELDS`).
- R4: `#[derive(Debug)]` on a struct or enum with a field whose type names a raw driver error
  (`RAW_DRIVER_TYPES`, through its full path, or a `use` alias or glob import visible in the
  item's module or block) or a secret-named field (`password`, `secret`, `api_key`,
  `access_token`, ...) of type `String` or `Vec<u8>`. A callback's parameters and result hold no
  driver error.
- R6: `%error`, `?error` or `error.to_string()` (and the same for `err` and `e`) inside a logging
  macro call (`trace!` .. `error!`, `event!`, under any path), also inside another macro's
  arguments or a `macro_rules!` body.
- R7: `#[non_exhaustive]` on an enum named `*Error`, `*Problem`, `*Failure` or `*Rejection`.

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
  R3, R4 and R7 do not see them.

Exceptions are `path:item:rule` keys with the number of sites they cover, where the item is
`Type`, `Type::Variant` or, for R6, the enclosing function (`Type::method`). They hold only the
violations that existed when a rule was introduced: a new site, a count that no longer matches
and an entry that matches nothing all fail, so the list only shrinks.

    uv run --locked scripts/ci/check-error-types.py [--root .] [--list]
"""

from __future__ import annotations

import argparse
import sys
from collections import Counter
from pathlib import Path

from error_types.model import GUIDE, RULES
from error_types.repository import check, repository_findings
from rust_syntax import UnparsableSource

# Violations that existed when the rule came in (#307), `path:item:rule` -> number of sites.
# The plan item of #307 (or the issue) that removes each group is named above it. Never add an
# entry: fix the code. Lower or delete an entry when its sites go; the check fails until you do.
EXCEPTIONS: dict[str, int] = {
    # R2, the source printed twice.
    # plan 4 (#305)
    # plan 5 (redis, cache, events)
    # plan 6 (the remaining crates, one PR per domain)
    # R3, message strings.
    # runtime, left after plan 2 (#312): plan 6
    "crates/aster_forge_runtime/src/component.rs:RuntimeComponentGraphError::Cycle:R3": 1,
    "crates/aster_forge_runtime/src/startup.rs:RuntimeTempDirError::InvalidScope:R3": 1,
    # plan 3 (mail)
    "crates/aster_forge_mail/src/config.rs:MailConfigError:R3": 1,
    # plan 4 (#305)
    "crates/aster_forge_db/src/interleave.rs:InterleaveError::TaskPanicked:R3": 1,
    "crates/aster_forge_db_migration/src/forge/mod.rs:ForgeMigrationsAssemblyError::DuplicateEntry:R3": 1,
    "crates/aster_forge_db_migration/src/forge/mod.rs:ForgeMigrationsAssemblyError::InvalidEntryName:R3": 1,
    # plan 5 (redis, cache, events)
    "crates/aster_forge_cache/src/bloom.rs:BloomError::InvalidConfiguration:R3": 1,
    "crates/aster_forge_cache/src/limiter.rs:GcraStartupError::RedisEvictionUnsafe:R3": 1,
    "crates/aster_forge_cache/src/limiter.rs:GcraStartupError::RedisVersionUnsupported:R3": 1,
    # plan 6 (the remaining crates, one PR per domain)
    # R4, Debug over a driver error or a secret.
    # plan 4 (#305)
    # plan 5 (redis, cache, events)
    # plan 6 (the remaining crates, one PR per domain)
    # R6, errors logged through Display. Every Forge error is logged with its chain since #295
    # L2; the product's own deliver error stays: its text is the product's and may hold personal
    # data, so it is logged only at debug level, escaped (#315).
    "crates/aster_forge_mail/src/outbox.rs:dispatch_mail_outbox:R6": 1,
    # R7, #[non_exhaustive] error enums: removed by the PR that rewrites each type (plans 2 to 6).
    "crates/aster_forge_audit/src/db_writer.rs:AuditRecordError:R7": 1,
    "crates/aster_forge_audit/src/store/mod.rs:AuditLogFieldProblem:R7": 1,
    "crates/aster_forge_audit/src/store/mod.rs:AuditLogStoreError:R7": 1,
    "crates/aster_forge_cache/src/gcra.rs:GcraError:R7": 1,
    "crates/aster_forge_cache/src/gcra.rs:GcraLimitError:R7": 1,
    "crates/aster_forge_db/src/interleave.rs:InterleaveError:R7": 1,
    "crates/aster_forge_db/src/lock/insert.rs:StampError:R7": 1,
    "crates/aster_forge_http/src/builder.rs:HttpClientBuildError:R7": 1,
    "crates/aster_forge_mail/src/outbox.rs:MailOutboxFieldProblem:R7": 1,
    "crates/aster_forge_mail/src/sender.rs:MailSendTimeoutError:R7": 1,
    "crates/aster_forge_mail/src/store/mod.rs:MailOutboxStoreError:R7": 1,
}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--list", action="store_true", help="print every finding, excepted ones too")
    args = parser.parse_args(argv)
    try:
        findings, scanned = repository_findings(args.root)
    except UnparsableSource as error:
        print(f"error: {error}; the error-type conventions cannot be checked ({GUIDE})", file=sys.stderr)
        return 1
    if args.list:
        for finding in sorted(findings, key=lambda f: (f.rule, f.path, f.line)):
            print(f"{finding.path}:{finding.line}: {finding.rule} {finding.item}: {finding.detail}")
        return 0
    errors = check(findings, EXCEPTIONS)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} error-type convention problem(s); see {GUIDE}", file=sys.stderr)
        return 1
    per_rule: Counter[str] = Counter()
    for key, count in EXCEPTIONS.items():
        per_rule[key.rsplit(":", 1)[1]] += count
    breakdown = ", ".join(f"{rule} {per_rule[rule]}" for rule in sorted(RULES) if per_rule[rule])
    print(
        f"error types: {scanned} files follow R2, R3, R4, R6 and R7 "
        f"({sum(per_rule.values())} TODO exceptions left{': ' + breakdown if breakdown else ''})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
