"""The rules, the names they match, and the records the scan produces."""

from __future__ import annotations

import re
from typing import NamedTuple

GUIDE = 'root AGENTS.md "Error types" (#307)'

RULES = {
    "R2": "Display interpolates the wrapped source; keep the source typed and the text fixed",
    "R3": "public error type carries a message String; use Invalid* { field, problem }, &'static str or typed fields",
    "R4": "a sensitive error is exposed; wrap a raw driver error or a secret in a crate-local newtype or write "
    "Debug by hand, and read operator_detail() only where startup reports a failure",
    "R6": "logs an error through its Display; use `error = &e as &dyn std::error::Error`",
    "R7": "error or problem enum is #[non_exhaustive]; remove it (a new variant is a breaking "
    "change). Any other public enum with the attribute is signed, with its reason, in "
    "R7_NON_EXHAUSTIVE_ALLOWED",
}

ERROR_SUFFIXES = ("Error", "Failure", "Rejection", "Problem")

# Public `#[non_exhaustive]` enums whose name carries no error suffix — the shapes R7's why
# protects that the name net missed (#901). Each entry, `(file, enum)` -> why the attribute is
# there today, must match a scanned enum: a stale entry fails the check, so this table only
# shrinks. The per-enum keep-or-drop call (remove the attribute, or rewrite the reason as a final
# verdict) is tracked in #915.
R7_NON_EXHAUSTIVE_ALLOWED: dict[tuple[str, str], str] = {
    ("crates/aster_forge_audit/src/store.rs", "AuditLogField"): (
        "the audit log's `InvalidEntry { field, problem }` field-label enum: a product matches it "
        "only to present the field's name, where a wildcard arm absorbs a field added later as a "
        "generic label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_auth/src/credentials/verifier.rs", "CredentialRejectionReason"): (
        "the audit-only reason of a `CredentialRejection` (R7-shaped): an audit writer matching it "
        "with a wildcard files a rejection reason added later under a stale classification; the "
        "keep-or-drop call is #915"
    ),
    ("crates/aster_forge_auth/src/external/store.rs", "ExternalAuthField"): (
        "external auth's `InvalidEntry { field, problem }` field-label enum: a product matches it "
        "only to present the field's name, where a wildcard arm absorbs a field added later as a "
        "generic label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_auth/src/mfa/store/error.rs", "MfaField"): (
        "MFA's `InvalidEntry { field, problem }` field-label enum: a product matches it only to "
        "present the field's name, where a wildcard arm absorbs a field added later as a generic "
        "label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_auth/src/verification/cooldown/error.rs", "CooldownField"): (
        "the cooldown store's `InvalidEntry { field, problem }` field-label enum: a product "
        "matches it only to present the field's name, where a wildcard arm absorbs a field added "
        "later as a generic label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_auth/src/verification/error.rs", "VerificationField"): (
        "the verification store's `InvalidEntry { field, problem }` field-label enum: a product "
        "matches it only to present the field's name, where a wildcard arm absorbs a field added "
        "later as a generic label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_cache/src/metrics.rs", "CacheEvent"): (
        "a metrics event taxonomy: the product counts the events it knows, and an event added "
        "later lands in a wildcard counting arm as a missed count, not a correctness break; the "
        "keep-or-drop call is #915"
    ),
    ("crates/aster_forge_cache/src/metrics.rs", "GcraEvent"): (
        "a metrics event taxonomy: the product counts the events it knows, and an event added "
        "later lands in a wildcard counting arm as a missed count, not a correctness break; the "
        "keep-or-drop call is #915"
    ),
    ("crates/aster_forge_cache/src/metrics.rs", "RedisCircuitReason"): (
        "a metrics event taxonomy: the product counts the events it knows, and an event added "
        "later lands in a wildcard counting arm as a missed count, not a correctness break; the "
        "keep-or-drop call is #915"
    ),
    ("crates/aster_forge_cache/src/rate/gcra.rs", "GcraRefusal"): (
        "why an attempt was refused without being rate-limited (the R7-shaped refusal-reason "
        "enum #901 named): a product branches its availability fallback on it, so a refusal "
        "reason added later should break the build; removing the attribute is #915"
    ),
    ("crates/aster_forge_db/src/clock.rs", "WaitBound"): (
        "what the statements after an unlocked clock reading may wait for: Forge's callers pass "
        "the bound and products only read it in diagnostics, so a bound added later breaks "
        "nothing products branch on; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_http/src/builder.rs", "HttpProxySetting"): (
        "a connection setting a product configures on the client builder: a setting added later "
        "is absorbed by a wildcard diagnostics arm instead of failing the build; the keep-or-drop "
        "call is #915"
    ),
    ("crates/aster_forge_mail/src/outbox/store.rs", "MailOutboxField"): (
        "the mail outbox's `InvalidEntry { field, problem }` field-label enum: a product matches "
        "it only to present the field's name, where a wildcard arm absorbs a field added later "
        "as a generic label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_tasks/src/queue/store.rs", "TaskField"): (
        "the task queue's `InvalidEntry { field, problem }` field-label enum: a product matches "
        "it only to present the field's name, where a wildcard arm absorbs a field added later "
        "as a generic label instead of a broken build; the keep-or-drop call is #915"
    ),
    ("crates/aster_forge_tasks/src/scheduled/store.rs", "ScheduledTaskField"): (
        "the scheduled-task store's `InvalidEntry { field, problem }` field-label enum: a "
        "product matches it only to present the field's name, where a wildcard arm absorbs a "
        "field added later as a generic label instead of a broken build; the keep-or-drop call "
        "is #915"
    ),
}
MESSAGE_FIELDS = frozenset(
    {"message", "msg", "error", "err", "reason", "detail", "details", "description", "cause", "text"}
)
# Named String fields an `#[error]` may print: identifiers chosen by code (R1).
IDENTIFIER_FIELDS = frozenset(
    {
        "key",
        "table",
        "legacy_table",
        "column",
        "field",
        "name",
        "kind",
        "operation",
        "domain",
        "feature",
        "backend",
        "scheme",
        "component",
        "task",
    }
)
# More printable String fields, each for one type only: what the field holds is an identifier there.
TYPE_IDENTIFIER_FIELDS = {
    # A Forge migration entry's name comes from its `MigrationName`, chosen in code; the refusal
    # names it so the developer finds the entry (`<domain>/<entry>` once checked).
    "ForgeMigrationsAssemblyError": frozenset({"entry"}),
    # What Redis reports in `INFO`: the server version and the `maxmemory-policy` name. The
    # operator needs both to fix the deployment, and neither is input, a credential or free text
    # (a maintainer decision on #307).
    "GcraStartupError": frozenset({"found", "policy"}),
}
# Where startup prints a failure's operator detail (stderr or the startup log, never a response):
# the service template's entrypoint, which `main` hands over to, and its migration report.
OPERATOR_DETAIL_CALLERS = frozenset(
    {
        "templates/aster-service-actix/src/runtime/entrypoint.rs",
        "templates/aster-service-actix/src/db/runtime.rs",
    }
)
# Matched against a type's compact text (`rust_syntax.compact`): `Option<String>`, `Box<[u8]>`.
STRING_TYPES = re.compile(r"^(?:(?:std::)?(?:string::)?String|Option<(?:std::string::)?String>|Box<str>)$")
SECRET_TYPES = re.compile(r"^(?:Option<)?(?:(?:std::)?(?:string::)?String|Vec<u8>|Box<str>|Box<\[u8\]>)>?$")
SECRET_NAME = re.compile(
    r"(?:^|_)(?:password|passwd|secret|api_?key|private_key|"
    r"(?:access|refresh|bearer|session|auth|id|csrf)_token)(?:_|$)"
)
NOT_SECRET_SUFFIX = re.compile(r"_(?:hash|digest|url|endpoint|type|kind|envelope|id|len|ttl|path|file|env|name)$")
RAW_DRIVER_TYPES = frozenset(
    {
        "sea_orm::DbErr",
        "sea_orm::error::DbErr",
        "sea_orm::prelude::DbErr",
        "sea_orm_migration::DbErr",
        "sea_orm_migration::prelude::DbErr",
        "sqlx::Error",
        "sqlx::error::Error",
        "sqlx_core::Error",
        "sqlx_core::error::Error",
        "lettre::transport::smtp::Error",
        "redis::RedisError",
    }
)
# The last segment of a logging macro's path (`warn!`, `tracing::warn!`, `aster_forge_logging::warn!`).
LOG_MACROS = frozenset({"trace", "debug", "info", "warn", "error", "event"})
# The names an error value is logged under (R6).
ERROR_BINDINGS = frozenset({"error", "err", "e"})
SKIPPED_DIRS = frozenset({"tests", "benches", "examples", "fuzz", "test_support"})


class Finding(NamedTuple):
    path: str
    line: int
    rule: str
    item: str
    detail: str

    @property
    def key(self) -> str:
        return f"{self.path}:{self.item}:{self.rule}"


class Field(NamedTuple):
    name: str  # the field name, or its index in a tuple
    type: str  # the compact type text
    attrs: list[str]  # the attribute paths (`source`, `from`)
    line: int
    type_node: object  # the tree-sitter type node


class Variant(NamedTuple):
    name: str | None  # None for a struct's own fields
    displayed: set[str] | None  # the fields its `#[error("...")]` prints, None without one
    fields: list[Field]
    line: int


class Item(NamedTuple):
    kind: str  # "struct" or "enum"
    name: str
    public: bool
    derives: set[str]
    non_exhaustive: bool
    variants: list[Variant]
    line: int
    node: object  # the tree-sitter item node
