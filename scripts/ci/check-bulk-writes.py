#!/usr/bin/env python3
"""SQL writes to several rows go through `aster_forge_db::lock::KeyOrdered` (#543).

A multi-row `DELETE` or `UPDATE` locks rows in whatever order its plan visits them, and on `MySQL`
a predicate over a small table can become a scan that locks every row it passes. Forge's stores
lock in key order everywhere else (an account before its rows, rows by primary key), so such a
write can deadlock with them. `KeyOrdered` reads the keys, then writes one full primary key at a
time, in key order.

This guard reads the non-test code of every crate's `src/` from its tree-sitter syntax tree and
fails each bulk write that sea-orm or sea-query builds, as the scan can resolve it:

- `X::delete_many()` and `X::update_many()` with no arguments, where `X` is a type (an entity,
  `E`, `Self::Entity`, `<E as EntityTrait>`): `EntityTrait`'s bulk constructors;
- `Delete::many(..)` and `Update::many(..)`, and sea-query's `Query::delete()` and
  `Query::update()`, when the path resolves to `sea_orm`, `sea_query` or `sea_orm_migration`'s
  re-export through the file's `use` declarations (aliases and globs included).

A method call (`cache.delete_many(&keys)`), a module function of the same name
(`store::delete_many()`), a path reached through another crate's re-export (`pub use sea_query`),
upserts (`insert_many` with `on_conflict` updates), raw SQL strings and calls inside macro
invocations are outside the guard: they are review items. A `sea_orm` glob import next to a local
type named `Delete`, `Update` or `Query` is reported, a false positive to rename around. Test code
is skipped: `tests.rs`, `*_tests.rs`, `test_support.rs`, files under a `tests/` directory of
`src/`, files with `#![cfg(test)]`, and items under a test-only attribute.

Each finding is keyed by its file and its scope path (`impl` type, modules and functions,
`AccountStore::delete_expired_holds`), and each entry gives the exact number of bulk writes in that
scope, with its reason:

- EXEMPT: writes that are one row by its full primary key under a lock the caller already holds,
  or otherwise allowed. A store keeps such writes in one named helper. Whether a reason is true is
  a review item: the guard checks only the tables.
- PENDING: writes still to convert (#543).

A scope whose count differs from its entry fails, and so does an entry whose scope has no bulk
write. The tables only shrink, compared with the guard's own tables at a base commit
(`--base-commit`, the pull request's base in CI; otherwise the merge base with
`origin/$GITHUB_BASE_REF`, or `origin/master`):

- a new key, or a higher count, in either table fails;
- the one way into EXEMPT is a move: the same key leaves PENDING in the same change, with the same
  or a lower count. A renamed function is a new key.

In CI (`CI`, `GITHUB_BASE_REF` or `--base-commit` set) a comparison that cannot run fails: an
unknown base commit, or a guard at the base whose tables cannot be read. The one exception is the
guard's first PR: a base without this script at all is skipped with a message. Locally, without a
base, the comparison is skipped with a note. `rust.yml` runs the script by this path, so renaming it
is a workflow change.

    uv run --locked scripts/ci/check-bulk-writes.py [--root <repository>] [--base-commit <commit>]
"""

from __future__ import annotations

import argparse
import ast
import os
import re
import subprocess
import sys
from pathlib import Path

from rust_syntax import (
    COMMENTS,
    UnparsableSource,
    compact,
    descendants,
    enclosing_scopes,
    is_test_file,
    is_test_item,
    line,
    parse_checked,
    resolutions,
    visible_bindings,
)

GUARD = "scripts/ci/check-bulk-writes.py"
SOURCE = re.compile(r"^crates/[^/]+/src/.+\.rs$")
ENTITY_METHODS = frozenset({"delete_many", "update_many"})
# `(type, function)` of the sea-orm and sea-query constructors, under either crate's paths.
BUILDERS = frozenset({("Delete", "many"), ("Update", "many"), ("Query", "delete"), ("Query", "update")})
BUILDER_CRATES = ("sea_orm::", "sea_query::", "sea_orm_migration::")

