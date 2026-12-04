# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_mail`. See [`../../docs/src/content/docs/crates/aster_forge_mail.md`](../../docs/src/content/docs/crates/aster_forge_mail.md) for the complete configuration, sender, outbox, template, and runtime-component contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, and the target module. For persistence, read `src/store/` and `src/migrations/` and the `ForgeStore` rules in `../aster_forge_db/AGENTS.md`; for lifecycle, inspect `aster_forge_runtime` and `aster_forge_tasks`.
- Separate three outcomes before coding: SMTP accepted the message, the DB marked it sent, and the product audit callback completed. Do not flatten distributed side effects into one vague `Result`.

## Ownership Boundaries

- This crate owns SMTP runtime settings and normalizers, messages and senders, the generic template catalog and renderer, outbox dispatch, retry and drain, and the mail runtime component.
- It owns the `aster_forge_mail_outbox` table (RFC 0001): the crate-private entity and `MailOutboxStore` behind `store`, the frozen migration entries, their names (`src/migrations/names.rs`) and the legacy import behind `migrations`. A schema change is an entity change plus a new entry in `src/migrations/`, in the same change; released entries never change. Container tests run with `database-container-tests` and create tables only through `migrations()`.
- Neither `store` nor `migrations` selects a database TLS backend; `aster_forge_db` and `aster_forge_db_migration` stay `default-features = false` here.
- The SMTP TLS backend is chosen at compile time (RFC 0003, #166, #163): exactly one of `rustls-aws-lc-rs` (default), `rustls-ring` or `native-tls`, two being a `compile_error!`, none meaning plaintext only (`MailDeliveryError::Tls` before connecting). TLS parameters are built explicitly with the compiled backend (`build_rustls` / `build_native`), never through lettre's `relay` / `starttls_relay` or `TlsParameters::new`, which let lettre pick. Never enable lettre's `tokio1-rustls-tls` (it forces ring); the rustls root store stays `CertificateStore::WebpkiRoots` by name. Install no rustls provider.
- Store errors are `MailOutboxStoreError`: a refused value is `InvalidEntry { field, problem }`, never `DbError::non_retryable(text)`, and `Database(DbError)` keeps the driver error as its `source()` with a fixed `Display`. A new rule is a new `MailOutboxFieldProblem` variant.
- Products own configuration keys, template codes, payloads and text, business URLs, localization, recipient and user context, audit, and concrete repository adapters. This crate owns only the format of a template code (`MailTemplateCode`, #181): never add an enum or list of product mails here.

## Change Constraints

- If SMTP succeeds and `mark_sent` fails, use only the existing best-effort persistence retry. Never resend and create a duplicate message.
- Claim, sent, retry, and failed transitions are fenced on `state_version` (#204): each one is a single conditional `UPDATE` that matches the version it read and writes the next one. A claim matches the listed version, so the claimed row is the listed row; a mark matches the claim's version and returns `MailOutboxMark::ClaimLost` when another dispatcher took over. Any new write to an outbox row moves the version on too. Permanent failure clears sensitive payloads according to the contract.
- A create is one `INSERT ... ON CONFLICT (idempotency_key) DO NOTHING` (`on_conflict_do_nothing_on`, `ON DUPLICATE KEY UPDATE id = id` on `MySQL`; never `INSERT IGNORE`) and never reads its own row back: the `Created` entry is built from the validated request and the id the insert reported, so no failure after the write can report a queued mail as failed and make a retry send it twice (#211). Only a conflict reads, with a locking read, and compares `request_digest`: equal is `AlreadyPresent`, different is `IdempotencyConflict` (#232). The digest covers only the mail's content (template code, recipient address and name, payload), never a time field: a retry rebuilt later is the same mail and keeps the first row's schedule. A lost response to the transaction's commit stays an unknown outcome, which a retry with the same key and request resolves; never document an error as "not written" without that exception. The digest encoding (`src/store/digest.rs`) is a persistent contract pinned by a test: changing it needs a new version tag and a migration of the stored digests. `create_in(txn: &impl InTransaction)` is the only enqueue entry point; don't add a sibling such as a pool-taking `create`: every production enqueue in AsterDrive and AsterYggdrasil passes the product's transaction, because each mail belongs to a business write (token issue, email change, invitation), and a standalone `create` would only invite splitting the mail from its write into two transactions. Audit is different: ordinary audit entries go through the best-effort `AuditWriter`, which never joins a business transaction, and atomic audit uses `create_in` (#272); mail has no best-effort path, because every enqueue belongs to a business write. Never use `ActiveModel::insert`, which reads back on `MySQL`. Every timestamp the store writes (the create's and each `dispatch_due` clock reading) is truncated to microseconds first, and none falls inside a leap second (the backends store `23:59:60` differently: a request's is refused with `LeapSecond`, a clock reading is held at `23:59:59.999999`), so returned and claimed rows equal a fresh read on every backend. The pause point `mail_outbox_create.after_insert` is a test contract armed by `tests/mail_outbox_table.rs`; rename it only together with that test.
- Retry policy, error truncation, and drain deadlines need explicit caps, and truncation must be UTF-8-safe.
- Placeholder replacement remains single-pass. Unknown or unclosed tokens, HTML escaping, and text fallback must not introduce recursive expansion or double decoding.
- Template code and variable uniqueness are build-time errors; later registrations must not silently overwrite earlier ones.
- Component shutdown-dependency changes require checking the audit, DB, and task graphs together.

## Validation

```bash
cargo test -p aster_forge_mail
python3 scripts/ci/crate-test-plan.py --run aster_forge_mail migrations   # SQLite: store, schema, legacy, doctests
python3 scripts/ci/crate-test-plan.py --run aster_forge_mail containers   # PostgreSQL and MySQL (Docker)
cargo clippy -p aster_forge_mail --all-targets --all-features -- -D warnings
python3 scripts/ci/check-db-runtime-isolation.py
```

Cover SMTP timeout and temporary/permanent failure, mark-sent retry, claim races, drain deadlines, sensitive-field cleanup, duplicate templates, unknown tokens, nested HTML, and feature combinations.
