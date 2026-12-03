# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_mail`. See [`../../docs/src/content/docs/crates/aster_forge_mail.md`](../../docs/src/content/docs/crates/aster_forge_mail.md) for the complete configuration, sender, outbox, template, and runtime-component contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, and the target module. For persistence, read `src/store/` and `src/migrations/` and the `ForgeStore` rules in `../aster_forge_db/AGENTS.md`; for lifecycle, inspect `aster_forge_runtime` and `aster_forge_tasks`.
- Separate three outcomes before coding: SMTP accepted the message, the DB marked it sent, and the product audit callback completed. Do not flatten distributed side effects into one vague `Result`.

## Ownership Boundaries

- This crate owns SMTP runtime settings and normalizers, messages and senders, the generic template catalog and renderer, outbox dispatch, retry and drain, and the mail runtime component.
- It owns the `aster_forge_mail_outbox` table (RFC 0001): the crate-private entity and `MailOutboxStore` behind `store`, the frozen migration entries, their names (`src/migrations/names.rs`) and the legacy import behind `migrations`. A schema change is an entity change plus a new entry in `src/migrations/`, in the same change; released entries never change. Container tests run with `database-container-tests` and create tables only through `migrations()`.
- Neither `store` nor `migrations` selects a database TLS backend; `aster_forge_db` and `aster_forge_db_migration` stay `default-features = false` here.
- Store errors are `MailOutboxStoreError`: a refused value is `InvalidEntry { field, problem }`, never `DbError::non_retryable(text)`, and `Database(DbError)` keeps the driver error as its `source()` with a fixed `Display`. A new rule is a new `MailOutboxFieldProblem` variant.
- Products own configuration keys, template codes, payloads and text, business URLs, localization, recipient and user context, audit, and concrete repository adapters.

## Change Constraints

- SMTP TLS (#166, #163): `rustls` is the default feature, `native-tls` only an explicit product choice. The selector is the shared `aster_forge_utils::tls::TlsBackend`, resolved with `aster_forge_utils::tls::resolve_tls_backend` against `COMPILED_TLS_BACKENDS`; never add a mail-only selector. Both compiled in is allowed, but `SmtpMailSenderBuilder::build` then requires `tls_backend(..)` and otherwise returns `SmtpMailSenderBuildError::TlsBackendNotChosen`; a choice the build lacks is `TlsBackendNotCompiled { backend }`; neither compiled in builds, delivers plaintext and fails TLS settings with `MailDeliveryError::TlsBackendNotCompiled`. Build TLS parameters per backend (`TlsParameters::new_rustls` / `new_native`); never `relay`, `starttls_relay` or `TlsParameters::new`, which pick rustls silently. No `compile_error!` for the combination.

- If SMTP succeeds and `mark_sent` fails, use only the existing best-effort persistence retry. Never resend and create a duplicate message.
- Claim, sent, retry, and failed transitions retain their fences. Permanent failure clears sensitive payloads according to the contract.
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
python3 scripts/ci/crate-test-plan.py --run aster_forge_mail tls-none      # also tls-native, tls-both
python3 scripts/ci/check-db-runtime-isolation.py
```

Cover SMTP timeout and temporary/permanent failure, mark-sent retry, claim races, drain deadlines, sensitive-field cleanup, duplicate templates, unknown tokens, nested HTML, and feature combinations.