# One row by its full primary key under a lock the caller holds, or another allowed write.
EXEMPT: dict[tuple[str, str], tuple[int, str]] = {
    ("crates/aster_forge_auth/src/accounts/import/fix.rs", "AccountImport::fix"): (
        1,
        "one legacy account row by id, under the row lock the transaction took just before",
    ),
    ("crates/aster_forge_auth/src/accounts/rows/import.rs", "empty"): (
        1,
        "the account import's reset empties the whole table at migration time, with one writer (#543 Q6)",
    ),
    ("crates/aster_forge_db/src/lock.rs", "touch_one_for_update"): (
        1,
        "SQLite only: a no-op update of one row by a unique key, which takes the writer lock",
    ),
    ("crates/aster_forge_db/src/lock/insert.rs", "Inserted::stamp"): (
        1,
        "one row by its full primary key: the row the Inserted witness holds",
    ),
    ("crates/aster_forge_db/src/lock/key_ordered.rs", "KeyOrdered::write"): (
        2,
        "the primitive itself: one statement per full primary key, in key order",
    ),
    ("crates/aster_forge_db_migration/src/legacy/import/derive.rs", "LegacyImport::store_computed"): (
        1,
        "migration time, one writer: one imported row by its key per statement",
    ),
    ("crates/aster_forge_tasks/src/scheduled/migrations/legacy.rs", "ScheduledTaskImport::rename"): (
        1,
        "migration time, one writer: one legacy row by its task id per statement",
    ),
}

# Bulk writes still to convert to `KeyOrdered` or to move into an exempt helper (#543), by crate.
# Only shrinks: `aster_forge_auth` in #543's second PR, the other crates in its third.
PENDING: dict[tuple[str, str], tuple[int, str]] = {
    # aster_forge_audit
    ("crates/aster_forge_audit/src/store.rs", "AuditLogStore::delete_expired"): (
        1,
        "several rows: the retention delete by created_at: #543 PR3",
    ),
    # aster_forge_auth
    ("crates/aster_forge_auth/src/accounts/holds.rs", "hold"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/accounts/holds/upkeep.rs", "delete"): (
        1,
        "auth store, #585: one hold by its username (the key) under the lock this transaction took: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/accounts/holds/upkeep.rs", "delete_batch"): (
        1,
        "auth store, moved by #585: an expired hold by its username after its SKIP LOCKED lock: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/accounts/rows.rs", "remove"): (
        1,
        "auth store, #585: the never-activated account's row by id under its account lock: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/accounts/rows.rs", "set_proven"): (
        1,
        "auth store, #585: the held account's row by id, its address marked proven: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/accounts/rows.rs", "set_session_version"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/accounts/rows.rs", "replace_hash"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/mfa/store.rs", "MfaStore::delete_account_in"): (2, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/mfa/store/recovery.rs", "MfaStore::replace_recovery_codes_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/mfa/store/recovery.rs", "MfaStore::use_recovery_code_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/mfa/store/totp.rs", "MfaStore::stage_totp_in"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/mfa/store/totp.rs", "MfaStore::confirm_totp_in"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/mfa/store/totp.rs", "MfaStore::verify_totp_in"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions.rs", "Sessions::revoke_in"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/bearer.rs", "Sessions::rotate_bearer_in"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/bearer.rs", "Sessions::revoke_bearer_in"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/bearer.rs", "revoke_beyond"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/cleanup.rs", "delete_batch"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/pending.rs", "start"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/refresh.rs", "Sessions::refresh_locked"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/refresh.rs", "Sessions::rotate"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sessions/rows.rs", "revoke_live"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/sign_in.rs", "InPlace::complete"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/verification/cleanup.rs", "delete_fenced"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/verification/cooldown.rs", "delete_rows"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/verification/cooldown.rs", "CooldownStore::delete_account_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/verification/cooldown/take.rs", "CooldownStore::try_take_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/verification/store.rs", "write_issue"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/verification/store/code.rs", "VerificationTokenStore::consume_code_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/verification/store/link.rs", "VerificationTokenStore::consume_link_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/verification/store/link.rs", "shorten_expiry"): (1, "auth store: #543 PR2"),
    ("crates/aster_forge_auth/src/verification/store/upkeep.rs", "VerificationTokenStore::revoke_in"): (
        1,
        "auth store: #543 PR2",
    ),
    ("crates/aster_forge_auth/src/verification/store/upkeep.rs", "VerificationTokenStore::delete_account_in"): (
        1,
        "auth store: #543 PR2",
    ),
    # aster_forge_config
    ("crates/aster_forge_config/src/system/store.rs", "SystemConfigStore::rewrite_value_in"): (
        1,
        "one row by id after lock_key_in's lock: confirm, then an exempt helper: #543 PR3",
    ),
    ("crates/aster_forge_config/src/system/store.rs", "ensure_defaults_in"): (
        1,
        "a deprecated key's row by its unique key, not the primary key: #543 PR3",
    ),
    # aster_forge_external_auth
    ("crates/aster_forge_external_auth/src/store/flows.rs", "ExternalAuthFlowStore::consume_login_in"): (
        1,
        "one login flow by its key, fenced on consumed_at: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/flows.rs", "ExternalAuthFlowStore::offer_in"): (
        1,
        "one pending flow by its flow hash: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/flows.rs", "ExternalAuthFlowStore::consume_pending_in"): (
        1,
        "one pending flow by its flow hash, fenced on consumed_at: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/flows.rs", "ExternalAuthFlowStore::delete_expired"): (
        2,
        "several rows: an expired batch by a key list: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/identities.rs", "ExternalIdentityStore::unlink_in"): (
        1,
        "one identity by id and account: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/identities.rs", "ExternalIdentityStore::delete_account_in"): (
        1,
        "several rows: an account's identities: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/identities.rs", "ExternalIdentityStore::delete_for_provider_in"): (
        1,
        "several rows: a provider's identities: #543 PR3",
    ),
    ("crates/aster_forge_external_auth/src/store/identities/link.rs", "ExternalIdentityStore::sign_in_in"): (
        1,
        "one identity by id: #543 PR3",
    ),
    # aster_forge_mail
    ("crates/aster_forge_mail/src/outbox/store.rs", "MailOutboxStore::try_claim"): (
        1,
        "one outbox row by id after its lock, fenced on its state version: #543 PR3",
    ),
    ("crates/aster_forge_mail/src/outbox/store.rs", "MailOutboxStore::mark_sent"): (
        1,
        "one outbox row by its claim fence: #543 PR3",
    ),
    ("crates/aster_forge_mail/src/outbox/store.rs", "MailOutboxStore::mark_retry"): (
        1,
        "one outbox row by its claim fence: #543 PR3",
    ),
    ("crates/aster_forge_mail/src/outbox/store.rs", "MailOutboxStore::mark_failed"): (
        1,
        "one outbox row by its claim fence: #543 PR3",
    ),
    # aster_forge_runtime
    ("crates/aster_forge_runtime/src/lease/store.rs", "acquire_existing_lease"): (
        1,
        "one lease row by lease id, fenced on generation and owner or expiry: #543 PR3",
    ),
    ("crates/aster_forge_runtime/src/lease/store.rs", "renew_lease"): (
        1,
        "one lease row by its fence (lease id, owner, generation): #543 PR3",
    ),
    ("crates/aster_forge_runtime/src/lease/store.rs", "release_lease"): (
        1,
        "one lease row by its fence (lease id, owner, generation): #543 PR3",
    ),
    # aster_forge_tasks
    ("crates/aster_forge_tasks/src/scheduled/store.rs", "refresh_display_name"): (
        1,
        "one task row by task id: #543 PR3",
    ),
    ("crates/aster_forge_tasks/src/scheduled/store.rs", "claim_due"): (
        1,
        "one task row by task id, due and claimable: #543 PR3",
    ),
    ("crates/aster_forge_tasks/src/scheduled/store.rs", "renew_claim"): (
        1,
        "one task row by its claim fence: #543 PR3",
    ),
    ("crates/aster_forge_tasks/src/scheduled/store.rs", "release_claim"): (
        1,
        "one task row by its claim fence: #543 PR3",
    ),
    ("crates/aster_forge_tasks/src/scheduled/store.rs", "complete_claim"): (
        1,
        "one task row by its claim fence: #543 PR3",
    ),
}


def is_test_module_file(relative: str, tree) -> bool:
    """`tests.rs`, `*_tests.rs`, `test_support.rs` (test fixtures behind a `test-support`
    feature), a file under a `tests/` directory, or one with `#![cfg(test)]`."""
    path = Path(relative)
    return (
        path.stem in ("tests", "test_support")
        or path.stem.endswith("_tests")
        or "tests" in path.parts[:-1]
        or is_test_file(tree)
    )


def in_test_item(node) -> bool:
    parent = node.parent
    while parent is not None:
        if is_test_item(parent):
            return True
        parent = parent.parent
    return False


def argument_count(call) -> int:
    arguments = call.child_by_field_name("arguments")
    if arguments is None:
        return 0
    return sum(1 for child in arguments.named_children if child.type not in COMMENTS)


def is_type_segment(segment: str) -> bool:
    """`Entity`, `E`, `Self`, `<E as EntityTrait>`: a type, not a module."""
    return segment.startswith("<") or segment[:1].isupper()


def bulk_write(call) -> str | None:
    """The bulk write a call builds, as written (`token::Entity::delete_many`, `Query::delete`),
    or None."""
    function = call.child_by_field_name("function")
    if function is not None and function.type == "generic_function":
        function = function.child_by_field_name("function")
    if function is None or function.type != "scoped_identifier":
        return None
    path = compact(function)
    qualifier, _, name = path.rpartition("::")
    if not qualifier:
        return None
    if name in ENTITY_METHODS and argument_count(call) == 0 and is_type_segment(qualifier.rsplit("::", 1)[-1]):
        return path
    for resolved in resolutions(path, visible_bindings(call)):
        segments = resolved.split("::")
        if resolved.startswith(BUILDER_CRATES) and tuple(segments[-2:]) in BUILDERS:
            return path
    return None


def bulk_writes(relative: str, source: str) -> list[tuple[str, int, str]]:
    """`(scope, line, call)` for each bulk write in non-test code, in source order."""
    tree = parse_checked(relative, source)
    if is_test_module_file(relative, tree):
        return []
    found = []
    for call in descendants(tree.root_node, "call_expression"):
        written = bulk_write(call)
        if written is not None and not in_test_item(call):
            found.append(("::".join(enclosing_scopes(call)) or "<module>", line(call), written))
    return found


def findings(files: dict[str, str]) -> list[str]:
    """Every bulk write outside EXEMPT and PENDING, every scope whose count differs from its entry,
    and every entry whose scope has no bulk write."""
    errors = []
    counted: dict[tuple[str, str], int] = {}
    for relative in sorted(files):
        if not SOURCE.match(relative):
            continue
        for scope, number, written in bulk_writes(relative, files[relative]):
            key = (relative, scope)
            counted[key] = counted.get(key, 0) + 1
            if key in EXEMPT or key in PENDING:
                continue
            errors.append(
                f"{relative}:{number}: `{written}()` in `{scope}`; write several rows with "
                "aster_forge_db::lock::KeyOrdered, or keep a one-row write by the full primary key "
                "under a held lock in a helper listed in EXEMPT with its reason"
            )
    for table, entries in (("EXEMPT", EXEMPT), ("PENDING", PENDING)):
        for (relative, scope), (count, _reason) in sorted(entries.items()):
            found = counted.get((relative, scope), 0)
            if found == 0:
                errors.append(f"{table} lists `{scope}` in {relative}, which has no bulk write: remove the entry")
            elif found != count:
                errors.append(
                    f"{table} lists {count} bulk writes in `{scope}` in {relative}, which has {found}: "
                    + ("lower the count" if found < count else "a new bulk write is not allowed")
                )
    return errors


def tables_of(source: str) -> tuple[dict, dict]:
    """The EXEMPT and PENDING literals of a version of this guard (ValueError if one is missing
    or is not a literal)."""
    tables: dict[str, dict] = {}
    for node in ast.parse(source).body:
        target = node.target if isinstance(node, ast.AnnAssign) else None
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            target = node.targets[0]
        if isinstance(target, ast.Name) and target.id in ("EXEMPT", "PENDING") and node.value is not None:
            tables[target.id] = ast.literal_eval(node.value)
    if set(tables) != {"EXEMPT", "PENDING"}:
        raise ValueError("EXEMPT or PENDING is missing")
    for table in tables.values():
        for key, value in table.items():
            shaped = isinstance(key, tuple) and len(key) == 2 and isinstance(value, tuple) and len(value) == 2
            if not shaped or not isinstance(value[0], int) or not isinstance(value[1], str):
                raise ValueError(f"{key!r} is not `(file, scope): (count, reason)`")
    return tables["EXEMPT"], tables["PENDING"]


def growth(base: tuple[dict, dict], current: tuple[dict, dict]) -> list[str]:
    """What the tables gained since `base`: a new key or a higher count in either table, except a
    key that moved from PENDING to EXEMPT with the same or a lower count."""
    base_exempt, base_pending = base
    exempt, pending = current
    errors = []
    for relative, scope in sorted(pending):
        count = pending[(relative, scope)][0]
        if (relative, scope) not in base_pending:
            errors.append(
                f"PENDING gained `{scope}` in {relative}: the table only shrinks; convert the write to KeyOrdered"
            )
        elif count > base_pending[(relative, scope)][0]:
            errors.append(f"PENDING raised the count of `{scope}` in {relative}: the table only shrinks")
    for relative, scope in sorted(exempt):
        key = (relative, scope)
        count = exempt[key][0]
        if key in base_exempt:
            if count > base_exempt[key][0]:
                errors.append(f"EXEMPT raised the count of `{scope}` in {relative}: the table only shrinks")
        elif key not in base_pending or key in pending:
            errors.append(
                f"EXEMPT gained `{scope}` in {relative}: an exemption is only a PENDING entry moved "
                "out of PENDING under the same scope (whether its reason is true is a review item)"
            )
        elif count > base_pending[key][0]:
            errors.append(f"EXEMPT took `{scope}` in {relative} from PENDING with a higher count")
    return errors


def git(root: Path, *arguments: str) -> str | None:
    done = subprocess.run(["git", *arguments], cwd=root, capture_output=True)
    return done.stdout.decode() if done.returncode == 0 else None


class BaseUnavailable(Exception):
    """The base comparison cannot run."""


def base_tables(root: Path, base: str | None, strict: bool) -> tuple[dict, dict] | str:
    """The tables at `base` (default: the merge base with `origin/$GITHUB_BASE_REF`, or
    `origin/master`), or the message for a comparison that is skipped. Raises BaseUnavailable when
    the comparison cannot run and `strict` (CI) holds; otherwise that is a skipped note too."""

    def unavailable(reason: str) -> str:
        if strict:
            raise BaseUnavailable(reason)
        return f"note: the tables were not compared with a base version: {reason}"

    if base is None:
        branch = f"origin/{os.environ.get('GITHUB_BASE_REF') or 'master'}"
        merge_base = git(root, "merge-base", "HEAD", branch)
        if merge_base is None:
            return unavailable(f"no merge base with {branch}")
        base = merge_base.strip()
    if git(root, "cat-file", "-e", f"{base}^{{commit}}") is None:
        return unavailable(f"the base commit {base} is not in the repository")
    if not (git(root, "ls-tree", "--name-only", base, "--", GUARD) or "").strip():
        return f"the base {base} has no {GUARD}: the guard's first PR, so its tables were not compared"
    source = git(root, "show", f"{base}:{GUARD}")
    try:
        if source is None:
            raise ValueError("unreadable")
        return tables_of(source)
    except (SyntaxError, ValueError) as error:
        return unavailable(f"the tables of {GUARD} at {base} cannot be read ({error})")


def tracked_rust_files(root: Path) -> dict[str, str]:
    listed = git(root, "ls-files", "-z", "--", "crates/*.rs") or ""
    return {
        path: (root / path).read_text(encoding="utf-8")
        for path in listed.split("\0")
        if path and SOURCE.match(path) and (root / path).is_file()
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--base-commit", help="compare the tables with this commit's (CI: the PR's base)")
    arguments = parser.parse_args()
    try:
        errors = findings(tracked_rust_files(arguments.root))
    except UnparsableSource as error:
        print(error)
        return 1
    strict = bool(arguments.base_commit or os.environ.get("GITHUB_BASE_REF") or os.environ.get("CI"))
    try:
        base = base_tables(arguments.root, arguments.base_commit, strict)
    except BaseUnavailable as error:
        print(f"The tables cannot be compared with the base in CI: {error}")
        return 1
    if isinstance(base, str):
        print(base)
    else:
        errors.extend(growth(base, (EXEMPT, PENDING)))
    if errors:
        print("Bulk writes outside aster_forge_db::lock::KeyOrdered (#543):")
        print("\n".join(errors))
        return 1
    print(f"bulk writes: {len(EXEMPT)} exempt, {len(PENDING)} pending conversion (#543)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
