# Changelog

## [Unreleased]

### Added

- **Mail outbox wake owned by the mail domain (`aster_forge_mail`, `aster_forge_auth`, #1010; breaking)** — `MailOutboxWake` is the `TransactionEffects` of a transaction that enqueues mail: built from the product's `MailOutboxConsumer` wakeup (`MailOutboxWake::new(consumer.wakeup().clone())`), armed by `MailOutboxStore::create_in(txn, request, wake)` once the row is written or already present (never on a failed create), and its `finish` notifies the dispatcher only when the boundary outcome `may_have_committed()` — a rollback notifies nothing, an unknown commit outcome does. Products compose it into their effects collector instead of calling `notify()` at each enqueue site. Breaking: `MailOutboxStore::create_in` takes `wake: &mut MailOutboxWake`; `AccountFlows::administer_in` and `AccountFlows::issue_invitation_in` take the caller transaction's `wake: &mut MailOutboxWake`, and `AccountFlows::send_email_code_in` takes one too; Forge's deferred flows arm their own `MailOutboxWake` in `with_transaction_effects_retrying`, including the external mail step and link notice. Products pass the wake from the transaction's effects (built from `MailOutboxConsumer::wakeup()`). The caller-transaction `&mut MailOutboxWake` parameter is the settled shape (#1035): whoever owns the transaction boundary builds and finishes the wake, and the flow only arms the one it is given.
- **Per-event idempotency key ownership and drafts (`aster_forge_utils`, `aster_forge_audit`, `aster_forge_mail`, `aster_forge_auth`, #1011; breaking)** — `IdempotencyKey::mint()` makes a fresh UUID v4 key for one event that has no stable product id (once per event, never per retry). Best-effort audit no longer makes products mint keys: `AuditLogDraft` is the key-less field set (`with_key` builds `AuditLogCreate` for atomic writes), `AuditWriter::record` takes an `AuditLogDraft` and mints one key at admission (`AuditRecord` keeps it for writer retries and recovery replay), each `record` is a new event, and `LifecycleRecord<S>` returns `Option<AuditLogDraft>`; `AuditLogCreate` stays the keyed atomic request, and tests needing chosen keys use `testing::accepted_record` (`test-support`). Mail adds `MailOutboxDraft { template_code, to_name, payload_json }` and documents the logical-mail key contract (retry reuses the key, resend gets a new key and `Unsent` supersedes, `supersede_key` is Forge-derived; no key-format helper is added because no product call site needs one). `AccountHooks::flow_mail` returns `Result<MailOutboxDraft, _>` and `AccountHooks::flow_audit` returns `Result<Option<AuditLogDraft>, _>`: Forge fills the key, recipient address and supersede rule, and `FlowMail::idempotency_key` / `FlowMail::recipient` / `FlowMail::supersede` / `FlowAudit::idempotency_key` are now crate-private. Task docs clarify that `NewTask::dedupe` scope, `NewTask::target`/`TaskQueue::ensure` identity are product decisions; `scheduled_task_dedupe_key` is removed from `aster_forge_tasks` (breaking: products that map a scheduled firing to their own queued task compose their own stable `NewTask::dedupe` key; claiming a firing records one final outcome but does not guarantee its body runs at most once, so bodies that enqueue work need that key or their own idempotency). Product adoption: AsterDrive and AsterYggdrasil return drafts from `flow_mail`/`flow_audit`, build `AuditLogDraft` for `AuditWriter::record` and lifecycle entries, and drop client-side key minting for best-effort audit; direct `MailOutboxCreate` callers keep their explicit key text.
- **Migrating audit `record` call sites (`aster_forge_audit`, #1011, #1035)** — `AuditWriter::record` takes a key-less `AuditLogDraft` and mints one key per accepted event, so calling it again for one logical event writes a second row (before #1011 the product's key made the retry deduplicate or conflict). Deliberately new events call `record` once; after `DirectFailed`/`DirectPending` observe `AuditWriter::unconfirmed` (or `flush`) instead of re-recording, while a refusal that did not accept the record (`Full`, `NotRunning`, `Invalid`) wrote nothing and may be recorded again from a clone of the draft. One event that must be idempotent across product retries, or commit with product data, gives the draft one stable key (`AuditLogDraft::with_key`) and writes through `AuditLogStore::create_in`/`create_many_in` (or an idempotent enqueue on that key). The crate docs carry a "Migrating `record` call sites" section.
- **WebDAV weak entity tags, backend version tokens and representation-aware GET `If` (`aster_forge_webdav`, #990)** — `DavEntityTag::weak(opaque)` makes a weak tag (`quoted()` renders `W/"…"`, `is_weak()` reports it; `new` stays strong); `If-Match` and `If-Range` compare strongly and never match a weak current tag, `If-None-Match` and the `If` header compare weakly, and `DAV:getetag`/`ETag` render the same weak form (RFC 9110 §8.8.3, §13.1.1, §13.1.2, §13.1.5; RFC 4918 §10.4.4, §15.6). `IfHeader::submitted_lock_tokens() -> Vec<String>` exposes the unique, sorted, non-`DAV:` lock tokens of an `If` header. `wire::headers::enforce_if_header_with_representation(filesystem, lock_system, request, representation, prefix)` evaluates the `If` header with the request target's entity tag taken from the selected `DavRepresentation` (other tagged resources keep using `filesystem.metadata`). `DavWriteSystem` gains `type Version` and `fn version(&self, &Self::Metadata) -> Option<&Self::Version>`: `DavWriteMode::ReplaceUnchanged(&V)` now carries that backend-chosen version token instead of the product metadata, so `DavMetaData` no longer has to carry or expose a product row, and `None` fails the precondition-bound write with 412. Breaking: `DavWriteSystem::open_write`/`open_range_write` take `DavWriteMode<'a, Self::Version>` (implementors add `type Version`/`version`); `DavLockRefusal`'s `checked` field is `Option<DavPath>` and `checked()` returns `Option<&DavPath>` (`None` for a backend error without a path, reported under the destination side of a MOVE). `DavWriteMode::CreateOrReplace` documents the in-transaction resolve-create-or-replace contract, and the lock `Timeout` policy (capped finite lifetime; `timeout_at: None` only for stored non-expiring locks) is documented as the RFC 4918 §10.7/§6.6 choice.
- **Multi-tier Actix rate-limit sets (`aster_forge_middleware`, #991)** — `RateLimits::new(&limiter)` holds a product's `RateLimitTier`s on its one `GcraLimiter`: `add(tier, RateLimitEnforcement, extractor)` refuses a tier id already in the set with `DuplicateRateLimitTier { id }` (two tiers with one id share their buckets on a shared cache) and returns a `RateLimitTierHandle<K>`, whose `middleware()` is the tier's `Condition<RateLimit<K>>` and whose clones share the tier's quota state. A tier added disabled extracts no key. Products keep their typed tier accessors and map `DuplicateRateLimitTier` to their configuration error.
- **Product responses for a missing client address in Actix IP limits (`aster_forge_middleware`, #991, breaking)** — `ClientAddressKeyExtractor::new` takes a second product factory `Fn(HttpResponseBuilder) -> HttpResponse`, called with a builder preset to `500 Internal Server Error` when the request has no `ClientAddress` (the client-address middleware is not installed); it renders the product envelope instead of a bare actix 500. The single-tier builder is renamed `build_ip_rate_limit_config(limiter, tier, rejection_response, missing_address_response)` (was `build_ip_rate_limit_config_with_rejection_response` with one factory). Adopting products pass their internal-error envelope as the second factory.
- **`private` trusted-proxy preset and actionable forwarding warning (`aster_forge_utils`, `aster_forge_middleware`, #1022)** — `TrustedProxies::parse` and its serde deserializer accept the keyword `private`, expanding to RFC 1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), RFC 6598 shared (`100.64.0.0/10`) and RFC 4193 unique local (`fc00::/7`); opt-in, the default still trusts nothing. A list may mix `private` with networks outside the preset but refuses a repeated keyword or an entry the preset covers with the new breaking `TrustedProxyError::CoveredByPreset { position }`; serialization writes the expanded networks. `InvalidAddress` now names the keyword too. The one-time untrusted-forwarding WARN (#858) now says the client address and request origin resolve to the peer and names the `private` keyword.
- **Runtime lease ownership and shared clock source (`aster_forge_runtime`, `aster_forge_db`, #988)** — `RuntimeLeaseAcquire::Acquired` carries the stored `RuntimeLeaseOwner` instead of a bare `generation` (breaking), and `RuntimeLeaseOwner` gains `lease_id` and types `owner_id: RuntimeId` instead of `String` (breaking); `RuntimeLeaseOwner::fence()` builds the acquisition's `RuntimeLeaseFence`. `RuntimeLeaseStoreError::StoredOwnerNotRuntimeId` reports an unexpired stored row whose `owner_id` is not a runtime id (only `legacy::import().run()` can copy one): `current_holder` and `find` return it, while an acquisition still stands by on the held lease with `owner: None`. `Clock::time_source()` returns the `Arc<dyn TimeSource>` the clock wraps, for Forge types that take the one process source (`GcraLimiter::new`, `LoginBackoff::new`, ...), so products stop keeping a second `Arc` or building their own `SystemClock`; `TxnClock` still has no accessor.
- **Config test support without the database feature and a queryable commit-failure seam (`aster_forge_config`, `aster_forge_db`, #987)** — new feature `aster_forge_config` `test-support-notification` (pulls neither `store` nor `aster_forge_db/test-support`; `test-support` implies it) exposes `testing::ScriptedConfigNotifier` (records accepted `ConfigReloadMessage`s, `publish_attempts()`, scripts publish failure with `fail_next_publishes(n)` / `fail_all_publishes()`, and fails `subscribe` with `ChannelClosed`), `InMemoryConfigNotifier::published()` and `ConfigSyncRuntime::disabled_for(namespace)` (generated runtime id). `aster_forge_db::testing::commit_failure::fail_commit_supported(backend)` reports the `PostgreSQL`-only unknown-`COMMIT` test seam so product tests stop matching on the backend themselves; `fail_commit` still refuses `SQLite` and `MySQL` (`BackendNotSupported`).
- **In-transaction task queue APIs (`aster_forge_tasks`, #981)** — `TaskQueue::ensure_in` runs the ensure decision and enqueue in the caller's transaction (the product's owner row commits with it; wake after commit as with `enqueue_in`), `TaskQueue::find_in` reads one task on the transaction, and `TaskQueue::matches_in(txn, filter, ids)` is a `SELECT id ... LIMIT 1` existence read on the transaction with an optional id list split to fit the backend's bind limit. Breaking: `TaskFilter::kind` is now `TaskKindFilter::{Any, Only(TaskKindName), Nothing}`, so an unknown product kind is expressible as `Nothing` rather than a pre-checked empty page.
- **Task queue adoption shapes (`aster_forge_tasks`, #982)** — `TaskQueue::wakeup()` exposes the queue's `TaskWakeup` for custom consumers; `TaskView` gains `status()`, `is_terminal()`, `attempt_count()` and `lease_expires_at()`, and `TaskStatus::is_terminal()`; `TaskQueue::purge_finished_before(filter, finished_before, limit)` purges by the caller's cutoff instant and refuses live statuses with `TaskStoreError::NonFinishedPurgeStatus { status }` instead of silently narrowing them (breaking: replaces `purge_finished(filter, retention, limit)` on the public handle; the retention purge remains internal for the queue's upkeep); `TaskStop::as_str()` gives the six stable lowercase names; `TaskConsumers::run_due()` returns `DispatchStats` instead of `usize` (breaking), and `retry_in` documents that a `Canceled` task is `NotFailed` (terminal, retry means queueing a new task). Test seams: public `testing` module (`test-support`) with `run_task_consumer`, `TaskConsumerReport` and `task_token_temp_dir`, `TaskQueue::context_for_test`, and `TaskRuntimeStatus::unstarted()`/`Default` in all builds.
- **Cursor query types and PATCH conversion (`aster_forge_api`, #980)** — `SortValueIdCursorQuery` (`after_value` + `after_id`), `IdCursorQuery` (`after_id`) and `SortOrderNameIdCursorQuery` (`after_sort_order` + `after_name` + `after_id`) carry `.cursor(label)` delegating to the matching `parse_*` helper and derive `IntoParams`/`ToSchema` with `openapi`; `NullablePatch::into_option()` maps `Absent`/`Null`/`Value` to `None`/`Some(None)`/`Some(Some(v))`.
- **Nullable keyset helpers (`aster_forge_db`, #978)** — `sort::NullPlacement`, `order_by_column_with_nulls` (explicit `NULL` placement independent of direction, identical on SQLite, PostgreSQL and MySQL), and the companion keyset predicates `after_id`, `after_value` and `after_optional_value`; `aster_forge_audit`'s ordered pages and `aster_forge_auth`'s account pages use them.
- **Public keyed config errors (`aster_forge_config`, #974)** — `ConfigCoreError::invalid_value_of` and `ConfigCoreError::for_key` are public, and `From<ConfigReadError> for ConfigCoreError` converts a refused stored setting into `InvalidTypedValue` with its key and parse error as the source.
- **Audit lookups, serializable cursor and refusal/CSV shapes (`aster_forge_audit`, #983, #985)** — `AuditLogStore::find_by_idempotency_key` and `AuditLogStore::find_record` (own key with matching digest, or the derived conflict key); `AuditLogCursor` and `AuditLogSortValue` serialize/deserialize with serde. Breaking: `AuditWriterSnapshot::refused_invalid`/`refused_clock` are replaced by `refusals() -> AuditWriterRefusals` (`full`, `not_running`, `invalid`, `clock`, `any()`, `total()`), and `AuditWriterDelta`'s four `refused_*` fields become `refused: AuditWriterRefusals`. Breaking: `AuditCsvProductColumns` gains `type Row` and `fn lookup(&self, batch, entry) -> Option<&Row>` (called once per entry), and `cell` takes `Option<&Row>` instead of `&Batch`; product columns implement the new pair.
- **Product context for upgrade runs (`aster_forge_db_migration`, #1000; breaking)** —
  `ProductContext` carries the product's runtime values a migration run needs and Forge cannot
  know (such as the key a product decrypts its legacy rows with): `ProductContext::new(value)`,
  set with `MigrationLockOptions::with_product_context` and scoped by `run_product_migrations`
  (and `testing::run_product_migrations_until`) around the whole run. `ProductPreflight` gains
  its third argument `&ProductContext` (`get::<T>()`); a product migration's `up` reads the same
  value with `ProductContext::current::<T>()` (the migration receives no run arguments). This
  replaces the documented `tokio::task_local!` a product wrapped around `run_product_migrations`:
  Forge sets the context itself, and a product migration no longer defines or scopes a task-local
  (the doc guidance in `aster_forge_auth` for TOTP imports is updated to match). Products
  updating `ProductPreflight` add the parameter to their preflight function (AsterYggdrasil's
  `upgrade_preflight::refusals`).
- **Legacy recovery codes (`aster_forge_auth` feature `legacy-recovery-codes`, #1000)** — a
  pre-1.0 compatibility path for AsterDrive's Argon2 recovery codes, which cannot be imported
  into Forge's SHA-256 table: `LegacyRecoveryCodes` (`verify_and_consume_in`, `delete_all_in`),
  installed with `MfaStore::with_legacy_recovery_codes`. `MfaStore::second_factor_in` asks it
  only when none of Forge's own recovery codes matched, after the attempt budget and under the
  account and factor locks; `replace_recovery_codes_in`, `delete_account_in` and an
  administrator batch's `TemporaryPassword(_, OtherWaysIn::Remove)` delete the account's legacy
  codes in the same transaction (the lifecycle's `Effects` gains `legacy_recovery_codes`,
  `LegacyRecoveryCodesRemoval::Delete`, applied by the executor at the `Mfa` stage), and
  `MfaRemoval` gains `legacy_recovery_codes`. The feature, type and methods carry `TODO(1.0)`
  markers and go at 1.0.
- **CAPTCHA challenges (`aster_forge_captcha` L1, `aster_forge_auth` feature `captcha`, #1007)** —
  a new driver crate holds the two provider shapes a captcha kernel drives: the built-in
  `ImageProvider` (`captcha-rs`, JPEG data URI, the existing readable/balanced/hardened render
  presets and charset behind feature `image`) and `TurnstileProvider` (Cloudflare siteverify over
  an injected or default `aster_forge_http` client, feature `turnstile`), plus `CaptchaProvider`,
  `CaptchaPresentation`, `ImageOptions` (`CaptchaRenderPreset`, bounded `CaptchaLength` 4–8),
  `IssuedImage`, `Verdict` and `CaptchaProviderError`. `aster_forge_auth` gains the `captcha`
  feature (`aster_forge_auth::captcha`): `Captcha` (cache, GCRA limiter, clock, reverse-DNS
  namespace, provider, `CaptchaPolicy`), `challenge` (image or widget), `verify_if_required` per
  `CaptchaRequirement` (login, register, invitation accept, activation resend), `public_policy`
  and `preview`, with `CaptchaError::{Required, Invalid, Expired, Unavailable, Clock}` and the
  bounded `CaptchaTtl` (1–3600 s) and `CaptchaMaxAttempts` (1–10). A server challenge caches only
  the normalized answer's SHA-256 hash, consumes the record atomically on the matching answer
  (`take`: one of two racing correct answers is accepted), and takes one attempt from a
  per-challenge GCRA bucket sized by the issuance-time TTL before comparing the answer (correct
  answers spend budget too; a spent budget never deletes the record a racing request with a slot
  may still consume); a token provider returns a widget
  presentation and verifies the token without touching the cache. Additive: no table, no hook or
  mail-variant change.

- **`AccountFlows::reverify_methods` and `ReverifyMethods` (`aster_forge_auth`, #1013)** — tells a product how an account confirms in place when its sign-in is no longer recent: `ReverifyMethods::{Password, Passkey, Totp}` (first to offer: active TOTP, then local password while password sign-in is enabled, then a product passkey from the new required `AccountHooks::has_passkey(account)` — breaking for hook implementors), else `ProviderOnly` when feature `external` finds a linked external identity (guide the user to sign in through the provider again), else `Unavailable`. `confirms_in_place()` separates the in-place answers. Reads without a lock (a prompt hint; the confirmation checks its own locks); the 10-minute recent-sign-in rule is unchanged.
- **`ProviderPolicy::mail: MailAvailability` and early sign-in refusals (`aster_forge_auth`, #1013)** — `MailAvailability::{Available, Unavailable}` says whether the instance can send mail (breaking: `ProviderPolicy` literals set it). A sign-in that would need the mail step is refused before a pending flow is stored, with `ExternalRejection::MailUnavailable` when mail is unconfigured and `ExternalRejection::RegistrationClosed` when registration is closed; the mail step refuses the same with `MailStepRejection::{MailUnavailable, RegistrationClosed}`, writing and mailing nothing. A vouched address with an existing account still goes to the link page and immediate creation still signs in without mail.
- **OIDC honours `email_verified_claim` (`aster_forge_external_auth`, #1013)** — the generic OIDC
  driver, and Google through it, reads the configured claim name, dotted path or JSON pointer
  from the verified ID token (`email_verified` when unset); a custom claim accepts a JSON bool or
  the strings `"true"`/`"false"` as the OAuth2 driver does, while the standard `email_verified`
  claim stays a JSON bool. Only an explicit true is `EmailVerification::Verified`. Non-standard
  ID token claims stay available to profile extraction.
- **A passwordless account sets its first password (`aster_forge_auth`)** — an account an
  external provider created has no local password and starts `Password::None`. Setting a first
  password now goes through the one entry, `AccountFlows::change_password`, with
  `PasswordChangeRequest::current: Option<&str>` (breaking: `current` was `&str`): `None` sets
  the first password of an account that has none — the live session proves the request and its
  sign-in must be recent (`Recency::Recent`), the same proof as adding a way into the account —
  and an account that has a password answers the new `PasswordChange::CurrentPasswordRequired`
  without it (`Some` for a passwordless account is checked and refused as `WrongPassword`). The
  change's transaction re-reads the account under its lock: if the session version did not move
  yet the account has a password, it answers `CurrentPasswordRequired` with nothing written; a
  racing change, a reset or an administrator's password bumps the version, so the lock answers
  `SignInAgain` first.
  Second factors work as for a change (a TOTP account gives its code). `FlowPolicy` gains
  `with_external_password_change(PasswordChangeDue::{Waived, Required})` (feature `external`,
  default `Waived`): `Required` makes a provider-created account start `Password::NoneMustChange`
  (`Write::Create` with `must_change_password: true`, its first session restricted to
  `Restriction::MustChangePassword`), which the product sends to the change form; `Event::CreateThroughProvider`
  gains `password_change`. A `password_change.before_lock` pause point sits between the check and
  the lock for the race test.

### Migrations

This release introduces the Forge migration history `aster_forge_migrations`,
run by `aster_forge_db_migration::run_product_migrations` before the product's
own migrations. Its entries (see the crate docs for the table shapes):

- `com.astercosm.forge.runtime/m20261204_000001_runtime_leases`
  (`aster_forge_runtime::migrations()`, feature `migrations`) — `aster_forge_runtime_leases`.
- `com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks`
  (`aster_forge_tasks::migrations()`, feature `migrations`) — `aster_forge_scheduled_tasks`,
  including each task's run status (#695): `consecutive_failures` (`NOT NULL DEFAULT 0`),
  `failing_since`, `failure_severity` (#817), `last_error_code`, `last_error`, `last_worked_at`
  and `last_summary`.
- `com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events` (the same set) —
  `aster_forge_scheduled_task_events` (#695): the `worked`, `degraded` (#817), `failed` and
  `recovered` events of scheduled runs, indexed by (`namespace`, `id`) for listings and
  (`namespace`, `finished_at`) for retention.
- `com.astercosm.forge.mail/m20261204_000001_mail_outbox`
  (`aster_forge_mail::migrations()`, feature `migrations`) —
  `aster_forge_mail_outbox`, including the claim fence column `state_version` (#204), the
  unique byte-wise `idempotency_key` and the `request_digest` (#232), the operators' column
  `claimed_by` (#239), and the nullable `supersede_key` with its index on
  (`supersede_key`, `status`) (#149).
- `com.astercosm.forge.audit/m20261204_000001_audit_logs`
  (`aster_forge_audit::migrations()`, feature `migrations` of `aster_forge_audit`)
  — `aster_forge_audit_logs`, including the unique byte-wise `idempotency_key` and the
  `request_digest` (#232).
- `com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors` and
  `com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes`
  (`aster_forge_auth::mfa::migrations()`, features `mfa` and `migrations` of
  `aster_forge_auth`) — `aster_forge_auth_totp_factors`,
  `aster_forge_auth_recovery_codes`. Only products that use MFA extend them. Their
  `account_id` references the account table (`ON DELETE RESTRICT`), so the set requires
  `com.astercosm.forge.auth.accounts`: extend `accounts::migrations()` too, and import accounts
  before factors (#230).
- `com.astercosm.forge.auth.accounts/m20261208_000001_accounts`
  (`aster_forge_auth::accounts::migrations()`, features `accounts` and `migrations` of
  `aster_forge_auth`) — `aster_forge_auth_accounts`, with unique byte-wise `public_id`,
  `username` and `email` and two list indexes (#230). Products move their own account rows into
  it in a later adoption step; nothing is imported yet.
- `com.astercosm.forge.auth.accounts/m20261209_000001_sessions` (the same set) —
  `aster_forge_auth_sessions`: every session of an account, keyed by its `sid`, with a foreign key
  to the account table, and indexes by account and by expiry; `opened_by_reset` (`NOT NULL DEFAULT
  FALSE`, #689) marks a session a password reset's first factor opened, as it does on
  `aster_forge_auth_pending_sign_ins`.
- `com.astercosm.forge.config/m20261204_000001_system_config`
  (`aster_forge_config::system::migrations()`, feature `migrations`) — `aster_forge_system_config`.
- `com.astercosm.forge.auth/m20261203_000001_verification_tokens`
  (`aster_forge_auth::verification::migrations()`, features `verification` and
  `migrations` of `aster_forge_auth`) — `aster_forge_auth_verification_tokens`.
  Products' `contact_verification_tokens` (and Drive's `mfa_email_codes`) are
  discarded at adoption, not imported: outstanding links and codes stop working
  and users request new ones.
- `com.astercosm.forge.auth/m20261203_000002_verification_cooldowns` (same set)
  — `aster_forge_auth_verification_cooldowns`. Nothing is imported: products
  derived their cooldowns from token timestamps, and those tokens are discarded.
- `com.astercosm.forge.external_auth/m20261203_000001_external_auth_identities`,
  `…/m20261203_000002_external_auth_login_flows` and
  `…/m20261203_000003_external_auth_pending_flows`
  (`aster_forge_auth::external::store::migrations()`, features `external` and `migrations`) — the external identity,
  login flow and pending flow tables (#148). The identities' `account_id` references the
  account table (`ON DELETE RESTRICT`), so the set requires `com.astercosm.forge.auth.accounts`:
  extend `aster_forge_auth::accounts::migrations()` too, and import accounts before identities
  (#230).

- `com.astercosm.forge.tasks/m20261211_000001_tasks` and
  `com.astercosm.forge.tasks/m20261211_000002_task_lanes` (`aster_forge_tasks::migrations()`,
  feature `migrations`) — `aster_forge_tasks`, the task queue Forge now owns (#695): one row per
  task with its lifecycle columns, the product's namespace, kind, byte-wise `target`,
  `dedupe_key` (unique per namespace) and `subject`, and indexes for due claims, lease
  takeovers, ensure lookups, subject listings and retention; and `aster_forge_task_lanes`, one
  row per declared lane, which a claim locks to serialize the lane's cluster quota. A row set aside
  carries why in `quarantined_for` (`unreadable` or `finish`). Products
  import their `background_tasks` rows with `aster_forge_tasks::legacy::import_tasks`, keeping
  ids; the scheduled-run history (`system_runtime`) is not imported.

- `com.astercosm.forge.config/m20261223_000001_system_config_lock`
  (`aster_forge_config::system::migrations()`, feature `migrations`) — the singleton
  `aster_forge_system_config_lock` row that serializes dependency-validated configuration writes
  across transactions (#506). The row is created on first use; no data import is needed.

Products adopting it add one import migration per legacy table (see
**Forge-owned tables in their own history**). The adoption release needs a hard
cutover: stop old instances before the new one migrates. (#139)

The `system_config` adoption stops on a legacy value over 65,535 bytes (possible only on
`PostgreSQL` and `SQLite`): the error names the key, its length and the cap; shorten it in
`system_config` and run the migrations again (#713).

### Added

- **Mail enqueue request and error shape (`aster_forge_mail`, #984)** — `MailOutboxCreate::idempotency_key` is text (`String`), validated by `create_in` as an `IdempotencyKey`, so a product derives the key as text and maps one typed error instead of building the type; a refused key is `MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError)` and writes nothing. Breaking: `MailOutboxCreate::idempotency_key` changes from `IdempotencyKey` to `String` and `MailOutboxStoreError` gains `InvalidIdempotencyKey`, so exhaustive matches add an arm. Product adoption: AsterDrive's nine enqueue sites and AsterYggdrasil's `outbox_create` pass the derived key text (`key.as_str().to_owned()` or `"purpose:id".to_owned()`). `MailOutboxStore::create_in` documents the post-commit wake contract (notify `MailOutboxConsumer::wakeup()` after the commit, as the account flows do).
- **Template catalog validate-only entry point (`aster_forge_mail`, #986)** — `MailTemplateCatalog::validate_registrars(&[MailTemplateRegistrar])` applies the build-time rules without keeping a catalog, for a product that builds the catalog lazily (`OnceLock`); it agrees with `from_registrars` (`validate_registrars(r) == from_registrars(r).map(|_| ())`).
- **Stable `MailConfigError::code()` (`aster_forge_mail`, #986)** — a `&'static str` label composing the refused setting and the rule (`<field>.<problem>`, such as `from_address.invalid_email`), never the value, for metrics and log labels; products branch on `field`/`problem` and label with `code()`. `MailTemplateCode` documents its `Cow<'static, str>` (so `Clone`, not `Copy`), and `MailSender::send_timeout` documents that it is required by design.
- **`aster_forge_cache::cache_backend_forward!` (`test-support`) and group ergonomics (#989)** — the test-support feature (enable it in `[dev-dependencies]`, never in production builds) adds the forwarding macro for a `CacheBackend` test double: inside a `#[async_trait::async_trait]` `impl` block it writes every method forwarding to an inner backend and leaves `except` methods to the caller, so a double cannot silently skip a required method. Production wrappers write forwarding by hand (the trait deliberately has no default implementations and production builds do not compile the macro). `GroupFill` is `Clone` (a clone is the same guard; only the first fill lands), and `CacheBackend::delete_one_in_group` deletes one leaf (the default calls `delete_in_group` with that one leaf). Product adoption: AsterDrive's forwarding test doubles open the feature in `[dev-dependencies]` and drop their hand-written forwarding, and its single-leaf `delete_in_group(..., &[leaf])` calls use `delete_one_in_group`.
- **`RuntimeCorsPolicy::default()` and `PublicSiteOrigins::try_from(Vec<String>)` (#976)** — `RuntimeCorsPolicy::default()` is the disabled policy (`CorsGrant::Disabled`, no preflight cache or public origin), for a product literal that only overrides a few fields. `PublicSiteOrigins::try_from(Vec<String>)` normalizes and de-duplicates a list the way `FromStr` does (blank entries dropped; an empty list is valid), so products stop round-tripping a list through JSON text.
- **`SystemConfigStore::ensure_system_value_if_missing_in` (`aster_forge_config`, #1012)** — the in-transaction form of `ensure_system_value_if_missing`: it takes `txn: &impl InTransaction`, checks the value with the store's registry in `txn` (a dependency validator reads the rows of `txn`, uncommitted writes included), inserts with `insert_locked` and stamps from the store's clock, so the insert commits or rolls back with the caller's transaction. `ensure_system_value_if_missing` opens its own transaction and calls it. Product adoption: AsterDrive `src/db/repository/system_initialization_repo.rs` calls it inside the storage-topology write transaction instead of the workaround (`find_in` + `upsert_in`); no other product call site exists.
- **`Arc<SyncRuntimeConfig<R>>` is a `ConfigValueLookup<R>` and a `CheckedCache` (`aster_forge_config`, #975)** — products keep the runtime cache behind an `Arc` (`RuntimeConfig::values() -> &Arc<SyncRuntimeConfig<Product>>`), so `ConfigKey::read` and `ConfigCheck { cache }` accept it directly without `.as_ref()` or `&**`. Product adoption: AsterDrive and AsterYggdrasil drop those dereferences at their config read sites; the single-value behavior is unchanged.
- **`DatabaseErrorKind::NotFound` for `sea_orm::DbErr::RecordNotFound` (breaking, `aster_forge_db`, #979)** — `database_error_kind`, `DriverError::kind` and `DbError::database_error_kind` classify `DbErr::RecordNotFound` (a query that required a row matching none, from `require_one` or reading back an inserted or updated model) as `DatabaseErrorKind::NotFound` (`as_str()` `not_found`, `Display` `not found`); `is_retryable()` is false and `DbError::kind()` stays `OutcomeUnknown`, because the same error can follow a write whose readback found no row (a caller that knows it wrote nothing may treat it as rolled back). Breaking: `DatabaseErrorKind` gains a variant, so exhaustive matches add an arm. Product adoption: AsterDrive `src/errors.rs` and AsterYggdrasil `src/errors.rs` map `DatabaseErrorKind::NotFound` to their not-found response and can stop intercepting `sea_orm::DbErr::RecordNotFound` before converting to `DbError`.
- **`ConfigNotificationError::is_unavailable` (`aster_forge_config`, #998)** — the typed check for a retryable notification outage: true when a Redis publish or subscribe failed with a `RedisDriverError::is_unavailable()` driver error, false for a closed or lagged in-memory channel, a refused endpoint (`Open`), a negative database selection or an ended stream. Products map true to a retryable 503 and the rest to an internal error without downcasting the source. Product adoption: AsterDrive `src/errors.rs` and AsterYggdrasil `src/errors/convert.rs` branch on it when mapping `ConfigCoreError::Notification`.
- **`MasterKey` `FromStr` and serde, with the legacy raw-key contract documented (`aster_forge_crypto`, #999)** — `MasterKey` implements `FromStr<Err = MasterKeyProblem>` with `MasterKey::new`'s rules, and a new `serde` feature (implies `master-key`) adds `Serialize`/`Deserialize` for configuration fields: deserialization validates and never echoes the key, while serialization writes the key itself for configuration storage only. `Display` stays redacted, so `MasterKey` is not a `SettingValue`/`ConfigKey` type. `SecretSealer` and the crate docs state that keys predating `MasterKey` validation are not sealers: open and reseal legacy envelopes with `decrypt_secret` directly, then use a sealer under a validated `MasterKey`. Product adoption: AsterYggdrasil `src/config/secrets.rs` drops `serialize_master_key`/`deserialize_master_key` and uses the derived serde impls; AsterDrive can type `mfa_secret_key` and `storage_credential_secret_key` as `MasterKey` when it builds its sealers once.

- **`aster_forge_mail::MailOutboxDispatchConfigError` and `MailOutboxDispatchConfig::mark_sent_retry_delays_ms(delays)`** — dispatch configuration is validated at construction; retry delays go through a setter capped at 300,000 ms total (#506).
- **`aster_forge_storage_core::S3BucketProblem` and `S3ConfigError::InvalidBucket`** — S3 bucket names are validated against the S3 rules (3–63 chars, `[a-z0-9.-]`, alphanumeric ends, no adjacent dots) (#506).
- **`aster_forge_config::system::MAX_RELOAD_MESSAGE_BYTES` and `ConfigCoreError::ReloadMessageTooLarge { max_bytes }`** — config reload messages are bounded before JSON decoding (1 MiB) (#506).
- **`aster_forge_metrics` OTLP diagnostics: `OtlpExportSnapshot::{last_request_bytes, consecutive_failures}`** — records the last encoded request size and the current consecutive failure count; ten consecutive failures escalate with one WARN (#506).
- **`aster_forge_webdav::testing::assert_refresh_refuses_expired_lock` (`test-support`)** — product tests can assert that their `DavLockSystem::refresh` refuses an expired lock with `DavLockError::TokenMismatch`, as the lock port contract requires ("an expired lock never comes back"); the `refresh` docs point to the helper.
- **`aster_forge_redis::validate_client_tls` and `aster_forge_middleware::security_headers::CONTENT_SECURITY_POLICY_VALUE` / `CONTENT_SECURITY_POLICY_DENY_VALUE`** — the Redis helper applies the same fail-fast TLS check as `client()` to a caller-built `redis::Client` (used by `aster_forge_events::RedisEventBus::from_client`), and the security-headers constants carry the new defaults (`frame-ancestors 'self'`, and `'none'` when an existing response sets `X-Frame-Options: DENY`).
- **Bound series handles replace label-argument recording on the typed instruments
  (`aster_forge_metrics`, #454)** — **Breaking:** the typed handles no longer record with labels
  as an argument: `ProductCounter::{inc, try_inc}`, `ProductGauge::{set, add, try_set, try_add}`,
  `ProductHistogram::{observe, try_observe}`, `ProductUpDownCounter::{add, try_add}`,
  `ProductSnapshotCounter::{set, try_set}` and `ProductSnapshotUpDownCounter::{set, try_set}`
  with `(labels, value)` are removed. The one recording entry is `bind(labels)`, returning
  `BoundCounter`, `BoundGauge`, `BoundHistogram`, `BoundUpDownCounter`, `BoundSnapshotCounter` or
  `BoundSnapshotUpDownCounter`; those handles carry `inc`/`set`/`add`/`observe` and `try_*` with
  the value only and are `Clone` for sharing across threads. `bind` never fails: it resolves (or
  creates) the series once with the label and budget validation, and a refusal
  (`InvalidLabels`, `SeriesLimit`, an integer label that does not parse, `Closed` after shutdown)
  stays on the handle — `try_*` returns it and the infallible records count it as an observation
  failure, with `Closed` checked first. Bind once per fixed label set to record with no series
  lookup and no lock (atomics and the OTel bound instrument only), or bind per call for changing
  labels (the old one-lookup cost). Gauge and snapshot values are kept in atomics on this
  side and published by the observable collection callback (gauges register as observable
  gauges, so there is no synchronous SDK gauge write that can fall behind a concurrent one):
  gauge `set` stores and `add` accumulates with compare-exchange (Release/Acquire), cumulative
  snapshots check with compare-exchange, and a series is exported only after its first update.
  Integer labels are keyed by their parsed value, so equivalent spellings (`"200"` and `"0200"`)
  resolve to one series and one exported attribute; an empty integer label stays absent from
  the export and distinct from a parsed zero. The infrastructure recorder binds its fixed HTTP
  outcome and active-request series once at startup, and rate-limit metrics bind each tier's
  decision series on first use. A disabled (noop)
  instance validates and allocates nothing at `bind`. `examples/recording_cost.rs` measures the
  single-threaded, per-call-bind multi-threaded and pre-bound multi-threaded paths.
- **Sink health counters and stderr edge reports for the non-blocking outputs
  (`aster_forge_logging`, #900)** — `LoggingGuard::sink_health()` returns a `SinkHealth` with
  cumulative `dropped_lines` (lines a full non-blocking queue refused; 128,000 buffered) and
  `write_errors` (writes or flushes the output refused, which tracing-appender's worker loop
  swallows), summed over the configured `fmt` outputs and saturating. Each output also reports
  on stderr at the edge, since the worker cannot log through the subscriber it serves: the
  first failed write of a run (`writing to the log file "<path>" failed; lines are dropped
  until it recovers: <error>`, `writing to stdout ...` for the console), its recovery
  (`... works again after N failed writes`), and the first dropped line ever observed
  (`log output "file" dropped lines: the queue is full (capacity 128000), dropped_lines=1`).
  The docs state the file outputs' bounds explicitly: time rotation and file-count retention
  only, no byte cap (`rotation = "never"` is unbounded); disk limits are the deployment's.
  No configuration or output format changed.

- **A bearer session minted for product tests (`aster_forge_auth`, feature `test-support`, #920)**
  — `sessions::test_support::issue_bearer(accounts, sessions, auth, account, lifetime, keep)`
  issues a live bearer session for an existing account in the caller's transaction through
  `AccountStore::lock` and `Sessions::issue_bearer_in`, without the credential verifier, second
  factors, audit or product hooks, and returns `Option<BearerIssue>` (`None`: no live account
  with that id; `Issued` carries the `sid`, token and the account's lock for the product's rows in
  the same transaction; `Restricted` writes nothing). Product tests that need a session row as
  the parent of their own `sid`-keyed table no longer reassemble the sign-in.

- **External identity unlink as an account flow, its audit event, and identity reads by id
  (`aster_forge_auth`, feature `external`, #943, #945)** —
  `ExternalFlows::unlink_in(held, IdentityId, &context) -> Result<Unlink,
  ExternalFlowError<H::Error>>` deletes the identity of the account `held` locks in the
  product's transaction and audits `AccountEvent::IdentityUnlinked` (`identity_unlinked`); no
  mail is sent (its owner removed a way to sign in). `Unlink::NotLinked` (an unknown id,
  another account's identity, already unlinked) writes nothing. `FlowAudit::identity()` returns
  the `IdentityAudit` (`provider()`, `namespace()`, `subject()`) both `IdentityLinked` and
  `IdentityUnlinked` audits now name; `Debug` hides the subject.
  `ExternalIdentityStore::find_for_account(account, id)` reads one identity by its id scoped to
  its owning account (`None` for another account's or an unknown id), so
  `DELETE /links/{id}` routes no longer page through `list_for_account` to resolve an id.
  Breaking: `ExternalIdentityStore::unlink_in` is no longer public — products call
  `ExternalFlows::unlink_in` with the locked account and session (`Held` from
  `lock_session`); `AccountEvent` has a new variant, so exhaustive matches add an arm.

- **Delta reads of the audit writer's counters (`aster_forge_audit`, #914)** —
  `AuditWriter::checkpoint()` returns an `AuditWriterCheckpoint` and
  `AuditWriter::snapshot_since(&mut checkpoint)` returns an `AuditWriterDelta`: the growth
  (saturating) since the checkpoint of `refused_full`, `refused_not_running`, `refused_invalid`,
  `refused_clock`, `truncated` and `key_conflicts`, with the writer's current `state` and lane
  failures (`batch_failure` / `direct_failure` as `Option<WriteFailureClass>`). The call advances
  the checkpoint, so consecutive deltas add up to the cumulative change and one historical
  refusal no longer latches a health check degraded; a checkpoint from a rebuilt writer counts the
  new writer's totals from zero. `snapshot()` stays cumulative and unchanged.

- **`AuditWriter` fault injection for product tests (`aster_forge_audit`, feature `test-support`,
  #913)** — `AuditWriter::faults()` returns a `testing::AuditWriterFaults` handle;
  `arm(testing::AuditWriterFault::Full)` / `arm(testing::AuditWriterFault::NotRunning)` refuses
  records at admission with `AuditRecordError::Full` / `NotRunning` and counts them in
  `snapshot().writer.refused` (the snapshot adds the injected counts), while
  `arm(testing::AuditWriterFault::WriteFailure(WriteFailureClass))` fails every write attempt as
  `injected_fault` before the database is reached, driving `batch_failure` / `direct_failure` for
  both lanes without touching `aster_forge_audit_logs`. `clear()` resumes normal operation.
  `test-support` now also enables `aster_forge_db/test-support`, so a release-profile build with
  it fails. Breaking (test-support surface): test-support items live under the public `testing`
  module (RFC 0004) — `testing::AuditLogRetention` moves there from the crate root, and the new
  `testing::AuditWriterFault` / `testing::AuditWriterFaults` are exported only there.

- **A termination signal interrupts a hung startup (`aster_forge_runtime`, #912)** —
  `AsterRuntime::run` installs the signal handler before startup and checkpoints every startup
  phase on the runtime's shutdown token: a signal mid-startup drops the hung phase future, skips
  every later phase, cleans the components that started (their shutdown phases run; the
  product stop hook does not, and components whose startup never began are skipped) and returns
  `AsterRuntimeError::StartupCancelled { startup_report, shutdown_report }` — how far startup got
  and what was cleaned up. `StartupReport::was_cancelled` reports the cancellation to direct
  registry users. Breaking: `AsterRuntimeError::StartupCancelled` is a new variant, so products
  matching the error exhaustively add an arm.

- **A public `ConfigReadError::refused(key, source)` for a `DerivedConfig` build function's
  cross-key refusals (`aster_forge_config`, #933)** — a combination of stored settings that is
  valid key by key but not together (a runtime policy's own `validate`, such as the CORS
  wildcard-with-credentials check products retire onto #911) had no way to return a keyed
  refusal: the constructor was `pub(crate)` and `ConfigKey::read` wraps only a single stored
  value's own parse error. Products now refuse the configuration change with the same error the
  read path uses. `Display` and `Debug` follow the type's contract: the key, never the stored
  text.

- **A product upgrade preflight under the migration lock, before any Forge entry
  (`aster_forge_db_migration`, #874)** — `MigrationLockOptions::with_preflight(ProductPreflight)`
  declares the one place a product refuses an upgrade its data cannot take.
  `run_product_migrations` (and `testing::run_product_migrations_until`) calls it under the lock,
  after both histories are classified and before the first Forge entry, with the product
  migrations the run applies (`PendingProductMigrations`); a run that applies none does not call
  it. It reads through `PreflightConnection` (`backend`, `query_all`: no `execute`, no
  `ConnectionTrait`; read-only is the contract: a refusal commits a write, on every backend),
  runs every check and pushes each refusal, a type of the check's own implementing
  `RefusedCheck`, into one `PreflightRefusal`. A refusal is
  `ForgeMigrationsError::PreflightRefused` with nothing changed on SQLite, PostgreSQL and MySQL;
  `Display` and `Debug` name no stored value and `operator_detail()` lists each check's
  `RefusalReport`. A failed statement in it is `ForgeMigrationsError::Preflight(DriverError)`; a
  check that does not fit the database (a name that is no identifier, a missing table or column)
  is `PreflightError::Unfit` holding the check's own error (no stored value in its `Display`,
  `Debug` or sources), reported as `ForgeMigrationsError::PreflightUnfit` (`Misconfigured`).

- **An administrator proves or unproves an account's address (`aster_forge_auth`, #891)** — two
  new `AdminChange`s for `administer_in` (both products' admin user management: AsterYggdrasil
  #132, Drive's `PatchUserReq.email_verified` move onto it). `Prove` asserts the address proven
  from any standing (an account awaiting activation leaves its wait and its window),
  `email_proven_at` stamped; already proven, nothing to do; nothing else moves. `Unprove`
  withdraws the proof, only of a proven account, to the explicit target `Unchecked` — never to
  `AwaitingActivation`, which would put a real account under the registration window upkeep's
  removal — with the time of the proof cleared. The withdrawal's consequences are decided in
  `lifecycle::next`: every session ends (the session version moves) and every outstanding reset
  and email-change link ends (a live one would prove the address again — a reset by its mail, a
  confirmation by its own; the pending change itself stays, to cancel or re-mail); the account
  may still sign in
  (`Unchecked`'s rule — a product that wants it out batches `Status(Disabled)`), and a password
  reset stays possible but removes what gives access without a sign-in and re-proves the address
  by the mail that carried the link. Each change is audited (`admin_email_proven`,
  `admin_email_unproven`), each refusal likewise; no notice is mailed. A batch naming a prove or
  an unprove beside an activation or an address move — or both a prove and an unprove — is
  refused before the product is asked (`FlowError::ConflictingChanges`): one decision of the
  standing per batch. The product's guards stay in `may_administer_in`
  (`AdminRequest::Change`), which matches the new variants exhaustively: Drive's
  initial-admin-email-verification guard is its own rule there, and Forge hard-codes no
  "first account" rule. Breaking: `AdminChange` and `AdminAction` gain variants, so products
  match them in `may_administer_in` and their audit filters.

- **`Sessions::bearer_by_id` (`aster_forge_auth`, #876)** — reads a bearer session by its id, for
  a product that kept the id and not the token (AsterYggdrasil's `hasJoined` checks the session
  a launcher's `join` recorded). It applies `bearer(token)`'s rule (`rows::is_live`, one private
  function for both) and promises one thing: `Some` only for a live bearer session. `None` for an
  unknown id, a browser session's id, a revoked or expired session, a moved version (a password
  change, an administrator ending the sessions) or an account that may no longer sign in. A
  rotation keeps the id, so it answers across refreshes.

- **`aster_forge_db::check_server` (#866)** — the server check of `DatabaseOpen::open`, public:
  `check_server(&DatabaseConnection) -> Result<(), DbOpenError>` refuses a server Forge does not
  support with the same `DbOpenError::Server(ServerProblem)` answers (MySQL older than 8.0.19,
  MariaDB, TiDB, an unreadable version, a `STATEMENT` binary log), and passes PostgreSQL and
  SQLite without a query. `open` calls it; there is one implementation. A product calls it on a
  connection it opened itself, such as an offline migration tool's read-only source or
  single-session target, and drops its own copy of the version rule (AsterYggdrasil's
  `database-migrate` `validate_server_version`). A failed query is `DbOpenError::Connect`; it
  never returns `DbOpenError::Config`.

- **A session's recency, read with its authentication (`aster_forge_auth::sessions`, #861)** —
  `LiveRequest::recent_until() -> Option<DateTime<Utc>>`: until when the session counts as recent
  for `Recency::Recent` (its sign-in time plus `RECENT_SIGN_IN`), or `None` once it no longer
  does. `Sessions::live`, and so `BrowserSessions::authenticate` (`BrowserAuth::Cookie` and
  `Bearer`), compute it from the session row and the clock reading they already make, with no
  further query, judged as `lock_session` judges recency (within `RECENT_SIGN_IN` of this clock
  either way). A product reads it before it opens a form for a recent action (adding a passkey,
  linking a login, changing the address) and asks the user to confirm who they are
  (`AccountStore::reverify`) first. It is advisory only: it is read without a lock, and the
  action still decides under the account's lock, so the product keeps its confirm-and-retry path
  for a window that ends in between. The recommended flow is in the crate docs.

- **A WARN for a proxy missing from `trusted_proxies` (`aster_forge_middleware::client_ip`,
  #858)** — the client-address middleware (Actix and Axum alike) logs one WARN the first time a
  request whose peer is not a trusted proxy carries `X-Forwarded-For`, `Forwarded`,
  `X-Forwarded-Proto` or `X-Forwarded-Host`: the headers are ignored, the client address is the
  peer, the proxy's addresses belong in `trusted_proxies`, and `Forwarded` is never read. It names
  the headers present (`forwarding_header_list`, never their values) and the peer's class only
  (`peer_scope`: `loopback`, `private` or `public`; `peer_ip_version`), never an address. Only the
  direct peer is checked. Once per trusted proxy list: its clones share the flag, so
  a list parsed at startup warns once per process, never per request. Address resolution is
  unchanged. The hook is `TrustedProxies::warn_untrusted_forwarding(peer, header_names)`
  (`aster_forge_utils`), which only the middleware calls; `TrustedProxies` equality still compares
  the entries only. Product adoption: none; products pick it up with the middleware.

- **`aster_forge_audit::PAGE_LIMIT_MAX` (feature `store`, #841)** — the largest page
  `AuditLogStore::find_with_filters_cursor` returns (200) is public, named as
  `aster_forge_auth::accounts::PAGE_LIMIT_MAX`; the store cuts `AuditLogQuery::limit` to it as
  before. A product's route clamps the client's `limit` to the same constant instead of repeating
  the number. Product adoption: AsterYggdrasil drops `AUDIT_LOG_PAGE_MAX` and writes
  `limit_or(50, PAGE_LIMIT_MAX)`.

- **`TaskQueue::count(&TaskFilter)` (`aster_forge_tasks`, #831)** — how many of the queue's
  tasks match a filter, one `COUNT(*)` with `list`'s filter, for an overview's counts (queued,
  running) without reading a page. Product adoption: replace a one-task `list` read for its
  `total`.

- **`Bounded::widen` (`aster_forge_utils`, #827)** — `Bounded<B>::widen::<C>()` reads a duration
  setting as another whose range holds all of its own (the registration window as a link lifetime, in
  `aster_forge_auth`): a duration into a duration only, and a narrower target does not compile,
  as `get::<T>()` checks its integer (in a build, a test or a doctest; `cargo check` does not
  report it).
- **`aster_forge_middleware::browser::BrowserHeaders` (feature `browser-session`, #826)** — reads
  the request `aster_forge_auth`'s browser session transport takes from an Actix `HttpRequest`
  (`BrowserHeaders::from_actix`) or an Axum request's `Parts` (`BrowserHeaders::from_axum`): the
  method, every `Cookie` header in order, the `RequestOrigin` the client-address middleware
  stored, and the `Origin`, `Referer`, `Sec-Fetch-Site`, `X-CSRF-Token` and `Authorization`
  headers (missing ones `None`, a value that is not UTF-8 as `"\u{fffd}"`). `request()` lends the
  `BrowserRequest`. Without the client-address middleware it answers `MissingRequestOrigin`
  (a wiring bug: `500`). The feature brings `aster_forge_auth/accounts`; enable `actix` or
  `axum` with it. Product adoption: AsterYggdrasil's `services/auth/request.rs` `BrowserHeaders`
  goes (its `bearer_token` and refusal mapping stay); AsterDrive calls it where it adopts the
  browser transport.

- **`ScheduledTaskDbStore::record_run(entry, outcome)` (feature `test-support`, #819)** — records
  one finished run of a scheduled task through the store's own ensure, claim and completion, so
  `statuses()` and `events()` read what a real run leaves; `FencedWrite::Fenced`, with nothing
  recorded, when the task is not due. Product adoption: replace the tests' hand-written ensure →
  claim → complete (Yggdrasil's admin overview tests).

- **A scheduled task's run status, kept by Forge (`aster_forge_tasks`, #695)** — a scheduled body
  returns `ScheduledRunOutcome` (`Idle`, `Worked { summary }`, `Degraded { code, text }` (#817),
  `Failed { code, text }`; a panic
  is `Failed { code: "panic" }` with Forge's own text, never the payload), and the completion
  applies it to the task's catalog row through one explicit state machine,
  `ScheduledRunState::next(&outcome, finished_at) -> ScheduledRunTransition` (`ScheduledHealth`
  `Healthy` / `Failing { since, consecutive, severity }`, and up to two `ScheduledRunEvent`s, the one event
  type the store writes and reads back). Events are written only at
  the edges and for runs that did work: `degraded` or `failed` when a failure run starts, `recovered` (with its
  length) when it ends, `worked` per run that did work; an idle healthy run writes nothing. The
  completion locks the row, checks the claim's fence on what it read and writes the status and
  events in the same transaction; a completion whose claim moved on writes nothing. Admin pages
  read `ScheduledTaskDbStore::statuses(&namespace)` (one `ScheduledTaskStatus` per task, with its
  display name; rows of tasks no longer registered stay listed) and
  `ScheduledTaskDbStore::events(&namespace, limit, cursor)` (a
  `CursorPage<ScheduledTaskEvent, IdCursor>`, newest first; paging by id can miss an event a
  `PostgreSQL` commit lands behind a page already read). The interval is read once per run and
  kept between one second and a year.
- **`TaskLaneName::MAINTENANCE` (`aster_forge_tasks`, #695)** — the lane of the queue kinds Forge
  domains ship (#706); a product declares it with its limits like any of its own lanes.

- **Invitations as a Forge account flow (`aster_forge_auth`, feature `invitations`, #683)** — an
  administrator invites an address, Forge mails the link, and accepting it creates the account with
  the address proven: the mail is the only way the link leaves Forge (47's option A: no invitation
  URL). `AccountFlows::issue_invitation_in(auth, &by, &email, ctx) -> InvitationIssue`,
  `revoke_invitation_in(auth, &by, id) -> InvitationRevoke`, `find_invitation(token) ->
  Option<FoundInvitation>` and `accept_invitation_in(auth, found, &username, &password, ctx) ->
  InvitationAcceptance`; `AccountStore::invitation_page(limit, cursor) -> CursorPage<Invitation,
  DateTimeIdCursor>` (one snapshot for the page and its total). The invitation is a row of the new table
  `aster_forge_auth_invitations` (entry `com.astercosm.forge.auth.accounts/m20261212_000001_invitations`),
  its own lifecycle (`accounts::lifecycle::invitation`, pure `next`, deciding in the account
  lifecycle's shape: `Decision`, `Need` for the product's decision and the address's owner, `Refusal`
  with its audits); the account an acceptance
  creates is the account lifecycle's `Event::AcceptInvitation` (`Write::Create`, then the new
  `Write::Prove`, audited `AccountEvent::CreatedThroughInvitation`). `FlowPolicy::with_invitation_lifetime`
  (default seven days); one invitation mail a minute and five a day
  per address. Who may invite is the product's `may_administer_in` (`AdminRequest::Invite`): a refusal is
  `InvitationIssue::Refused`, audited (`AdministrationRefused(AdminAction::Invite)`, naming the
  address through `AuditedAccount::NotInvited`), and spends no allowance slot. Revoking asks
  nothing: it only takes access away, so the product's route guard decides. Breaking for
  products' exhaustive matches: `FlowMail::Invitation(InvitationMail)`, `AdminRequest::Invite`,
  `AdminAction::Invite` (`AdminAction::ALL` lists 14 with feature `invitations`, 13 without), `AuditedAccount::NotInvited`,
  `AccountEvent::CreatedThroughInvitation`, `FlowError::InvitationEndedMeanwhile`, and
  `AccountStoreError::CorruptInvitation`.

- **A retention for the mail outbox (#749, #706)** — finished rows (sent, failed, superseded) were
  kept forever. The outbox's upkeep (`MailOutboxStore::upkeep`, below) deletes the ones that
  finished (`updated_at`) longer ago than the product's retention, through `KeyOrdered` batches of
  256 that skip a row another transaction holds. A pending, retry or processing row is never
  deleted. A row's payload is still cleared the moment it is sent, fails for good or is
  superseded; the retention bounds how long its metadata (recipient, template code, delivery
  fields) stays. The auth threat model's §4 now says a link mail's payload holds the link in
  clear until the mail is sent.

- **Forge purges a deleted account's content (`aster_forge_auth`, `aster_forge_tasks`, #706)** —
  a deletion queues the account purge in its own transaction (`AccountPurge`, kind
  `com.astercosm.forge.auth.account_purge`, in the product's task queue), so no product writes
  its own purge task: the lifecycle's deletion transition carries a `Purge::Queue` effect, which
  the executor applies after the product's hooks. The product registers `flows.account_purge()`
  on its consumers (`TaskLaneName::MAINTENANCE`) and implements one batch of it,
  `AccountHooks::purge_deleted_in(txn, &DeletedAccount, &mut Self::PurgeEffects) -> PurgeStep`
  (`More` or `Done`), with the effects it records for after each batch's commit
  (`type PurgeEffects: TransactionEffects`, `purge_effects()`; `()` when it has none). Each batch
  runs in a transaction of its own under the deleted account's lock; a live or unknown account
  runs no batch. The batch that answers `Done` records the purge as finished (the account row's
  new `purged_at`, in the unreleased accounts entry) in its own transaction, so the content's last
  removal and the record commit together. Database and retryable product errors retry by
  themselves (five attempts); the operator's text carries the product error's source chain. The
  task is named after its account and targets it (`account:<id>`). The account flows' upkeep
  reconciles on every run: up to 64 deleted accounts without `purged_at`, in id order, each get a
  live purge task through the queue's `ensure` (a final failure is retried with `retry_in`), so a
  purge that failed for good or that an operator canceled (a cancellation only pauses it) is
  queued again. The task's output is `AccountPurged { batches }`, the last attempt's. Task kind names may be reverse-DNS
  (`TaskKindName`, segments joined by `.`), so a Forge domain's kinds never collide with a
  product's.

- **Forge domains ship their upkeep as scheduled tasks (`aster_forge_tasks`, `aster_forge_audit`,
  `aster_forge_mail`, `aster_forge_auth`, #706)** — each domain builds one `ScheduledTask` the
  product registers in its leased group, so no product schedules Forge's cleanups itself:
  `TaskQueue::upkeep(group.events(), ..)` (finished tasks and the scheduled task events past the
  retention, the events table had no retention before; and the quarantine recheck on every pass,
  also when kept forever; the events are the group's own, `ScheduledRuntimeTaskGroup::events`
  returning `ScheduledEvents`, so they are purged under the scheduler's namespace whatever the
  queue's), `AuditLogStore::upkeep` (new feature `tasks`),
  `MailOutboxStore::upkeep` (feature `runtime-component`), `AccountFlows::upkeep(&sessions, ..)`
  (ended sessions and pending sign-ins, expired verification links and codes, free allowance
  slots, expired unactivated registrations; Yggdrasil's adoption scheduled no verification
  cleanup, so those rows grew) and `ExternalStores::upkeep` (expired login and pending flows). The
  settings are value types the product declares keys for in its own config groups, read on every
  run through `UpkeepSettings`: `UpkeepInterval` (1 minute to 1 day) and `RetentionDays` (0 to
  36,500 days; 0 keeps forever). A stored retention that does not read (a negative value written
  outside the product's check, which the type's parse refuses) keeps every row, with one WARN,
  never the default; a bad interval WARNs once for every domain that reads it. Every step of a
  run runs; the run is `Failed` with the first failing step's code, `Worked` with what each step
  deleted, or `Idle` (`UpkeepSteps`). A step deletes in calls of at most 10,000 rows, and a run calls
  again while it is behind (#820), at most 256 rows per transaction: `aster_forge_db::retention` has the one cutoff (`cutoff`,
  `None` on overflow or at or before the Unix epoch) and the one batched delete
  (`delete_in_batches`) the events, audit and mail outbox retentions use; the task purge shares
  the cutoff and the batch size. `TaskLaneName::MAINTENANCE` stays for the account
  purge kind of #706's second part.

- **`aster_forge_db::is_row_decode_failure` (#695)** — whether a `DbErr` is a row value the driver
  could not read into its Rust type (out of range, an unparsable time, `PostgreSQL`'s `infinity`)
  rather than a failed statement or connection, so a store reading rows one at a time can set
  such a row aside instead of failing (`aster_forge_tasks`' claims, purges and reads do). For
  reads only: after a write with `RETURNING` the same error means the write took effect.

- **The task lifecycle as one explicit state machine, in a Forge-owned table (`aster_forge_tasks`,
  #695)** — `TaskState::next(&event, now)` is the only transition function of a queued task
  (`TaskPhase`, `TaskEvent`, `TaskTransition`, `TaskRefusal`, `ProcessingToken`,
  `TaskFailureRetry`, and `TaskEffects` with `TaskLeaseEffect`, `TaskNotify` and
  `TaskOutcome`): claim, heartbeat, progress, success, failure with its retry decision, release,
  cancellation request and acknowledgement, operator retry and retention, each with its refusal
  (a stale token, a pending cancellation that is never overwritten, a lease not ended).
  `TaskStore` (feature `store`, a `ForgeStore` connected with the process's `RuntimeId`) persists
  it in `aster_forge_tasks`: one executor locks the task's row, reads the clock after the lock,
  asks `next` and writes the new state with the run's own columns (final progress and steps on
  success, steps and a message cut to its column on failure, a fresh run on an operator's retry)
  in one statement by id, without reading it back. Only the lane's claim builds a `Claim`: it
  locks the lane's row (an idle poll writes nothing),
  counts the lane's live leases against its cluster quota and takes due tasks with
  `SKIP LOCKED`, walking candidate ids in keyset pages (compared in SQL, nothing decoded to page)
  and decoding each locked row on its own: a row another transaction holds or one the lifecycle
  refuses is passed over without spending a slot, at most 256 per claim or purge. A row that does
  not decode (a value the lifecycle does not know, an exhausted token on a queued or held row, a
  lease past the longest lease after the row's last write, or a value the driver cannot read at
  all: an `int` past `i32::MAX` or a date-only text on `SQLite`, a zero date on `MySQL`,
  `infinity` or a year past `chrono`'s range on `PostgreSQL`) is **quarantined**: its own
  nullable `quarantined_at` column is set by id (nothing else needs to decode), claims and purges
  skip it from then on, and the store's reconcile (a step of the tasks domain's upkeep, #706, run
  on every pass whatever the retention) rechecks up to 256 quarantined rows and clears the mark of
  each that decodes again, so a row repaired in place is claimed after the next reconcile. Correctness
  rests on the quarantine alone; no SQL condition tries to predict decoding. The cluster quota
  counts neither quarantined rows nor leases past the longest lease from now. `apply`, `apply_in`
  and `fence_in` return `CorruptRow` for such a row and write nothing. `find` returns
  `CorruptRow`, and `list` (one statement per page, at most `TASK_LIST_LIMIT_CEILING`, 1000, an
  overflow ceiling below which products keep their own limit) reports such rows beside the page.
  A claim or purge that quarantines rows logs one WARN; each reconcile counts its namespace's
  quarantined rows, WARN for rows this process has not reported, INFO when none is left; a failed
  reconcile fails that upkeep run with code `quarantine`. Bad rows no claim or purge meets (a finished row without `finished_at`, a due time in the
  far future, an unknown status) are not quarantined or counted; they show only in `list`. A missing lane row is created
  in a short transaction of its own (a `MySQL` gap lock would deadlock two first claims), and a
  claim is retried after a deadlock. JSON over 4 MiB is refused (`TaskFieldProblem::TooLarge`);
  free text goes through `aster_forge_utils::text::FreeText`; the JSON and message columns are
  `ddl::large_text` (`mediumtext` on `MySQL`), and `TaskStore` needs a `max_allowed_packet` of
  16 MiB. `TaskStoreError`, `TaskField` and `TaskFieldProblem` report refused requests,
  rows written outside the store and database failures. The product-facing queue (task kinds,
  handlers, consumers per lane) follows in the next change; until then the product traits stay as
  they are. `aster_forge_tasks::legacy::import_tasks(manager, &LegacyTaskTable { .. })` copies a
  product's `background_tasks` rows into the table, keeping ids, tokens, attempts, state, steps
  and times, mapping `failure_can_retry` to the failed task's retry decision and the product's
  ownership columns to `subject` (`SubjectColumn`); it refuses ids another namespace holds
  (`LegacyImportError::Conflicts`), never moves the `PostgreSQL` sequence back, and leaves the
  legacy table for the product's migration to drop after it copied its own columns.

- **Products implement task kinds, not the task store (`aster_forge_tasks`, feature `store`,
  #695)** — a kind is `TaskKind` (its wire name, steps, payload and output) and `TaskHandler`
  (its lane and `MAX_ATTEMPTS`, one by default (#830); `run`, with `failure` and
  `on_finished_in` defaulted), on a value holding the product's state. `TaskQueue` (one per namespace) queues in the product's
  transaction (`enqueue_in`, `NewTask<K>`), ensures one live task per target (`ensure`),
  requests cancellation and retries in the product's transaction (`cancel_in`, `retry_in`),
  finds and lists tasks (`CursorPage<TaskEntry, IdCursor>`, newest first, the total read in the
  page's snapshot, an undecodable row in its place), purges finished tasks by the same
  `TaskFilter`, and wakes its consumers after the product's commit (`wake`, this process's
  consumers only; a missed wake costs latency up to the idle poll interval, never correctness).
  Transitions Forge commits itself (a requeue, a release) wake them through the lifecycle's
  `TaskNotify`. `TaskQueue::consumers(TaskRunConfig, impl TaskLaneSettings)` builds one
  consumer per lane on the consumer runner, reading the lane's limits and poll intervals on each
  poll, and refuses wiring mistakes. A running handler holds `TaskContext` (`ensure_active`,
  `stop_requested`, `sleep_or_stop`, `progress`, `save_state`, `rename`, `fence_in`,
  `temp_dir`) and stops on `TaskStop` (`LeaseLost`, `RenewalTimedOut`, `Unconfirmed`,
  `Shutdown`, `CancellationRequested`, `InvalidState`). An outcome and the kind's
  `on_finished_in` commit in one transaction; a hook error rolls it back, counts one attempt and
  requeues the task after the retry delay, and once the attempts are spent sets it aside
  (`quarantined_at`, `quarantined_for = 'finish'`), never running the hook again. A
  cancellation, of a queued task too, is finished by a consumer: a queued task's request is
  `Canceling`, claimable at once, and one consumer per queue finishes cancellations outside every
  lane's quota (a paused or full lane does not keep a task `Canceling`). A heartbeat renews the
  lease until the handler returns, whatever stop it was told, so no second worker runs a task
  beside a handler that has not stopped. The finishing transaction runs again after a deadlock,
  a serialization failure or a hook error the kind classifies as automatic, before anything
  counts; a panic in `on_finished_in` counts as a failed finish (code `panic`). An operator's
  retry readmits a task set aside (`TaskState::set_aside`, decided by `TaskEvent::ManualRetry`:
  the mark lifted, attempts reset). Tasks
  run at least once. `TaskMetricsRecorder` receives
  handler, transition, lease takeover and backlog measurements; `aster_forge_metrics::TaskQueueMetrics`
  (feature `tasks`) records them on the `aster.task.*` instruments.
- **Text columns in size classes, and free text without NUL (`aster_forge_db_migration`,
  `aster_forge_utils`, #713)** — `ddl::short_text(column, n)` (`varchar(n)`, free text) and
  `ddl::large_text(backend, column)` / `ddl::large_text_type(backend)` (`mediumtext` on `MySQL`,
  16,777,215 bytes; `text` elsewhere; nullable unless `.not_null()`) join `ddl::binary_key`; the
  `ddl` module documents each class's limit per backend. `testing::EntityTable::large_text(column)`
  declares a large text for the schema-equals-entity check.
  `aster_forge_utils::text::FreeText::{chars, bytes}` is the one way a store writes free text:
  NUL (which `PostgreSQL` refuses in text) becomes U+FFFD, the text is cut at a character boundary
  to its column's limit in characters or bytes, and `original_len()` reports what changed. The
  audit store's NUL and length fitting and external auth's provider snapshots go through it.
  `aster_forge_mail`: a payload over 1 MiB is refused before any statement
  (`MailOutboxField::Payload`, `MailOutboxFieldProblem::TooLong`), and `payload_json` is a large
  text. `aster_forge_config`: a value over 65,535 bytes is refused before it is written
  (`SystemConfigStoreError::ValueTooLarge`), so every backend refuses it alike; the legacy
  `system_config` import refuses one the same way (below). `aster_forge_db_migration`:
  `LegacyImport::byte_limits(&[ByteLimit { column, max_bytes, named_by }])` refuses legacy values
  longer than the Forge column stores (measured as the copy writes them, derived columns
  included; a limit naming an unmapped column is `LegacyImportError::UnmappedByteLimit`) before
  anything changes
  (`LegacyImportError::TooLong`, listing each row's `named_by` value and length as
  `OversizedValue`s), so an import never cuts a value.
- **`Sessions::count_live_in` counts the live sessions of one kind (`aster_forge_auth`, #698)** —
  `sessions.count_live_in(conn, SessionCredential::Browser)` and
  `count_live_in(conn, SessionCredential::Bearer)` return how many sessions `Sessions::live`
  (browser) or `Sessions::bearer` (bearer) would accept now: not revoked, not expired, issued at
  the account's current session version, of a live account that may sign in. Restricted sessions
  count, as `live` accepts them. A product's admin overview shows them (AsterYggdrasil's "N active
  sessions" and "N active launcher tokens"); the product can't count them itself, since the
  session entity is crate-private and only Forge knows the account's version, and its own extras
  rows outlive revoked sessions. One statement on the connection the product passes (its reader,
  or a read snapshot shared with its other counts), without a lock: a snapshot for display. The
  session side of liveness now has one copy in SQL (`live_rows`, with `ended_rows` for the
  cleanup) next to the row check, and the standings that may sign in are picked by one
  exhaustive rule from a list generated with the enum itself, so the count cannot drift from
  `live`; a test on SQLite, PostgreSQL and MySQL
  makes each clause alone keep a session out.

- **Constant constructors for bounded setting values (#686)** — built-in defaults without a
  runtime parse: `FiniteF32::constant(11.5)` (`aster_forge_utils`),
  `DisplayText::from_static("Aster")` and `PublicAssetUrl::from_static("/favicon.svg")`
  (`aster_forge_validation`), and `MailFromName::from_static`, `MailTemplateSubject::from_static`
  and `MailTemplateBody::from_static` (`aster_forge_mail`) are `const fn`s. Each takes exactly
  the values its `FromStr` stores unchanged (a text already trimmed, within its bound, with
  `\n` line breaks for a body), and in a `const` item or a `const { }` block a value that breaks
  the rule fails to compile; a text constant borrows its `&'static str` (the text types now hold
  a `Cow<'static, str>`). Products replace their `built_in(..)` helpers and the
  `#[expect(clippy::panic)]` on them with constants. `aster_forge_validation::text` holds the const
  text checks other crates use (`is_trimmed`, `is_blank`, by the rules of `str::trim` and
  `char::is_whitespace`), and `display::is_public_asset_url` is a `const fn`.
- **`ForgeMigrations::tables` lists the Forge tables of a product (`aster_forge_db_migration`)** —
  `forge.tables()` returns the tables the extended sets declare, in run order (required domains
  first, each set's tables in declaration order), without touching the database; the history
  table `aster_forge_migrations` is not in it. It checks the sets as `run_product_migrations`
  does and returns the same `ForgeMigrationsAssemblyError` when they are assembled wrong. Tools
  that copy or inspect a product database (the products' copy-between-backends CLIs) take Forge's
  tables from it instead of listing `aster_forge_*` names by hand, so a table a Forge release
  adds is included without the tool changing. The crate-private, test-only `declared_tables` it
  replaces is removed; `testing::assert_schema_equals_entities` now panics up front on sets
  assembled wrong.
- **A mail can supersede the unsent mails of its purpose to its recipient (#149)** —
  `MailOutboxCreate` has a new required field `supersede: MailSupersede { Never, Unsent }`. With
  `Unsent`, `create_in` marks the unsent rows (pending or retry) with the same template code and
  recipient as the new status `MailOutboxStatus::Superseded`, in the enqueue's transaction: their
  payload is cleared, their state version moves (a claim listed before is fenced out), they are
  never claimed and `count_active` doesn't count them. The recipient is compared normalized
  (`aster_forge_validation::email::NormalizedEmail`, so case and Unicode spellings agree):
  Forge stores the SHA-256 of the template code and the normalized address
  (`com.astercosm.forge.mail/outbox-supersede/v1`, pinned by a test) in `supersede_key`; the
  product never writes it. A mail a dispatcher already claimed is not recalled, a mail enqueued
  with `Never` is never superseded, and a retry of a create (`AlreadyPresent`) supersedes nothing.
  "Only the newest survives" is exact when the caller serializes its enqueues for a recipient, as
  the account flows do under the account lock (on MySQL, that lock must also come before the
  transaction's first plain read). A recipient that doesn't normalize is refused for
  `Unsent` with `InvalidEntry { field: RecipientAddress, problem:
  MailOutboxFieldProblem::NotAnEmailAddress }`. A supersede is logged at DEBUG with the new row's
  id and the count, never the address. Migration: add `supersede: MailSupersede::Never` to every
  `MailOutboxCreate`, or `Unsent` for a link or code mailed again (verification, password reset,
  email change, external-auth verification); match `Superseded` where statuses are matched
  exhaustively.
  `aster_forge_auth`'s account flows set `Unsent` on every mail they queue, whatever the
  product's `flow_mail` hook composes, as they set its key and recipient: a second reset or
  activation link replaces the unsent first one.
- **`MailOutboxDispatchContext::idempotency_key` (#158)** — `on_sent` and `on_failed` receive the
  key the row was created with, the same on every attempt. It is the correlation between the
  request that enqueued a mail and the mail's own audit entries: derive the key from the
  request-side audit entry (for example `password-reset:<audit entry id>`) and record it on the
  "mail sent" and "delivery failed" entries. The outbox stores no IP, user agent or actor; a mail
  that supersedes another has its own key; an imported legacy row has `legacy:<id>`.

- **`lock::KeyOrdered`: writes to several rows in primary-key order (#543)** —
  `KeyOrdered::rows(select)[.skip_locked()][.recheck(condition)]` then `.delete(txn)` or
  `.update(txn, |update| …)` reads the primary keys `select` chooses without a lock, sorts them,
  and writes one full primary key at a time in that order with the recheck condition (with
  `skip_locked`, each row is first locked with `FOR UPDATE SKIP LOCKED` and a held row is left).
  A statement by the full key takes a record lock only, so it never waits in a cycle with another
  key-ordered writer, and on `MySQL` it never scans past the rows it writes. Clippy refuses
  sea-orm's bulk writes everywhere in Forge (Forge-local `disallowed-methods` in `clippy.toml`:
  `EntityTrait::delete_many`/`update_many`, `Delete::many`, `Update::many`, sea-query's
  `Query::delete`/`update`, through any alias, glob or macro). Three kinds of write stay exempt, each
  in a named helper per store with `#[expect(clippy::disallowed_methods, reason)]`: one statement
  writing one row by its full primary key (optionally with a fence) run on its own, on the pool
  and never in a caller's transaction, so it locks that row only (`aster_forge_mail`'s claim and
  marks, `aster_forge_runtime`'s lease writes); one row by its full primary key under a lock the
  caller already holds in the documented order; a migration-time write. Every site is converted
  (the external sign-in's store last, #543 PR3). Raw SQL stays a review item.
- **`aster_forge_crypto::SecretEnvelope`, a secret envelope's format checked without a key
  (feature `secret-envelope-format`)** — a stored value can be refused when it is not an
  envelope (plaintext where a sealed value belongs) where no key is at hand, as the config
  write check of a sealed setting does (#522). `SecretEnvelope::parse` (also `FromStr` and
  `Display`) accepts exactly the v1 format `encrypt_secret` writes: three parts, a 12-byte
  nonce, a ciphertext of at least the 16-byte GCM tag, unpadded URL-safe base64; it
  authenticates nothing. It is the
  one parser of the format: `decrypt_secret` uses it, and the private `parse_envelope` is gone.
  The new feature pulls only `base64`; `secret-envelope` includes it. Errors and `Debug` never
  show the envelope.
- **`ForgeReady::missing_tables` (#530)** — which of the named tables the database has nothing
  of that name for, whatever the proof verified: one catalog query on the verified connection,
  resolving names as `verify` does, in the order asked, no query for no names. A table or a view
  is present on every backend; other objects follow each catalog (`PostgreSQL` any relation,
  `SQLite` not an index, `MySQL` not a `TEMPORARY` table). For a startup decision that depends on tables another component migrated.
- **`Database::open` refuses MySQL servers Forge does not support (breaking for older servers,
  #536)** — once connected to `MySQL` it reads `VERSION()` and whether the Aria engine exists
  (one statement per `open`) and refuses to start, closing the pool, with a non-retryable error: `DbError::ServerTooOld { found, minimum }` below 8.0.19 (an
  older server ignores `CHECK` constraints or fails the name-key fill partway),
  `DbError::ServerUnsupported { server: UnsupportedServer::MariaDb, minimum }` for `MariaDB` at
  any version (#174), known by its `-MariaDB` suffix or, under `--version=…`, by its Aria engine,
  and `DbError::ServerVersionUnreadable { minimum }` when the version has no
  `major.minor.patch`. Versions are the new `ServerVersion` (three numbers, never the server's
  text). New `DbError` variants break exhaustive matches. `PostgreSQL` is not checked until a
  minimum is written down.
- **A transaction deadline that frees its locks on the server (#230)** —
  `RetryConfig::within(deadline)` bounds a whole transaction, retries included, in
  `with_transaction_retry` and `with_effects_retry`. When the deadline passes, the runner cancels
  the statement in flight from a fresh connection outside the pool (`PostgreSQL`
  `pg_cancel_backend`, `MySQL` `KILL QUERY`), so the transaction rolls back and its locks go at
  once, even with every pool connection waiting; from the deadline on the attempt never commits,
  whatever its callback returns. Each cancel opens its own connection, so the server needs connection headroom above
  the sum of the pools' sizes; without it the cancel finds no slot (logged) and falls back to the
  drop. Dropping the future
  alone leaves the server statement running and the locks held. The runner then returns
  `DbError::PastDeadline` (never retried; `commit_in_flight` when the cut hit the `COMMIT`). The
  cancel reaches only that transaction's connection, read once after `BEGIN`. `SQLite` has no
  cancel and is dropped at the deadline. New `DatabaseErrorKind::QueryCancelled`: `PostgreSQL`
  `57014`, `MySQL` `1317` and `3024`. **Breaking:** `RetryConfig` gains the public `deadline`
  field, so struct literals add `deadline: None` or `..RetryConfig::deadlock()`.
- **Username holds and the registration window (breaking, #230)** — a registration with a taken
  address holds the name it tried, so registering the name again answers "username taken" as it
  would after a registration with a free address. `AccountStore` is built with the instance's
  `RegistrationWindow` (`accounts::RegistrationWindow`, 10 minutes to 30 days):
  `AccountStore::connect_with(&ready, window)` replaces `connect`, and `FlowStores::connect` takes
  the window too. `AccountStore::create` first claims the username in the new
  `aster_forge_auth_username_holds` (a new entry in `accounts::migrations()`: a product that
  extends the set already gets it on its next migration run), one upsert whose row lock makes a concurrent `create` of the
  name wait; a live hold answers `Created::UsernameTaken`. `Created::EmailTaken` carries a
  `TakenAddress` (`auth()` for the product's SQL), which `AccountStore::hold_in(taken)` turns into
  a hold for the window (one update; `AccountStoreError::ClaimLost` if the claimed row is gone;
  a hold counts until the upkeep deletes it, not until it expires),
  and `Created::Held` a `NewlyCreated` (`account()`, `auth()`, `locked_at()`, `into_held()`), the
  witness of a new account. The upkeep of holds is `AccountFlows::delete_unactivated` (below);
  there is no separate `delete_expired_holds`, so a hold is never freed apart from its
  registration's account. A hold names no account and holds no address. A refused `create` reads
  the taken keys with shared locks.
  - **Sign-in sees only accounts that may sign in (47, 2026-12-09):** `find_login_in`, the
    verifier's lookup, leaves out an account awaiting activation or a claim, or disabled, as it
    does an unknown name: the dummy hash runs, the failure counts toward the backoff, and the
    answer is the same, so a right password never resets the backoff for such an account.
    Products show a standing "Not activated yet? Send the activation link again" hint on the
    sign-in page.

- **Accounts that never activated are removed (#230)** — feature `flows`.
  `AccountStore::create` gives an account created awaiting activation a window end, the claim
  plus the `RegistrationWindow` (`Account::registration_expires_at`, a new nullable column
  `registration_expires_at` in the unreleased `m20261208_000001_accounts` entry),
  and holds its name until the same end, exactly as `hold_in` holds the name of a registration
  with a taken address. Every other account, imported ones included, has no window and is never
  removed this way (47, 2026-12-10). The end only makes an account eligible: the next run of
  `AccountFlows::delete_unactivated(limit)` removes it. That run is the products' one registration
  upkeep and the one way a held name is freed: it deletes the placeholders (which hold nothing),
  then reads the holds expired at its start in the order `(held_until, username)` and releases
  them one transaction each until `limit` names are freed. A release locks the hold
  (`SKIP LOCKED`, judged again under the lock), then the account with the name, if any
  (waiting for an activation, a delivery or an administrator that holds it, so its owner cannot
  delay the release; judged again); an account still awaiting activation past its window is removed
  (the product's rows through the new `AccountHooks::remove_unactivated_in`, which may keep it,
  rolling everything back; then its allowance slots, its links and the row itself, for good), an
  activated one keeps the name; then the hold is deleted. A limit, a backlog or an interruption
  cuts the order at one place, so a name registered with a free address and one registered with a
  taken address are freed in the same run. A release whose hook fails, or whose account row's
  delete the database refuses with an integrity error, is skipped with a WARN; any other error
  ends the run. Returns `Removed { holds, accounts, placeholders, kept, skipped }`. An activation
  link ends no later than its account's window, and no mail of any flow (a reset, an activation
  link, a taken-address notice) goes to an account past its window: its delivery is refused before
  it locks the account.
  **Breaking for the unreleased account flows:** `AccountHooks` gains `remove_unactivated_in`.
  Release notes for the product upgrade: accounts registered after it and not activated within
  the window are removed; imported accounts awaiting activation stay until activated, reset or
  opened by an administrator.
  - **First-run setup stays closed (#230):** `AccountStore::any_ever_in` reads the one row of the
    new `aster_forge_auth_first_account` (entry `m20261210_000002_first_account`), written in the
    transaction of the first account's `create` or import and never deleted, instead of the
    account rows, so removing the last account, one that never activated, does not offer
    first-run setup again.

- **Registration that doesn't reveal a taken address, and the activation with the password
  (#230)** — feature `flows`. Both registrations have the same shape and answer alike:
  `AccountStore::create` claims the username first; with a free address it inserts the account
  and `AccountFlows::activation_mail(&created)` names the mail; with a taken one
  (`Created::EmailTaken(TakenAddress)`) `hold_taken_address_in(taken)` holds the username for the
  registration window, so registering it again answers "username taken" either way. After
  the commit `queue_registration_mail(mail, ctx)` queues the activation mail or the owner's notice
  (its own allowance, `ADDRESS_TAKEN_NOTICE`, by address) for the worker; a lost activation mail
  leaves the account awaiting activation until "send the activation mail again" within the
  window, and a lost notice is not sent again (there is no account to send it for). Residual: one small write
  against another may differ in timing. `confirm_activation(link, password, source, ctx)`
  activates only with the account's password (D1), checked with the product's verifier and its
  backoff, and answers `Activation::{Activated(FirstFactor), ActivatedSignInAnotherWay,
  LinkNotValid, WrongPassword, Backoff}`; a wrong password is audited
  (`AccountEvent::ActivationFailed`). While password sign-in is off there is no local
  registration and no activation mail; a link mailed before still activates.
  - **Breaking for the unreleased account flows:** `AccountFlows::new` takes the
    `CredentialVerifier`; `AccountHooks::flow_mail` composes a `FlowMail` (`Link` or
    `AddressTaken`) and `flow_audit` a `FlowAudit` of an `AccountEvent` (the mailed links, the
    notice, the activation, a refusal, a wrong password), both written by Forge in the
    transaction of the event; `MailFlow` gains `AddressTaken`;
    `FlowPolicy::new` takes the notices' `Allowance`; `FlowError` is public.
  - `FoundLink::target` gives what a found link carries, to compare with the account under its
    lock.

- **`DatabaseErrorKind::IntegrityConstraint` and `is_integrity_constraint` (#230)** — every
  other integrity error, by code alone: `PostgreSQL` SQLSTATE class 23, `MySQL` SQLSTATE class 23
  (except `1052` `ER_NON_UNIQ_ERROR`, an ambiguous column) plus `3819` and `1364` (SQLSTATE
  `HY000`), and every `SQLite` `SQLITE_CONSTRAINT` (19) code. It
  covers a `SQLite` `ON DELETE RESTRICT` key, which `SQLite` reports as
  `SQLITE_CONSTRAINT_TRIGGER` (1811) rather than its foreign-key code, and a trigger that raises an
  integrity error. Unique and foreign-key violations the driver names keep their kinds;
  `DatabaseErrorKind::is_integrity_constraint` is true for all three. A trigger that raises another
  class (`PostgreSQL` `P0001`, `MySQL` `45000`) stays unclassified.

- **Account flows that mail a link, delivered by a worker (#230)** — feature `flows` of
  `aster_forge_auth`: `flows::AccountFlows::request_password_reset` and `request_activation`
  parse, queue and return without database work, the same for every address;
  `DeferredMailWorker::run` delivers each request in one transaction (the account locked first,
  the product's profile and admission through `AccountHooks`, the allowance of a new link or the
  live one again, the link, then the outbox row and the audit row), two at a time, retrying a
  deadlock three times, isolating a panic and draining on shutdown. The product composes the two
  rows in the synchronous `AccountHooks::flow_mail` and `flow_audit` (no transaction, nothing to
  wait on; `flow_audit` returns `None` when the product's audit scope declines the entry, and the
  link is mailed without one), keyed by a fresh idempotency key per delivery; Forge writes them with
  `MailOutboxStore::create_in` and `AuditLogStore::create_in` in the delivery's transaction, so a
  mail is queued only if the delivery commits. A delivery is bounded by the policy's
  `DeliveryDeadline` (`FlowPolicy::with_delivery_deadline`, 1–60 s, `DEFAULT_DELIVERY_DEADLINE`
  10 s) over the whole transaction, through `RetryConfig::within`: past it, the statement in
  flight is cancelled on the server, the delivery rolls back (the account's row free at once) and
  is dropped with one WARN naming the stage, not retried. The same deadline bounds the
  activation's transactions and each release of `delete_unactivated` (a release cut by it ends the
  run with one WARN naming the stage). `AccountFlows::new` takes the `TaskWakeup` the product's
  `MailOutboxConsumer` was built with, and a delivery notifies it once its mail committed, so the
  mail goes out at once. Audit rows are append-only and keep the audit log's retention: they stay
  after an account that never activated is removed. `FlowStores::connect` takes the account, link,
  allowance, outbox and audit stores
  from one `ForgeReady` and the process's `RuntimeId`; `FlowPolicy` holds the lifetimes, the
  allowances and `PasswordSignIn` (with it off, a reset is refused on the request path, and a
  queued one dropped), and `AccountFlows::set_policy` replaces it at run time. What can be lost (a
  full queue, a request dropped after its retries or past the deadline, a killed process) wrote
  nothing and took no allowance; the user asks again.
- **The password reset's confirmation, and the access review after it (#230, #153)** —
  `AccountFlows::preview_password_reset` (reads only: `ResetPreview::{KeepsCredentials,
  RemovesCredentials, LinkNotValid}`, for the reset page before its form) and
  `AccountFlows::confirm_password_reset(link, new_password, ctx)`, the one way a reset link sets a
  password (`PasswordReset::{Reset(ResetDone), PasswordTooLong, LinkNotValid}`). A dead link, or
  one the account no longer takes (disabled, another address, past its
  registration window, password sign-in off), is refused before any hash; the new password is
  hashed once outside the lock with the verifier's runtime; under the account's lock, within the
  `DeliveryDeadline`, the account is checked again, `PasswordSignIn` read from the policy now (a
  link mailed before it was switched off stops working, and works again once it is back on), and
  the product's profile and admission asked. Then the password is set, a due password change
  cleared, the address proven (an account awaiting activation inside its window leaves it, so the
  removal leaves it alone), the access review made due, the session version bumped, the reset
  allowance cleared and the link consumed, and every other link and code of the account deleted
  with the pending address (nothing issued before the reset works after it); an unproven account
  loses what gives access without a sign-in through the new required hook
  `AccountHooks::remove_credentials_in` (at the `Identity`
  stage; second factors stay); the "password changed" notice (`FlowMail::PasswordChanged`) and the
  audit (`AccountEvent::{PasswordReset, CredentialsRemoved, ResetRefused}`) are written with it.
  `ResetDone::first_factor` signs the user in as a password would. The account table gains
  `access_review_due` (in the unreleased `m20261208_000001_accounts` entry, `NOT NULL DEFAULT FALSE`): while it
  is set, new sessions are restricted to `Restriction::ReviewAccess` (after `MustChangePassword`),
  `Sessions::issue_bearer_in` refuses a bearer session (`BearerIssue::Restricted`), and
  `AccountFlows::finish_access_review` (#689) clears it.
  **Breaking for the unreleased account flows:** `AccountHooks` gains `remove_credentials_in`;
  `FlowMail` gains `PasswordChanged`, and `FlowMail::flow` is gone (a link's flow is
  `LinkMail::flow`).
- **External sign-in kernel (#230, #153)** — `aster_forge_auth` feature `external`:
  `external::sign_in::ExternalFlows` with `start_login`, `begin_callback` and `finish_callback`, and
  `ExternalHooks: AccountHooks` (`lock_provider_in`, called at the new `Provider` stage of the auth
  lock order with the transaction only, locks the product's provider row shared). A linked
  identity signs in under the account, provider and identity locks, with the provider fence and
  the silent proof; a new identity is judged under the provider's lock: no
  vouched address goes to the mail step, an address an account has asks its owner to sign in and
  link (never linked by address), a free one creates the account (proven or assumed, no password)
  when registration is open and creation immediate. Also `stage::Provider`, the
  `account_created_in` hook, `AccountEvent::{CreatedThroughProvider, ProvenThroughProvider}`.
  A trusted Microsoft tenant (`ProviderPolicy::trusted_tenant: Option<MicrosoftTenantId>`, only
  from `provider::microsoft::trusted_tenant`, which refuses another kind, `common`,
  `organizations`, `consumers` and a tenant the provider isn't configured with) vouches for the
  authoritative domains only in tokens it issued to its own members whose domain it verified (`ExternalAuthProfile::tenant()`, `domain_owner_verified()`: no foreign `idp`, `acct` absent or 0, `xms_edov` true; products enable the `xms_edov` optional claim), nOAuth and B2B guests.
  **Breaking for the unreleased API:** the new required hook; products drop
  `auto_link_verified_email_enabled` and rename `auto_provision_enabled` to `account_creation`;
  `ExternalAuthProfile` gains crate-private `tenant` and `domain_owner_verified` (build one with
  `ExternalAuthProfile::new`); `ExternalAuthFieldProblem::{NotSingleTenant, NotConfiguredTenant}`.
- **External mail step and link page (#230, #148)** — `ExternalFlows::request_email_verification`
  mails a link confirming an address the provider doesn't vouch for (reading no account; per
  identity and per address one a minute and three a day; the pending flow kept alive 15 minutes
  per ask, at most 60 minutes after the callback); `confirm_email_verification`, in the browser
  that started the sign-in, creates a proven account without a password when the address is free
  and registration open, and otherwise asks the owner to sign in and link (a mailbox never links).
  `describe_link`, `complete_link` (a recent session, the sign-in admission, the provider re-read
  under its lock, a "new sign-in method" notice and audit, `AlreadyLinked` on a repeat) and
  `decline_link`. A linked identity's email snapshot follows the provider (`NULL` when it reports
  none). `ExternalStores::delete_expired_flows`, `PendingLink::parse`, `FlowMail::{ExternalMailStep,
  SignInMethodAdded}`, `AccountEvent::IdentityLinked`.
  **Breaking for the unreleased API:** `FlowMail::account` is gone (use `recipient()` and each
  variant's own accessor);
  `ProviderPolicy` gains `display_name`; the pending-flow offer columns (`offer_account_id`,
  `offer_basis`, `offer_email`) are dropped from the unreleased migration entry, and
  `ExternalIdentityStore::delete_account_in` no longer touches pending flows (a development
  database that ran the old entry keeps the three columns: recreate it). Products drop
  `link_with_password`.
- **Email codes as a second factor (#230, #153)** — `AccountFlows::email_codes_in` decides,
  under the account's lock, whether email codes are a second factor of a sign-in's account: a
  new session or a continued sign-in (not a confirmation in place), an assumed or proven address,
  and the product's new `AccountHooks::email_code_factor_in`. `MfaStore::second_factor_in` takes
  the answer (`&EmailCodes`, which only `email_codes_in` makes: a product without email codes
  returns `false` from the hook): a sign-in without TOTP then
  needs a code, and `SecondFactorInput::EmailCode` passes with the live code mailed to the
  account's current address (shared `SecondFactorBudget` first, the code's own attempts, a wrong
  one committed), proving an assumed address. `AccountFlows::send_email_code_in` mails one for a
  continued sign-in within the account's and the address's allowance (`EmailCodePolicy`,
  `FlowMail::EmailCode`, superseding an unsent one); the code is bound to that pending sign-in,
  and mailing it again keeps the attempts the sign-in spent (`EmailCodeSend::SignInAgain` once
  they run out). An `EmailCodes` answer is bound to its account and sign-in: another's is
  `EmailCodeError::AnotherSignIn`.
  **Breaking for the unreleased API:** `MfaStore::second_factor_in`'s new argument,
  `FlowPolicy::new`'s `EmailCodePolicy`, the new hook, and feature `mfa` now implies `flows`.
- **Changing an account's address (#230, #153)** — `AccountFlows::request_email_change`,
  `resend_email_change`, `cancel_email_change` and `confirm_email_change`, with a
  `SessionProof`. A new address needs a recent sign-in. A free address and another account's
  answer and write alike (pending address, link, allowances); the free one gets the link
  (`MailFlow::EmailChange`), the taken one a notice to its owner (`FlowMail::AddressInUse`), never
  the secret. Confirming needs a session of the link's account; the address is then proven, the
  former address gets `FlowMail::EmailChanged`, the session version stays. An address taken
  meanwhile answers "choose another". `AdminChange::Email` changes it as an administrator
  (assumed, every session ended, links ended, the former address notified; another account's
  address is `AdminOutcome::EmailTaken`). New required hooks: `admits_new_address_in` (the
  product's address policy) and `account_recovered_in` (every reset, after Forge cleared the
  pending address and every link). `FlowPolicy::new` takes the email change's `MailPolicy`;
  `FlowMail::recipient()` is the address Forge mails.
  **Breaking for the unreleased account flows:** the new hooks, `FlowPolicy::new`'s argument,
  `LinkMail::to`.
- **Changing your own password (#230, #153)** — `AccountFlows::change_password(&Sessions,
  PasswordChangeRequest { proof, current, new, source }, lifetimes, ctx)`, the one entry, from a
  full session or one restricted to a password change. The new password must differ, the current
  one is checked by the product's verifier (its backoff, one hash), and the new one hashed by
  `hash_new_password`, all before any lock; an account with an active TOTP gives its second factor
  in the same request (#861, below). One transaction under the account's lock (the session live,
  any sign-in time) sets it and clears a due change, moves the session version (every
  other session and pending sign-in ends; the changing session is carried over to the new version
  with a new pair, returned in `PasswordChange::Changed`), ends the outstanding reset links by
  purpose, mails the "password changed" notice and audits `AccountEvent::PasswordChanged`. Second
  factors and passkeys stay.
- **Deleting an account, step 1 of the two-step deletion (#230, #153)** —
  `AccountFlows::delete_account_in(held, NameAfterDeletion::{Reserve, Release}, ctx)`, its own
  entry under `lock_for_admin`'s `AdminHeld`, decided by the new required hook
  `AccountHooks::may_delete_in` (a refusal only audited). In one transaction, in the lock order,
  it deletes everything that reaches the account (its sessions and pending sign-ins, second
  factors, allowance slots, links and codes) and runs the product's `remove_credentials_in`; the
  new required hook `account_deleted_in(txn, account)` closes the product's public access and
  inserts its purge task, so the task commits with the deletion or neither does. The row is
  marked deleted (address, standing, hash and pending address cleared, status disabled) and kept
  for the keys that point at it; the name is kept, or released to `~<id>`. The answer is
  `AccountDeletion::Deleted(DeletedAccount)`: no live account's lock is handed back.
  `AccountFlows::release_deleted_name_in` releases a kept name later, under the new
  `AccountStore::lock_deleted_for_admin` (`DeletedAdminHeld`), decided by the new required hook
  `may_release_name_in` and audited (`AdminAction::ReleaseName`). `FlowAudit::account()` returns
  `AuditedAccount::{Live, Deleted}`. The product's purge task works in batches under
  `lock_deleted` and deletes its profile row last. A test classifies every table of every crate's
  schema snapshots by what a deletion does with it.
  **Breaking for the unreleased account flows:** `AccountHooks` gains `may_delete_in`,
  `may_release_name_in` and `account_deleted_in`; `FlowAudit::account` returns `AuditedAccount`.
- **`ExternalIdentityStore::delete_account_in` also deletes the account's pending link offers
  (#230)** — the pending sign-ins that offer to link to the deleted account (its id and the
  address they show), key by key, skipping a row another sign-in holds.
- **Administration of an account (#230, #153)** — `AccountFlows::administer_in(held, &changes,
  ctx)`, under the `AdminHeld` that `AccountStore::lock_for_admin` gives, in the product's
  transaction: the one way an administrator changes an account, a batch all or nothing (a
  product's multi-field update is one call; 47, 2026-12-10). A batch naming one kind of change
  twice, or disabling together with a temporary password, is refused up front
  (`FlowError::ConflictingChanges`). The new required hook
  `AccountHooks::may_administer_in(txn, actor, target, &change)` decides each change under the
  locks; one `false` refuses the batch (each refused change audited,
  `AccountEvent::AdministrationRefused`, nothing else written). Every check runs before any write,
  in a fixed order, and the writes follow in that order with one session-version bump. Changes
  (`AdminChange`):
  - `RequirePasswordChange` signs the account out everywhere; new sessions are restricted to the
    change and bearer sessions refused;
  - `TemporaryPassword(&NewPasswordHash, OtherWaysIn::{Keep, Remove})` sets it with a change due,
    ends the sessions and the outstanding reset links, mails the "password changed" notice, and
    with `Remove` runs `remove_credentials_in`; a
    disabled account is refused. The hash comes from the new public
    `CredentialVerifier::hash_new_password`, within the sign-in's password limit: the one way to
    set an account's password (the reset uses it too);
  - `Status` ends the sessions, disabling also the reset links;
  - `EndSessions`;
  - `Activate` (awaiting activation → assumed, out of its window: an administrator can waive
    the proof of the address, not supply it);
  - `RemoveSecondFactor` (through the new `SecondFactors` slot: `Mfa(MfaStore)` or
    `None(NoSecondFactors)`), which ends the sessions and mails a notice
    (`FlowMail::SecondFactorRemoved`);
  - `Rename`, which claims the name as a registration does and reads other accounts' names with
    a locking read (a held, live or deleted account's name is taken; an account awaiting
    activation is not renamed unless activated in the same batch).
  Returns `Administered` (the lock at the last stage, the batch's `AdminOutcome`, the changes
  written, whether a notice was mailed). Each change is audited as
  `AccountEvent::Administered(AdminAction)` with `FlowAudit::actor`.
  **Breaking for the unreleased account flows:** `AccountHooks` gains `may_administer_in`;
  `FlowStores::connect` takes `SecondFactors`.
- **`aster_forge_test::suite::TestContainerSuite::disposable_container` (#467)** — a container for
  one test alone, for a test that changes a server-wide setting: a unique name per call, never
  reused, with the checkout and suite labels of `reusable_container`, so the reaper removes one a
  crashed test left behind.

- **`str_enum!` derives `Serialize`, each variant renamed to its value (breaking, #524)** — a
  closed string enum that is also an API type and a database column writes each value once.
  `str_enum!` now derives `Serialize` with `#[serde(rename = "<value>")]` per variant, so
  utoipa's `ToSchema` derive, written by the caller inside the macro
  (`#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]`), lists exactly the declared
  values. `Deserialize` stays a string through `FromStr` (`StrEnumError`, never the input).
  Serialized output is unchanged. Breaking: consumers need serde's `derive` feature, and a
  caller `#[serde(..)]` on the type or a variant (also in `cfg_attr`) no longer compiles. A value
  is a string literal (raw strings included); a macro wrapping `str_enum!` forwards values as
  tokens, since utoipa does not see a forwarded `literal` fragment. A column is sea-orm's own
  `DeriveValueType` with `value_type = "String"` written inside the macro: it stores exactly the
  values the `DeriveActiveEnum` form did, and has no `ActiveEnum`, so `Expr::value(kind)`
  replaces `kind.to_value()`. `wire_enum!` is unchanged.
- **`aster_forge_macros::str_enum!` for closed sets of string values (#519)** — the same
  declaration as `wire_enum!` (`Variant => "value"`), for a setting, a stored column or a CLI
  argument, where an unknown string must be refused rather than kept. It generates `Debug`,
  `Clone`, `Copy`, `PartialEq`, `Eq`, `Hash`, `as_str`, `Display`, `ALL` (declaration order),
  `FromStr` (exact, case-sensitive; anything else is a `StrEnumError` naming the type and listing
  the allowed values, never the input) and Serde (`Serialize` derived since #524, see above). Duplicate values, an empty value and an empty set do not compile. A
  runtime setting adds one `impl aster_forge_config::SettingValue` line with
  `ConfigValueType::StringEnum`; a setting that still accepts the legacy single-item array keeps a
  wrapper over `parse_single_string_enum_selection` until #399.
- **Existing MySQL string columns made byte-exact (#468)** — `aster_forge_db_migration::
  ByteExactColumns`: `prepare` checks the names, the tables and columns on every backend, and on
  `MySQL` the catalog (skipping columns already `utf8mb4_0900_bin`; refusing with
  `ByteExactColumnsError::Unsupported` and a `ByteExactProblem` a column that is not a `utf8mb4`
  string, is in a foreign key, or shares a `FULLTEXT` index with an unlisted column); `apply`
  runs one `ALTER TABLE` per table that keeps every other attribute (from `SHOW CREATE TABLE`).
  `test_support::assert_byte_exact_keys` fails a product schema test on `MySQL` while a unique or
  primary key string column is not byte-exact and not explicitly allowed.

- **Case- and form-insensitive name keys (#474)** — `aster_forge_validation::name_key` (feature
  `name-key`): `FoldedName::new(name)` folds a name (NFD, Unicode full case folding, dotless `ı`
  to `i` as Windows compares, NFC: Unicode's canonical caseless match) and gives its 16-byte
  `NameKey` (SHA-256 of a versioned tag and the folded name, through `aster_forge_crypto`, cut to
  16 bytes); `FoldedName::matches` confirms a row found by key. `NameKey` carries the sea-orm
  value traits (column type `Binary(16)`) and serde (32 lowercase hex characters), so an entity
  field is `name_key: NameKey`; `Debug` prints neither names nor keys. The folding is pinned:
  `icu_normalizer`, `icu_casemap` and their data crates at exactly 2.4.0 (Unicode 18.0.0), with
  fixed vectors.
  `aster_forge_db_migration` gains `ddl::name_key` (the 16-byte column) and, with feature
  `name-key`, `NameKeyColumns`: `check` refuses before any schema change and lists every group of
  rows sharing a key within its scope, `fill` writes the keys in one locked transaction; both read
  in pages and keep about `32 + 8 × scope` bytes per row.
  New same-layer edges `validation → crypto` and `db_migration → validation` (RFC 0001).

- **Accounts in a Forge-owned table: `aster_forge_auth::accounts` (#230)** — feature `accounts`
  (implies `store`, `credentials` and `jwt`), its own domain `ACCOUNTS_DOMAIN`
  (`com.astercosm.forge.auth.accounts`), apart from `com.astercosm.forge.auth`: a product that
  uses accounts gets no verification tables, and one that uses verification gets no account table.
  - `AccountStore` (`ForgeStore`, `connect`): `lock(auth, id)` (`Held` or `NotFound`),
    `lock_first_factor(auth, &FirstFactor)` (`Pending` or `Refused`: the account may not sign in,
    or its session version moved since the factor passed), `lock_session(auth, &proof, Recency)`
    (`Held` or `SignInAgain`, judged under the lock; the proof is any `SessionKind`; `Recent` is a
    sign-in at most `RECENT_SIGN_IN`, 10 minutes, from the clock read after the lock), and
    `create(auth, NewAccount)` (`Held`, `UsernameTaken` or `EmailTaken`; it inserts without
    reading first, tries once more with new generated keys when neither the name nor the address
    was taken, and is one per transaction: a refusal consumes the witness). Each takes an `AuthTxn<'_, Open, NoAccount>`, makes
    its lock the first statement, and returns `Held`: the lock-order witness together with the
    row it locked and the clock read after the lock.
  - Writes: `bump_session_version(&mut held)` (a `Held` or an `AdminHeld`) at any later stage ("sign out everywhere"; an
    exhausted version is `SessionVersionExhausted`), and `rehash(&LoginAccount, &PasswordHash)`,
    one statement that replaces the hash only while it is the one the login read.
  - Reads: `find_in`, `find_public_in` (a token's `sub`), `find_login_in` (the
    `CredentialVerifier` lookup, returning `LoginAccount`) and `any_ever_in`.
  - Proofs: `FirstFactor` (`password`, `passkey(&account, PasskeyVerification)`,
    `from_mfa_flow`) starts a sign-in and nothing else; `SessionProof` (an unrestricted access token of the account at its current version),
    `PasswordChangeProof` (also `MustChangePassword`) and `AccessReviewProof` (also the new
    `Restriction::ReviewAccess`) take the session's sign-in time, not the token's `iat`, refuse an
    account that may no longer sign in, and are the sealed `SessionKind`s `lock_session` takes.
  - The second factor is the kernel's: `lock_first_factor` gives a `PendingSignIn`, which signs
    nobody in (`must_use`, not `Clone`; no transaction before the `Flow` stage, where the product
    locks its own flow row). Only the second-factor step under the same account lock turns it
    into a `SignedIn`: `MfaStore::second_factor_in(pending, SecondFactorInput, &budget)`
    (`SignInDecision`: `Completed`, `SecondFactorNeeded`, `Rejected`, `Limited`), or
    `NoSecondFactors::sign_in` in a product without second factors (`NoSecondFactors::connect`
    asks the database catalog and refuses when Forge's second-factor tables exist, whatever set
    the component verified; it decides at startup, so turning on second factors means restarting
    every component). An account with TOTP needs a code
    or a recovery code after a password or a passkey with presence only; a passkey asserted with
    user verification (`PasskeyVerification::UserVerified`) counts as both factors, on the
    product's word: Forge does not verify WebAuthn assertions (#529). A first factor recorded for
    a second-factor step (`from_mfa_flow`) signs in only with a second factor passed; that the
    first factor passed is the product's word too, until Forge issues the recorded first factor
    itself. The
    guarantee covers TOTP and recovery codes; an instance's email-code requirement stays the
    product's until Forge has email codes.
  - Types: `Account`, `AccountStatus`, `EmailStanding` (`AwaitingActivation`,
    `Unchecked`, `Assumed`, `Proven { at }`), `NewStanding` (only `AwaitingActivation` and
    `Assumed`), `AccountStoreError` (`CorruptRow`, `SessionVersionExhausted`,
    `GeneratedKeyTaken`, `Clock`, `AfterInsert`, `Database`; `is_retryable()`, true for
    `GeneratedKeyTaken`).
  - Accounts are never removed: `deleted_at` marks a deleted one, which no lookup, lock or write
    sees; only `any_ever_in` counts it (it reads a record of the first account, not the rows). Its username stays taken and its address is free. Deleting,
    lists and counts follow in later #230 changes.
  - "Confirm it's you" in place: `reverify(auth, &SessionProof)` is `ReverifyLock::Pending` when,
    under the account's lock, the session is live; else `SignInAgain`. The second-factor step
    completes it with a `ReverifyInput` (`PendingSignIn<'t, S, P>` with the sealed `SignInPurpose`:
    `NewSession` takes a `SecondFactorInput` and completes into `SignedIn`, `InPlace` takes a
    `ReverifyInput` and completes into `Reverified`; `SecondFactorInput` moves to `accounts`). The
    live session counts as one factor: an account with TOTP confirms with a code alone (one
    attempt of the budget first) or a passkey with user verification, never with a password alone
    (`SecondFactorNeeded`) or a recovery code; one without confirms with a password or a passkey,
    never with a code. `Reverified` (not
    `Clone`, `must_use`) gives the lock, the session (the token's `sid`, which `SessionProof` now
    keeps; the proofs are `Clone`, no longer `Copy`) and its new sign-in time, the clock read under
    the lock, for the product's update of exactly that one live session row in the same
    transaction. The session version does not move: nobody is signed out.
  - Administration: `lock_for_admin(auth, &Actor, target, Recency)` locks the acting account and
    the target in ascending id order (once when they are the same) and judges the actor's session
    under its lock first, recency on the clock read after both locks (`Actor::Offline` has no
    sign-in): `AdminLock::{Held(AdminHeld), SignInAgain, NotFound}`, `Actor::{Session(&SessionProof),
    Offline}`. `AdminHeld<'t, S>` moves through the stages like `Held` and gives the target, the
    actor's id and the witness, which names the target. `bump_session_version` takes either
    (`HoldsAccount`, sealed), so an administrator ends another account's sessions through it.
  - Purge: `lock_deleted(auth, id)` locks a deleted account only (`DeletedLock::{Held(DeletedHeld),
    NotDeleted}`); `DeletedHeld` (only the store makes one) gives the `DeletedAccount`: id, public
    id, the kept username, creation and deletion times.
  - Lists (keyset paging only): `page_in(conn, AccountPageQuery { filter, scope, order, limit,
    cursor })` returns `AccountPage { items, unreadable, next_cursor }` in an `AccountOrder` of
    `AccountSortKey::{Id, Username, Email, Status, CreatedAt}` with the id breaking ties; a cursor
    of another order is `CursorOrderMismatch`. A page counts nothing: `count_in(conn, &filter,
    scope)` is the one count, read in the same `with_read_snapshot` as the page when both are
    shown. `AccountScope::ids(select, column)` narrows a page or a count to the product's own set
    of ids from its own entity (`id IN (subquery)`, nothing else; no `LIMIT`, which MySQL refuses
    there); `AccountFilter::restrict(column)` gives the product's own query `column IN (live
    accounts the filter keeps)`. `AccountFilter { status, standing: StandingKind, search:
    AccountSearch }`; a search term is folded like a stored address. `find_many_in` (id order,
    split by the bind limit) returns `AccountsRead { items, unreadable }`. Deleted accounts:
    `page_deleted_in` (deleted accounts for an administrator's view, such as releasing a reserved
    username; newest deletion first, `DeletedPage { items, unreadable, total,
    next_cursor }`) and `labels_in` (names for history, live or deleted, `AccountsRead`).
  - A row the store never writes (an unknown status or standing, a broken public id) is set aside
    from every list as `UnreadableAccount { account, column }` and logged with its id and column,
    never its value; the rest of the list shows and paging goes on past it: a cursor holds the last
    row's sort value as stored (`AccountSortValue::Status(String)`, `Email(Option<String>)`, a row
    without an address sorting last ascending), so even a page of only such rows has a position.
    Single reads and locks still refuse it (`CorruptRow`).
  - Import (`accounts::import`, with `migrations`): `AccountImport::new(users, policy)` with
    `.public_id(PublicIdSource::{Generate, Column(name)})`, `.linked_identities(table, column)` and
    `.listed_credentials(label, table, column)` copies a product's legacy users table into the
    account table, ids kept: names and addresses parsed and stored canonical, the standing from
    `email_verified_at` and the linked identities (`Assumed`; `Unchecked` without a password hash;
    `AwaitingActivation`), `pending_email` cleared, empty hashes `NULL`. While the legacy table
    has `password_hash` every `run` empties the account table and copies it again
    (`AccountImportOutcome::{Copied { accounts, next_id }, AlreadyMoved}`). Everything is judged
    first: `AccountImportError::Referenced { tables }` once another table references accounts
    (the account import is the first recorded migration of the adoption, each later import and
    the reshape its own), and `AccountImportError::Refused(ImportReport)` lists every refused value
    (`ImportRefusal { account, field, stored, problem, proposed: Option<AccountFix> }`) and
    nothing changes. `check(manager)` returns the report, with every account without a confirmed
    address (`UnverifiedAccount`); `fix(manager, clock, account, AccountFix::{Username, Email,
    Status, NewPublicId, ResetSessionVersion})` changes one legacy row in one transaction (row
    locked, judged as the import would, `updated_at` set). New
    accounts continue after the legacy table's id high-water mark (sequence, `AUTO_INCREMENT`,
    `sqlite_sequence`), so a deleted user's id never names a new account. `Display` and `Debug` of
    the report types never print an address. `reshape(manager)`, its own recorded migration after
    the import, turns the legacy table into the product's profile table
    `aster_forge_auth::ACCOUNT_PROFILES_TABLE` (`account_profiles`): the moved columns dropped and
    `id` made a key to the account table (one statement), `id`'s own counter removed, renamed;
    each step judged from the catalog, so a rerun continues after a crash on `MySQL`
    (`ReshapeOutcome::{Reshaped, AlreadyReshaped}`). Refused before any change:
    `ProfilesTableExists`, `MissingAccounts`, `SequenceInUse` (`PostgreSQL`), `ForeignKeysOn`,
    `TriggersOnUsers` (`SQLite`) and `ReshapeUnsupported { table, what }` (what the reshape cannot
    carry: on `SQLite` `CHECK`, collations, `ON CONFLICT`, deferrable or several-column keys,
    generated columns, `WITHOUT ROWID` and `STRICT` tables, views and other tables' triggers naming
    the table; on `MySQL` a foreign key from a moved column, or an index over a moved column that a
    kept column's foreign key needs). Indexes holding a moved column go on every backend (`MySQL`
    included, which would narrow them); unique constraints on kept columns stay.
  - `ACCOUNTS_DOMAIN` and `ACCOUNTS_TABLE` (the parent of every key to an account) are at the crate
    root with feature `store`, for domains whose tables reference accounts.
- **`aster_forge_validation::email::fold_like_email` (#230)** — the folding `NormalizedEmail::parse`
  applies to an address (composed, ASCII letters lowercased, other letters as they are), for text
  that is compared with stored addresses but is not an address, such as a search term.
- **Legacy imports refuse rows whose parent is missing (#230)** —
  `aster_forge_db_migration::legacy::LegacyImport::parents(&[ParentKey { column, table,
  parent_column }])` refuses, before anything changes, legacy rows whose parent row is not there
  yet, listing every missing parent id (`LegacyImportError::MissingParents { legacy_table, column,
  parent_table, ids }`). `aster_forge_auth::external::store::legacy::identities()` declares its
  account key, so identities imported before their accounts are named instead of failing at the
  first insert (`PostgreSQL`, `MySQL`) or at the end of the run (`SQLite`). `legacy::insert_keeping_ids(db,
  statement)` runs an `INSERT` that copies ids, keeping ids of `0` on `MySQL`, for other imports.
- **Migration sets can require another domain (#230, RFC 0001 amendment)** —
  `ForgeMigrationSet::requires(domain)` runs that domain's entries first and allows foreign keys
  to its tables. A required domain that is not extended
  (`ForgeMigrationsAssemblyError::MissingRequiredDomain`) and a cycle (`RequirementCycle`) are
  refused before any database access. `CreateForgeTable::foreign_keys` declares
  `ForgeForeignKey`s, always `ON DELETE RESTRICT`. Sets without requirements run in the same order as before, and no set has
  one yet. In `test_support`, `EntityTable::foreign_key` declares a key, and
  `assert_schema_snapshot` takes the required sets of other crates (breaking: pass
  `ForgeMigrations::new()` for none).
- **`aster_forge_crypto::Sha256Hasher` and `HmacSha256Key`; HMAC-SHA-1 (#440)** — the hashing
  and MAC primitives the other Forge crates used to write themselves:
  - `Sha256Hasher` (feature `sha256`): incremental SHA-256 with `update(bytes)`,
    `update_framed(bytes)` (a field as its `u64` big-endian length, then its bytes, so fields of a
    canonical encoding cannot run into each other), `finalize() -> [u8; 32]` and
    `finalize_hex()`. `Debug` shows no state.
  - `HmacSha256Key` (feature `hmac`): a key for keyed stored hashes, from
    `HmacSha256Key::derive(&master_key, label)` (HKDF-SHA256 subkey, also feature `master-key`)
    or `HmacSha256Key::new(secret)` (`MIN_BYTES` 32 to `MAX_BYTES` 64 bytes, else `None`).
    `mac_hex(&[part, ...])` is HMAC-SHA-256 over the concatenated parts as lowercase hex and
    cannot fail. Held zero-padded to the block in one shared allocation, zeroed on drop, `Debug`
    hidden.
  - `HmacAlgorithm::Sha1` (feature `hmac`, which now also brings `sha1`): 20-byte tags through
    `hmac_sign` and `hmac_verify`, for TOTP and HOTP only.

- **Compile-time checked lease constant in `aster_forge_tasks` (#435)** — `LeaseTtl::secs::<N>()`
  is a `const fn` for a constant lease: `const LEASE: LeaseTtl = LeaseTtl::secs::<300>();`, and
  `LeaseTtl::secs::<0>()` does not compile (a `const` assertion). A product no longer writes
  `NonZeroU32::new(300).unwrap()`, which products that deny `clippy::unwrap_used` and
  `clippy::expect_used` cannot, nor a `match` with a fallback that would turn a mistyped 0 into a
  one-second lease. `LeaseTtl::from_secs(NonZeroU32)` stays for a lease known only at run time
  (a deserialized setting). Forge's own examples, tests and docs use `secs::<N>()`.

- **Statement counter for tests (#449)** — `aster_forge_db::testing::statement_log::StatementLog` (feature
  `test-support`) is a metrics recorder that keeps the kind and outcome of every statement its
  handles run, so a test can assert what a store call sends. It counts statements, not round
  trips: `BEGIN`/`COMMIT`, unprepared SQL without a recorder and the pool's ping are not in it.

- **`aster_forge_crypto::constant_time_eq` (#427)** — `constant_time_eq(left: &[u8], right: &[u8])
  -> bool`, built on `subtle`, in every build (`subtle` is no longer optional behind
  `master-key`). It is the one comparison for secrets and stored secret hashes; lengths are
  public and compare unequal at once. Forge's private copies are gone: the TOTP code match and
  the verification token and code hashes in `aster_forge_auth`, `MasterKey`'s `PartialEq`, the
  CSRF token and the metrics Basic username in `aster_forge_middleware` (which drops its own
  `subtle` dependency).
  - **Migration (products):** AsterYggdrasil's external-auth `proof_matches` drops its direct
    `subtle` dependency (`TODO(AF #427)`) for `TokenHash`'s comparison (see Changed).

- **A wake observer for `TaskWakeup` in tests (#429)** — `aster_forge_tasks` feature
  `test-support`: `TaskWakeup::observe()` returns a `WakeObserver` whose `take()` reports whether
  the wakeup was notified since the observer was made or last reported, coalesced as a runner
  sees it, so a product test can assert the `ensure_active_task` wake contract (woken for
  `Enqueued` and `AlreadyActive` only). `subscribe` stays crate-private. Forge's
  `tests/ensure_wakeup.rs` asserts the contract with it for every latest state, every dedupe-key
  holder and the failure paths.

- **`aster_forge_config::DerivedConfig` (#449)** — a value computed from a `SyncRuntimeConfig` and
  kept until that configuration changes. `DerivedConfig::new(&loaded, build)` binds the cache of a
  startup load (`SyncRuntimeConfig::load_at_startup`, #478) and the function, and builds once;
  `build` is a plain function, `fn(&SyncConfigSnapshot<T>) -> Result<D, ConfigReadError>`, so the
  value depends only on the configuration, and a stored value that does not parse refuses startup.
  `get() -> Arc<D>` compares revisions with the configuration, so it needs no notification and is
  never older than the in-process values; a refused value keeps the last good one (see the #478
  entry). Readers that meet a change together wait for one build.

- **Declared `config.toml` migrations in `aster_forge_config` (#415, #419, #430)** — feature
  `config-migrations`, module `config_migrations`. A product declares, in order and as
  `'static` data (a `const` list), the keys it renamed (`ConfigMigration::Rename`, refused when
  both names are set), removed (`ConfigMigration::Remove`, with a reason) or reshaped
  (`ConfigMigration::Transform`, a `SectionTransform` running a product function over one table,
  which may refuse a value with a `TransformRefusal`), and
  `migrate_config(path, &ConfigMigrations { env_prefix, migrations }, env_sets_key, clock, notes)`
  applies the ones that match at startup, before the configuration is loaded and before
  `ensure_generated_secrets`. It saves the previous file as `<file>.bak-<timestamp>`, rewrites it
  through the same write path as generated secrets (comments kept, lock, atomic and durable
  replace, links and read-only files refused), and refuses an environment variable that sets an
  old key. It logs nothing, since it runs before logging is set up from the configuration: each
  applied migration (by key path, never a value) and the backup are INFO notes, and a failed
  directory sync before use a WARN note, in the caller's `aster_forge_logging::StartupNotes`
  (#495). `env_sets_key` is asked about key
  paths (`["auth", "mfa_secret_key"]`) and answers as the product reads its environment: pass
  `|key| keys.sets(key)` with `keys` an `environment::EnvironmentKeys` (see Changed).
  `migrate_config_read_only(path, plan, env_sets_key, notes) -> Result<Option<String>, _>`
  reads the file and applies the same migrations to its content in memory (each an INFO note), without writing,
  locking or backing up, for a load that must not change the file (a read-only CLI check); a
  missing file is `None`, for the product to decide. The refusals
  (`ConfigMigrationError`) are typed: `Conflict { from, to }`, `Refused { key, replacement,
  reason }` and `Environment { key, name, fix }` name keys as `ConfigKeyPath` (`table()`,
  `key()`, dotted `Display`), `fix` is an `EnvironmentFix` (`Renamed { to, name }`,
  `Removed { reason }`, `Replaced { replacement }`) with `name` the canonical variable
  (`ASTER__AUTH__MASTER_KEY`), `Declaration { index, problem }` carries a `DeclarationProblem`,
  and an empty prefix is `EmptyEnvironmentPrefix`. `config_migrations::LEGACY_LOGGING_OUTPUTS`
  declares the `[logging]` keys `format`, `file`, `enable_rotation` and `max_backups` of
  AsterDrive and AsterYggdrasil before `aster_forge_logging`, replaced by one
  `[[logging.outputs]]` entry.
- **Verification token and cooldown reads for product tests (#400)** — `aster_forge_auth`'s new
  `test-support` feature (implies `verification`; it enables `aster_forge_db/test-support`, so a
  release-profile build with it fails). `VerificationTokenStore::list(purpose)` returns every
  stored token of a purpose as a `VerificationTokenSnapshot`: subject, kind, `issued_at`,
  `expires_at`, `consumed_at`, `attempts_left` and `live` at the store's clock reading, by the
  rule `find_link` and `find_pending` apply. A test counts the live ones after a supersede or
  reads one subject's times. `CooldownStore::find(purpose, CooldownSubject)` returns when that
  stored cooldown ends (`available_at`): `None` when none is stored, including the placeholder
  a refused multi-subject start leaves for a subject that never started. Reads only: a test expires a token by
  advancing the injected clock.
- **Migration stepper for products' upgrade tests (#398)** — `aster_forge_db_migration`'s
  `test-support` adds `test_support::run_product_migrations_until::<M>(db, forge, options,
  stop)`. It is `run_product_migrations` itself: the same lock, the Forge entries first and in
  full, the history check under the lock and the schema check after it. Only the product
  migrator stops, before or through a named migration (`ProductMigrationStop::{Before,
  Through}`), so an upgrade test writes rows in the old shape and then finishes with
  `run_product_migrations`. A name that is not a product migration is
  `MigrateUntilError::UnknownProductMigration` (before any database access). A name that is no
  longer pending is `AlreadyApplied`. It replaces products' `MigratorTrait::up(Some(n))` calls,
  which the clippy contract disallows. There is no rollback API. The crate's `test-support` now
  enables `aster_forge_db/test-support`, so a release-profile build with it fails.
- **`aster_forge_config`: reads inside the product's transaction (#377)** —
  `SystemConfigStore::find_in(txn, key)` and `list_all_in(txn)` take any
  `InTransaction`, like the other `_in` methods, and share one query each with
  `find` and `list_all`. They see the transaction's own uncommitted writes and
  take no lock (decide and write with `lock_key_in`). Use them inside a
  transaction: a pool read (`find`, `list_all`) there does not see its writes, and
  on SQLite, whose writer pool is one connection, it waits for the connection the
  transaction holds until the pool's acquire timeout fails it. Products that read before their
  transaction to avoid that (AsterDrive's CLI `config set` and `config import`)
  should read inside it.
- **Test support for products' mail, config, scheduled-task and lease tests (#377)** — a
  test-only `test-support` feature on `aster_forge_mail`, `aster_forge_config`,
  `aster_forge_tasks` and `aster_forge_runtime` (enable it in `[dev-dependencies]` only; `database-container-tests`
  implies it; it enables `aster_forge_db/test-support`, so a release-profile build with it
  fails):
  - `MailOutboxStore::find(id)` returns a row in whatever state dispatch left it
    (status, attempts, `last_error`, payload cleared or kept), and
    `find_latest(&[MailTemplateCode])` the most recently queued row among those
    codes, whatever its status (`None` for none, or an empty slice); both return
    `MailOutboxEntry`, so products stop reading the table with SQL.
  - `SmtpFailure::refused(reply_code)` builds the refusal a product's test
    `MailSender` returns, classified by the same rule as a server's (5yz
    `Permanent` except 530/534/535/538 `Authentication`, 4yz `Transient`), so
    `is_permanent()`, `Display` and the outbox's retry or failure match a real
    refusal with that code (they compare equal); `None` for a code that is not a
    refusal. A product test builds a permanent failure with it (it cannot build
    an `InvalidAddress`, whose source only Forge constructs).
  - `ScheduledTaskDbStore::find(&ScheduledTaskKey)` (`aster_forge_tasks`) returns a
    `ScheduledTaskSnapshot`: display name, next run, the claim the row holds (equal to the
    `ScheduledTaskClaim` the claim returned, its expiry moved on by renewals), and the last
    claim and finish times, so a test sees whether a runtime ran the task.
  - `RuntimeLeaseDbStore::find(lease_id)` (`aster_forge_runtime`) returns a
    `RuntimeLeaseSnapshot`: the stored owner, generation and expiry (expired or released
    included, unlike `current_holder`; `is_released()` reads the release marker),
    `last_renewed_at`, `created_at` (kept by a takeover) and `updated_at`.
  - `SystemConfigStore::delete_any(key)` deletes any row, a system row included,
    to simulate a row lost outside the product (`delete_custom_in` keeps
    refusing system rows); `KeyNotFound` when no row has the key.
- **Streaming, formula-safe audit CSV export (breaking, #143)** —
  `aster_forge_audit::AuditLogStore::export_csv(filter, order, layout, product)`
  (feature `store`) exports the audit log as CSV in chunks of at most
  `AUDIT_CSV_BATCH_SIZE` (500) rows: `AuditCsvExport::next_chunk` returns the
  header, then one chunk per keyset page, then `None`, holding one page at a
  time and no transaction between pages. `total()` is read with the page bound
  (the largest matching id) in one read snapshot: a preflight count products
  check their row limit against before sending anything. The rows written
  (`rows_written()`) can differ from it: a row whose id was allocated before the
  snapshot but committed after it is exported only when it sorts after the rows
  already exported, and a row deleted during the export is skipped. A
  `next_chunk` cancelled before it returns moves nothing, so the next call
  reads the same page again.
  - **Rows.** The filters are `AuditLogFilter`, shared with the cursor listing;
    the order is `AuditLogOrder { key: AuditLogSortKey, direction }` over `Id`,
    `CreatedAt`, `UserId`, `Action`, `EntityType`, `EntityName` and `IpAddress`,
    always followed by `id` (nullable keys `NULL` last); the default is the
    listing's `CreatedAt` descending.
  - **Columns.** `AuditCsvLayout` lists the columns with the product's labels:
    Forge-owned `AuditLogColumn`s (stable value formats; `CreatedAt` is RFC 3339
    UTC with milliseconds) and product columns from an
    `AuditCsvProductColumns` implementation (one `load_batch` per page, then
    `cell`), in any order; `NoProductColumns` exports Forge columns only. The
    idempotency key, the request digest and the details payload are never Forge
    columns: a product that exports details supplies and redacts that column.
  - **Errors.** `AuditCsvExportError<E>`: `NoColumns`, `Store`, `Product(E)`.
  - **Breaking:** `AuditLogQuery`'s six filter fields move into its new `filter:
    AuditLogFilter` field: `AuditLogQuery { action: Some(a), ..q }` becomes
    `AuditLogQuery { filter: AuditLogFilter { action: Some(a),
    ..AuditLogFilter::default() }, ..q }`.
- **Audit listing in any order, and a created-at range scan (breaking)** —
  `aster_forge_audit::AuditLogStore::find_with_filters_cursor` pages in any
  `AuditLogOrder` (the seven sort keys of the CSV export, either direction,
  nullable keys `NULL` last, ties broken by `id`), still keyset-paged with the
  limit clamped to `1..=200` and the total read in the page's snapshot. The
  listing, the range scan and `export_csv` page through one keyset query.
  - **Breaking:** `AuditLogQuery` gains `order: AuditLogOrder` (the default is
    the former newest-first order) and its `cursor` becomes
    `Option<&AuditLogCursor>`; the method returns `AuditLogPage { items,
    total, next_cursor }` (`has_more()`) instead of
    `aster_forge_api::CursorSlice`, and fails with `AuditLogQueryError`
    (`CursorOrderMismatch { cursor, query }`, `Database(DbError)`) instead of
    `AuditLogStoreError`.
  - `AuditLogCursor { direction, value: AuditLogSortValue, id }` is a position
    in one order (`order()`): the store returns the next page's, a product
    encodes its fields for the client and rebuilds it from them; a cursor sent
    with another order is refused before the database is read.
  - `find_created_between(start, end, after, limit)` returns the entries
    created in `[start, end)` oldest first by `(created_at, id)`, after the
    last entry of the previous page, at most `limit` (clamped to `1..=1000`);
    an empty page ends the scan. It counts nothing and opens no snapshot, for
    aggregating a time range in bounded memory.
  - Migration: `AuditLogQuery { filter, limit, cursor: Some((created_at, id)) }`
    becomes `AuditLogQuery { filter, order: AuditLogOrder::default(), limit,
    cursor: Some(&AuditLogCursor { direction: SortOrder::Desc, value:
    AuditLogSortValue::CreatedAt(created_at), id }) }`; read `page.has_more()`
    and `page.next_cursor`.
- **Formula-safe CSV records (#143)** — `aster_forge_utils::csv::write_record`
  appends one RFC 4180 record (CRLF-terminated) of `CsvCell`s (`Empty`,
  `Text`, `Integer`). Every text cell is neutralized against spreadsheet
  formulas as OWASP's CSV injection guidance lists: a leading `=`, `+`, `-`,
  `@`, tab, CR, LF or full-width `＝＋－＠`, also after leading whitespace, gets
  a `'` prefix; integers are not. Fields containing `,`, `"`, CR or LF are
  quoted with `"` doubled; a record of one empty field is `""`. The guarantee
  is for readers that parse the file as comma-separated RFC 4180.
  `ByteOrderMark { Omit, Utf8 }` and `UTF8_BOM` let an exporter choose the
  file's first bytes. Compared with AsterDrive's current exports, the
  deliberate differences are the CRLF terminator and the LF, full-width and
  after-whitespace prefixes.

- **Deployment-wide rate limiting on a shared cache (breaking, #190)** — every
  `aster_forge_middleware` rate limiter is now one `RateLimitTier` (an id, its
  `GcraLimitConfig`, its `GcraFallback` and its `RateLimitMetrics`) built on the
  product's one `aster_forge_cache::GcraLimiter`, and the mode follows the cache
  actually constructed: on a memory cache (including a Redis configuration that
  fell back to memory at startup) it is `governor`'s in-process limiter exactly
  as before; on Redis every request takes exactly one cache GCRA acquisition,
  with no local pre-check, so a tier enforces one limit across every instance.
  Each tier logs its mode once at INFO (`rate limit tier ready` with
  `rate_limit_tier`, `backend`, `scope`, `fallback`).
  - **Cache scope.** `aster_forge_cache` adds `CacheScope::{Process, Shared}` and
    `CacheBackend::scope()` (memory `Process`, Redis `Shared`), with no default
    implementation, and `GcraLimiter::{scope, backend_name}`.
  - **Outage.** While Redis is unavailable each tier applies its explicit
    `GcraFallback`: `Local` (abuse protection) decides with this instance's
    bucket, `Refuse` (credential guards) answers 429 with one period as
    `Retry-After`. A command error refuses on both. One WARN per tier and
    outage, repeats at DEBUG, one INFO when the shared store decides again.
    `RateLimitRejection::reason()` tells `QuotaExhausted` from `NoDecision`
    (`RateLimitRejectionReason`), so an Axum rejection mapper or a keyed
    caller can answer a missing decision with its own 5xx.
  - **Keys.** On a shared cache a key is stored as
    `{tier id}/{SHA-256 of RateLimitKey::identity()}`, never in clear text.
  - **Metrics.** Each decision is a `RateLimitEvent { tier, outcome, source }`
    (`admitted` / `limited` / `refused`; `process` / `shared` /
    `local_fallback`) sent to the tier's `RateLimitMetricsRecorder`;
    `RateLimitClientMetrics` (feature `metrics`) counts them under
    `aster.http.rate_limit.decisions`.

  Migration:
  - `CacheBackend` implementors and wrappers add `scope()`: forward it, or
    return the backend's own scope.
  - Build one `GcraLimiter::new(cache, cfg.rate_limit.redis_eviction).await?`
    at startup (it runs the Redis checks and refuses to start when they fail)
    and one `RateLimitTier::new(id, limit, fallback, metrics)` per tier, with a
    reverse-DNS id of its own.
  - `RateLimiterConfig::{new, with_clock}(&limiter, tier, extractor[, clock])`
    replace `(quota, extractor[, clock])`;
    `build_ip_rate_limit_config{,_with_rejection_response}(&limiter, tier,
    trusted[, response])`, the Axum `IpRateLimitConfig::{new,
    with_clock}(enabled, &limiter, tier, trusted, rejection[, clock])` and
    `NormalizedStringRateLimiter::{new, with_clock}(enabled, &limiter, tier[,
    clock])` take the limiter and the tier where they took a limit.
  - `NormalizedStringRateLimiter::check` is `async`: `check(key).await`.
  - `RateLimitKeyExtractor::Key` is bounded by `RateLimitKey` (implemented for
    `IpAddr` and `String`); a custom key type implements `identity()`.
- **SQL text reaches the database query metrics: `aster_forge_db::ExecuteSql` (#191)** — SeaORM's
  `ConnectionTrait::execute_unprepared` skips the metric callback that
  `Database::connect(..).metrics(..)` installs, and SeaORM keeps that callback private, so every
  statement sent through it was missing from `db.client.*`. `ExecuteSql`, implemented for every
  `ConnectionTrait` (connections, transactions, `TransactionRef`, migration connections), is the
  one way Forge runs SQL text: `execute_sql(sql)` runs one statement through the
  prepared-statement protocol, where the connection's own callback records it exactly like a query
  builder's statement; `execute_unprepared_sql(sql, metrics)` runs what that protocol refuses (a
  `PostgreSQL` or `MySQL` script of several statements, `MySQL`'s `LOCK TABLES` or `CREATE TRIGGER`) and records one
  query metric in the recorder passed in (backend, the first keyword's kind, outcome, `Instant`
  timing). Both return `DbErr` unchanged. Every Forge call of `execute_unprepared` moves to it,
  including `transaction::commit`'s aborted-transaction probe on `PostgreSQL` (now one recorded
  `SELECT`) and the migration helpers `execute_sqlite_statements`, `ensure_postgres_extension` and
  `rename_mysql_index_if_exists`. Products replace their calls the same way; the shared clippy
  contract will forbid the raw method (aster-automation#15).
- **A lost connection is `DatabaseErrorKind::ConnectionLost` (breaking, #288)** — `database_error_kind`
  returned `None` for every driver error that was not a database error, so a socket the server
  closed (`expected to read 4 bytes, got 0 bytes at EOF`) and a terminated `PostgreSQL` backend
  (`57P01`) were unclassified, and the audit writer dropped the batch it was flushing during a
  database restart or failover as a permanent failure. The new kind covers the driver's I/O errors
  by `std::io::Error::kind()` alone (`UnexpectedEof`, `ConnectionReset`, `ConnectionAborted`,
  `BrokenPipe`, `NotConnected`), `PostgreSQL` SQLSTATEs `57P01`, `57P02` and `57P03`, and `MySQL`
  `1053` (server shutdown) and `4031` (disconnected after `wait_timeout`); each `MySQL` number is
  triggered for real in `aster_forge_db`'s new test set `connection-lost`. It is not a transient
  locking conflict and `DbError::is_retryable()` stays `false` for it: the statement in flight may
  have run, so `with_retry` must not replay a non-idempotent autocommit write. A `COMMIT` whose
  answer is lost stays `DbError::CommitOutcomeUnknown` with the kind `ConnectionLost` on both
  backends (measured on `MySQL`). Only when a `PostgreSQL` session ended before the commit does
  `transaction::commit`'s aborted-transaction probe fail first, so `COMMIT` is never sent and the
  failure is known, with this kind. Products whose `match` on
  `DatabaseErrorKind` is exhaustive add the arm.
- **One lock-wait probe for tests: `aster_forge_db::testing::lock_wait` (`test-support`, #270)** —
  `Session::of` (the session of a pool of exactly one connection; `None` on `SQLite`),
  `is_waiting`, `wait_for_lock_waiter` (polls every 20 ms for up to 30 s while it drives the
  contender, and panics with `LockEvidence` if the contender finishes first or never waits),
  `LockEvidence::capture`, `short_lock_waits` (`SQLite` `busy_timeout` 50 ms, `PostgreSQL`
  `lock_timeout` 50 ms, `MySQL` both `innodb_lock_wait_timeout` and `lock_wait_timeout` 1 s) and
  `assert_contends` (a retryable `LockTimeout`; a success fails). On `MySQL` it reads only
  `performance_schema.data_lock_waits` and pending `metadata_locks` by thread: the hand-written
  probes it replaces in config, runtime, tasks, auth and external_auth read
  `information_schema.innodb_trx` or counted waiters per database, and `InnoDB`'s cache behind
  `innodb_trx` never showed a wait that started after the first 20 ms poll (the CI flake of
  #270). runtime's and tasks' short waits set only `lock_wait_timeout`, so a row lock waited
  50 s. `scripts/ci/check-lock-wait-views.py` (in "Format and workspace policies") refuses
  `innodb_trx`, `innodb_lock_waits` and `data_lock_waits` in any other `.rs` file. New test set
  `lock-wait`.
- **`aster_forge_logging` is the L0 logging facade (breaking, #295)** — the crate moves to L0 and
  no longer depends on `aster_forge_config`; `tracing` stays its internal event bus and is not
  re-exported.
  - API: the level macros `error!`, `warn!`, `info!`, `debug!` and `trace!` (fields
    `name = value`, `name = %display`, `name = ?debug` or the shorthand `name`, `%name`, `?name`,
    then a required string-literal message), `span!`, `record!`, `enabled!`, `Span`,
    `Instrument` (`instrument`, `in_current_span`, `with_current_dispatch`), the redacting
    `Sensitive<T>` (no `Display`, no `Hash`, not a field value) and the shared field names in
    `fields`. A field name on `fields::DENIED` (raw identifiers included, so `r#token` is refused
    like `token`; `message` too, as it is the event body) and a message with `{` or `}` fail to
    compile; a disabled level evaluates no field, and a disabled `span!` returns `Span::none()`
    without evaluating its fields even before the first dispatcher is installed with
    `tracing/log` on.
  - `LoggingConfig` changes shape: `level` is a `LevelFilter` enum, per-module levels move to
    `targets`, and `format`, `file`, `enable_rotation` and `max_backups` are replaced by
    `outputs`, a list of `{ kind = "console", format }`, `{ kind = "file", path, format,
    rotation, retention }` and `{ kind = "log" }`. Unknown keys are refused, so a section in the
    old shape fails at load. `LoggingConfig::validate()` returns `LoggingConfigError`;
    `aster_forge_config`'s new `logging` feature implements `ValidatableConfig` with it, and the
    implementation in `aster_forge_logging` is gone.
  - `init_logging(&config) -> LoggingInitResult` is replaced by
    `Logging::from_config(&config).init(notes) -> Result<LoggingGuard, LoggingInitError>`, with no
    alias (`notes`, the startup notes, since #495). Startup now fails where it used to warn: an unopenable log file (no stdout fallback),
    an invalid `RUST_LOG`, and an already-installed subscriber or `log` logger.
    `LoggingInitResult::warning` is removed; a valid `RUST_LOG` replaces `level` and `targets`
    and is reported once at INFO after start.
  - Filters use `target=level` semantics only, in config and in `RUST_LOG`: no span or field
    directives and no regular expressions.
  - File retention deletes only files named exactly `<stem>.<date>.<ext>` with a date valid for
    the rotation, oldest first, and never the file the output has open, even after the clock
    steps back behind newer files; tracing-appender's own pruning, which also matched neighbours
    such as `aster.backup.log`, is off. Forge rotates the files itself, with the same names
    tracing-appender's rolling appender gave them: when the next period's file cannot be opened,
    the output keeps writing the current file, reports it on stderr once per failing period,
    retries on later writes and prunes nothing until the rotation succeeds. A dated file that is
    a symbolic link is refused, as retention could not tell it from its target.
  - `validate()` allows at most one output of each kind (console, file, log): a second file
    output is refused with `DuplicateOutput`, like a second console. A file name ending in `.` is
    refused (`FilePath`).
  - Outputs are cargo features: `fmt` (default: text or JSON to stdout or a rotating file) and
    `log` (forwards each event with its span scope to a `log::Log`; `LogTarget::Logger` for a
    logger handed over, `LogTarget::Installed` for one installed globally, such as `fast_log`).
    `log`-only crates are bridged with `tracing-log`. Forge crates depend with
    `default-features = false`.
  - The new `test-support` feature provides `test_support::CapturedLogs`, scoped capture with
    structured events.
  - The workspace `tracing-subscriber` dependency no longer enables features; crates name the
    ones they use. `templates/aster-service-actix` uses the new section and `init`.

- **One wall clock for Forge (breaking, #219)** — `aster_forge_utils::time` holds the one
  `Clock` trait (`fn now(&self) -> chrono::DateTime<Utc>`), `SystemClock` and, behind the new
  test-only feature `test-support`, `ManualClock` (`new`/`set`/`advance`; a negative `advance`
  steps the clock back). Every reading is truncated to microseconds and never falls inside a leap
  second (held at `23:59:59.999999`); `SystemClock` saturates instead of panicking on a system
  time chrono cannot hold. `aster_forge_auth::Clock`, `SystemClock` and `FixedClock`,
  `aster_forge_cache::GcraClock` and `SystemGcraClock`, and `aster_forge_mail::MailOutboxClock`
  and `SystemMailOutboxClock` are deleted, with no aliases. Migration:
  - auth: `JwtSigner::new`, `JwtVerifier::new`, `RefreshTokenService::new` and
    `LoginBackoff::with_clock` take `Arc<dyn aster_forge_utils::time::Clock>`; `LoginBackoff` and
    `CredentialVerifier` lose their clock type parameter. Auth truncates readings to whole
    seconds at its edge; a clock before the Unix epoch is still `AuthError::InvalidPolicy` for
    JWTs and fails open for the login backoff. Tests replace `FixedClock::new(s)` with
    `ManualClock::new(DateTime::from_timestamp(s, 0)?)`.
  - cache: `GcraLimiter::with_clock` and `CacheBackend::gcra_acquire` take the utils `Clock`
    (`Arc<dyn Clock>` and `&dyn Clock`); forwarding wrappers change the parameter type.
  - stores (mail's `dispatch_due`, auth's MFA, verification token and cooldown stores,
    external_auth's identity and flow stores, config, runtime's `current_holder`) read the clock
    set once on `ForgeReady`, only after a lock (#286, under **Changed**). Their stored times have
    microsecond precision,
    as in the other Forge tables (MFA counts TOTP steps in the reading's whole seconds). A
    cooldown's `retry_after` rounds the wait up to whole seconds and stays clamped to the period,
    also after the clock stepped back.
- **One check for stored timestamps (breaking, #219)** — `aster_forge_utils::time::storable`
  truncates a timestamp to microseconds and refuses one inside a leap second or outside
  `1000-01-01T00:00:00Z` to `LATEST_STORABLE` (`9999-12-31T23:59:59.499999Z`, `MySQL`'s
  documented `DATETIME` range, the strictest of the three backends) with a `TimestampProblem`;
  `stored_now(clock)` is how a reading is checked (`storable`, and not before the Unix epoch:
  `BeforeUnixEpoch`); stores get readings in that form from `aster_forge_db::clock::StoreClock`
  (#286). Every store uses them, replacing their private checks:
  - mail: a request time inside a leap second or outside the range is
    `MailOutboxFieldProblem::Timestamp(TimestampProblem)`, refused before the write instead of
    failing in the database. `dispatch_due` relies on the `Clock` guarantee for leap seconds; a
    reading no backend stores fails the step with the new `MailOutboxStoreError::Clock` and writes
    nothing. Claim deadlines and retry times past `LATEST_STORABLE` are capped there.
  - auth MFA: an adopted `enabled_at` inside a leap second or outside the range is
    `MfaFieldProblem::Timestamp(TimestampProblem)`.
  - auth verification: a `not_after` cap inside a leap second is
    `InvalidEntry { NotAfter, Timestamp(LeapSecond) }` (new `VerificationFieldProblem::Timestamp`).
  - external_auth: the last storable time is `LATEST_STORABLE` (`.499999`), like every other
    store.
- **Deployment clock guide (#219)** — `guide/deployment-clock` (Chinese and English): NTP with
  leap smearing, instance skew far below the shortest TTL, and how Forge treats a clock stepping
  backwards.
- **Products embed Forge's database section (breaking defaults, #197, RFC 0001 OQ4)** —
  `aster_forge_db::DatabaseConfigInput` is the `[database]` section a product's static config
  deserializes (`serde`, every field optional): `url: Option<DatabaseUrl>`, `pool_size`,
  `retry_count`. `input.resolve(product_default_url)` takes the section's URL or the product's
  default, validates the result and returns the `DatabaseConfig` to connect with, whose `url`
  stays a plain `DatabaseUrl`. `aster_forge_config`'s new `db` feature implements
  `ValidatableConfig` for the input, calling `DatabaseConfigInput::validate()`, so an empty URL,
  credentials that do not combine with the base URL or `pool_size = 0` fail at load; the rules
  stay in `aster_forge_db`. `ValidatableConfig` carries `#[diagnostic::on_unimplemented]`: a root
  config embedding the input without the `db` feature fails to compile with a note naming
  `aster_forge_config/db`. **Behaviour change:** Forge's default `pool_size` is 10 (was 5) in
  `DatabaseConfig::new`, `with_credentials` and the input's default, matching AsterDrive and
  AsterYggdrasil; `retry_count` stays 3 (`DEFAULT_POOL_SIZE`, `DEFAULT_RETRY_COUNT`). Migration:
  products delete their own `DatabaseConfig` copy and `forge_database_config` conversion
  (AsterDrive `src/config/schema.rs:205`, `src/db/connection.rs:8`; AsterYggdrasil
  `src/config/schema.rs:157`, `src/db/connection.rs:8`), enable `aster_forge_config/db`, embed
  `DatabaseConfigInput`, and call `resolve(DEFAULT_CONFIG_SQLITE_DATABASE_URL)` where they
  connect (or fill the default in the loader before resolving relative SQLite paths). Their
  startup validation becomes stricter: an empty URL or `pool_size = 0` now refuses to start.
- **`aster_forge_external_auth` owns the external identity and sign-in flow tables (#148, P11)**
  — features `store` and `migrations` (domain `com.astercosm.forge.external_auth`), with the
  listed same-layer dependency on `aster_forge_auth` (`default-features = false`; RFC 0001).
  `aster_forge_external_auth_identities` keeps the products' shape and their three unique keys
  ((namespace, subject), (provider, subject), (account, provider)), compared byte for byte on
  `MySQL`, with `account_id` instead of `user_id` and no foreign keys. `ExternalIdentityStore`
  (a `ForgeStore`) is public for reads and deletes only: `find`, `list_for_account` (cursor
  pages), `unlink_in`, `delete_account_in` and `delete_for_provider_in`, which replace the
  products' foreign-key cascades. Linking (one `INSERT … ON CONFLICT DO NOTHING`, the owner of a
  taken key read back with a lock) and signing in (the identity's row locked, the provider fence
  checked, the clock read after the lock) are crate-private, for the sign-in kernel, as are the
  login and pending flow tables (browser-bound, consumed once, exact expiry; a new flow is
  inserted first and dated after the insert, so a wait for a lock never shortens its lifetime;
  bounded `delete_expired`, which commits the login flows it deleted before it reads the pending
  table). Every write takes `aster_forge_auth`'s `AuthTxn` witness at its stage. Stored times
  have microsecond precision, as in the other Forge tables.
  **Behaviour change at adoption:** an identity signs in only through the provider it was linked
  through. `aster_forge_external_auth::legacy::identities()` imports the products'
  `external_auth_identities` (ids kept, `user_id` into `account_id`); `login_flows()` and
  `pending_flows()` discard the short-lived flow tables, so sign-ins in progress at the upgrade
  start over.
- **`DerivedValue::Column` for `LegacyImport::derived_columns` (`aster_forge_db_migration`)** —
  `DerivedValue::Column { from }` fills a Forge column from a legacy column the Forge table names
  differently (`user_id` into `account_id`), checked by the shape and conflict checks like any
  mapped column, the primary key included (a renamed key compares with its legacy column). The
  legacy table is never altered.
- **The system config table moves into `aster_forge_config` (breaking, RFC 0001 phase 3, #172)** —
  `aster_forge_system_config` is now owned by `aster_forge_config`: the crate-private entity and
  `SystemConfigStore` (a `ForgeStore`) behind the new feature `store`, the migration set
  `aster_forge_config::migrations()` (domain `com.astercosm.forge.config`, entry renamed to
  `com.astercosm.forge.config/m20261204_000001_system_config`; unreleased, so no compatibility
  name) and `aster_forge_config::legacy` (the frozen `system_config` builders and `import()`)
  behind feature `migrations`. `aster_forge_db` no longer depends on `aster_forge_config` and owns
  no table; `aster_forge_db_migration` has no table features left.
  - **Record type.** `SystemConfigEntry` replaces `aster_forge_config::StoredConfig` and the
    public entity `aster_forge_db::system_config::Model` (no alias), with the added fields
    `namespace`, `updated_at` and `updated_by`. The store returns it, `SyncRuntimeConfig` caches it
    (its default type parameter) and products build it in test fixtures.
    `entry.present(on_invalid)` replaces `present_system_config` and
    `PresentedSystemConfig::from_model`.
  - **Store.** Built once with `SystemConfigStore::connect_with(&ready,
    SystemConfigStoreConfig::new(&REGISTRY, DEPRECATED_KEYS))`. It replaces
    `SystemConfigDbBinding`, `SystemConfigDbStore` and the free functions. Reads use the store's
    connection: `list_all`, `find`, `list_page` (cursor only, #172 D4, returning
    `aster_forge_api::CursorSlice<SystemConfigEntry>`) and
    `list_visible_custom(ConfigAudience)`, which replaces `include_authenticated: bool` (D9).
    Writes that commit with product data take the product's transaction: `upsert_in`,
    `delete_custom_in`, `rewrite_value_in` and `lock_key_in`. `upsert`, `ensure_defaults` and
    `ensure_system_value_if_missing` use the store's connection. `ensure_defaults` now also
    deletes the deprecated keys, all in one transaction, and returns a `SeedReport`;
    `ensure_system_value_if_missing` returns `Seeded`.
  - **Locks (D3).** `lock_key_in(txn, key)` locks on every backend and returns the row as read
    under the lock. PostgreSQL and MySQL use `SELECT … FOR UPDATE`. On SQLite the transaction
    already holds the writer lock from its `BEGIN IMMEDIATE` (#255), so a second writer waits at
    its `BEGIN`; the lock also runs a no-op `UPDATE` of the row. A waiter reads what the previous
    holder committed. Every `_in` method (`lock_key_in`, `upsert_in`, `delete_custom_in`,
    `rewrite_value_in`) takes `txn: &impl aster_forge_db::transaction::InTransaction`. It replaces `lock_by_key` and
    the products' own no-op `update_many` locks. Every write that depends on the stored row (an
    upsert of an existing key, `delete_custom_in`, `rewrite_value_in`, the metadata repair in
    `ensure_defaults`) locks the row the same way and decides on the locked row, so a concurrent
    write waits instead of being lost to a decision made on an older read. Seeding never clears
    sensitivity: a sensitive custom row that a registry key takes over stays sensitive on every
    later seeding too.
  - **Keys compare byte for byte.** The `key` column is `utf8mb4_0900_bin` on MySQL (the
    unreleased entry is edited in place), as it already compared on PostgreSQL and SQLite: keys
    differing only in case or accent are distinct rows on every backend. The legacy import
    refuses, before changing anything, a legacy table whose keys collide once compared byte for
    byte, listing every such key (`LegacyImportError::DuplicateKeys`). On MySQL, product code that
    looked a key up under another case or accent must use the stored spelling.
  - **Runtime caches.** `SyncRuntimeConfig` and `AsyncRuntimeConfig` report `Upserted` only when a
    row changes in more than `updated_at`/`updated_by` (`RuntimeConfigRecord::same_config_as`, a
    new required method), so a rewrite that only moved the bookkeeping notifies nothing.
  - **Writes.** `SystemConfigUpsert` gains `sensitivity: Option<ConfigSensitivity>` (D6). It
    applies to custom keys only (`SensitivityOnSystemKey` otherwise) and can only be added
    (`SensitivityRemoval`). `rewrite_value_in` keeps `updated_at` and `updated_by` (D5).
  - **Errors.** `SystemConfigStoreError` replaces `DbError::SystemConfig`, `SystemConfigError` and
    `DbError::system_config_error()`, none of which shipped. Its variants are `KeyNotFound`,
    `SystemKeyDeletionForbidden`, `UnregisteredSystemKey`,
    `SensitivityOnSystemKey`, `SensitivityRemoval`, `InvalidRegistry` and `Database(DbError)`,
    which keeps the driver failure as its source.
  - **Features (D7).** `aster_forge_config`'s `sea-orm`, `sea-orm-native-tls` and `sea-orm-core`
    are removed. The `DeriveActiveEnum` on the config enums is internal to `store`, which selects
    no database TLS backend. Also removed: the `system-config` features of `aster_forge_db` and
    `aster_forge_db_migration`, `system_config_migrations()`, `LegacyImport::system_config()` and
    the `system_config` builders in `aster_forge_db_migration::legacy`.
  - **Migration.** The component that runs the migrations enables `aster_forge_config/migrations`
    and extends `aster_forge_config::migrations()`. Runtime-only components enable `store`.
    Shipped product migrations import the builders from `aster_forge_config::legacy`, and the
    adoption migration calls `aster_forge_config::legacy::import()`. Replace
    `SyncRuntimeConfig<system_config::Model>` with `SyncRuntimeConfig<SystemConfigEntry>`, and
    match `SystemConfigStoreError` variants instead of calling `DbError::system_config_error()`.
    The `aster_forge_config` docs ("从 `aster_forge_db::system_config` 迁移") map every old API
    to its replacement.
- **The runtime lease table and the database runtime component move into `aster_forge_runtime`
  (breaking, RFC 0001 phase 3, #180)** — `aster_forge_runtime_leases` is now owned by
  `aster_forge_runtime`: the crate-private entity and `RuntimeLeaseDbStore` (with its fence
  check, see **Changed**) behind feature `store`, the migration set
  `aster_forge_runtime::migrations()` (domain `com.astercosm.forge.runtime`, entry renamed to
  `com.astercosm.forge.runtime/m20261204_000001_runtime_leases`; unreleased, so no compatibility
  name) and `aster_forge_runtime::legacy` (the frozen `runtime_leases` builders and `import()`)
  behind feature `migrations`. `RuntimeLeaseDbStore` is a `ForgeStore` built only with
  `RuntimeLeaseDbStore::connect(&ready)`; the lazy schema check, its `schema_verified` flag,
  `new`, `db()`, `verify_schema()`, `RuntimeLeaseStoreError::SchemaOutdated` and
  `is_schema_outdated()` are gone (a missing table or column fails at startup).
  `RuntimeLeaseStoreError::Database` and `RuntimeLeaseFenceError::Database` keep the driver
  failure, with its retry classification, as their source instead of passing its text through
  `Display` (the shape of `AuditLogStoreError` and `ScheduledTaskStoreError`). Renew, release and
  fence semantics are unchanged (acquire: see **Fixed**). The store keeps the
  `Db` suffix because `RuntimeLeaseStore` is the backend-neutral trait it implements. The
  `database` runtime component moves from `aster_forge_db`'s `runtime-component` feature to
  `aster_forge_runtime`'s `db` feature (`database_component`, `database_component_after`,
  `database_health_component`, `DatabaseRuntimeComponent`, `DatabaseHealthComponent`,
  `check_database_component`, `database_health_options` and the `DATABASE_*` names, whose string
  values are unchanged, so shutdown ordering is unaffected); `ping_database` stays in
  `aster_forge_db`. Removed without replacement: `aster_forge_db::runtime_lease`, the
  `runtime-lease`, `runtime-component` and `all` features of `aster_forge_db`,
  `runtime_lease_migrations()`, `LegacyImport::runtime_leases()`, the `runtime_leases` legacy
  builders in `aster_forge_db_migration::legacy` and `schema::runtime_leases`. `aster_forge_db`
  no longer depends on `aster_forge_runtime`. Migration: the component that runs the migrations
  enables `aster_forge_runtime/migrations` (which implies `store`) and extends
  `aster_forge_runtime::migrations()`; runtime-only components enable just `store`; a product
  that registers the database component enables `aster_forge_runtime/db` and drops
  `aster_forge_db/runtime-component`. Build `RuntimeLeaseDbStore::connect(&ready)` once and reuse
  it (Drive's tunnel owner builds one per call today); import the component, the legacy builders
  and `legacy::import()` from `aster_forge_runtime`. (#172, #180)

- **`aster_forge_tls`: the product-wide rustls crypto provider (RFC 0003, #166)** — a new L0
  crate with the features `aws-lc-rs` (recommended) and `ring` (supported for compatibility);
  both together are a `compile_error!`. Each driver crate's `rustls-aws-lc-rs` / `rustls-ring`
  enables the matching one, so two crates with different providers fail to compile instead of
  leaving rustls without a process default (which panics redis-rs and reqwest's provider-less
  rustls). The feature also enables that provider in `rustls` itself. **Nothing is installed at
  run time** (RFC 0003 rule 5): rustls derives its process default from its features when
  exactly one provider is compiled in. A compile-time probe in this crate also fails the build
  (`error[E0659]: `ring` is ambiguous`, or `aws_lc_rs`) when anything else in the dependency graph,
  a third-party crate or the product, enables the other provider on rustls directly; the error
  site explains how to find the edge (`cargo tree -e features -i rustls`). It relies on rustls's
  module names `crypto::aws_lc_rs` / `crypto::ring`, which a test pins. rustls's
  `custom-provider` feature is not supported.
  `TlsNotCompiled { krate, what }` is the one error for a configuration that requires TLS in a
  build without a backend.

- **`aster_forge_utils::id::RuntimeId` (#239)** — the runtime instance id (`runtime-` and 32
  lowercase hex digits, `RuntimeId::BYTES` = 40): `RuntimeId::generate()`, the one generator a
  process calls once at startup, and `RuntimeId::parse` for outside input, with `RuntimeIdError`,
  which never repeats the input. The runtime lease, the leased scheduled task runtime and the
  mail outbox's `claimed_by` all take it (see **One runtime id per process**).

- **The scheduled task table moves into `aster_forge_tasks` (breaking, RFC 0001 phase 3)** —
  `aster_forge_scheduled_tasks` is now owned by `aster_forge_tasks`: the crate-private entity and
  `ScheduledTaskDbStore` behind feature `store`, the migration set `aster_forge_tasks::migrations()`
  (domain `com.astercosm.forge.tasks`, entry renamed to
  `com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks`; unreleased, so no compatibility
  name) and `aster_forge_tasks::legacy` (the frozen `scheduled_tasks` builders and `import()`)
  behind feature `migrations`. `ScheduledTaskDbStore` is a `ForgeStore` built only with
  `ScheduledTaskDbStore::connect(&ready)`; its public surface is the `ScheduledTaskStore` trait
  (the inherent methods and the entity `Model` they returned are gone), with
  `type Error = ScheduledTaskStoreError`: `InvalidEntry { field: ScheduledTaskField, problem:
  ScheduledTaskFieldProblem }`, `ClaimExpiryOverflow` and `Database(DbError)` (the driver failure, with its retry classification, as its
  source; the same shape as `AuditLogStoreError` and `MailOutboxStoreError`) replace the `DbError::NonRetryable` strings. It keeps the `Db` suffix because `ScheduledTaskStore` is the
  backend-neutral trait it implements. Claim, renew, release and completion semantics are
  unchanged. Removed without replacement: `aster_forge_db::scheduled_task` (entity,
  `ScheduledTaskDbStore::new`), the `scheduled-task` features of `aster_forge_db` and
  `aster_forge_db_migration`, `scheduled_task_migrations()`, `LegacyImport::scheduled_tasks()`,
  the `scheduled_tasks` legacy builders in `aster_forge_db_migration::legacy` and
  `schema::scheduled_tasks`. `aster_forge_db` no longer depends on `aster_forge_tasks`.
  Migration: the component that runs the migrations enables `aster_forge_tasks/migrations`
  (which implies `store`) and extends `aster_forge_tasks::migrations()`; runtime-only
  components enable just `store`. Build the store once with
  `ScheduledTaskDbStore::connect(&ready)` and pass it to `LeasedScheduledRuntimeConfig::new`;
  match `ScheduledTaskStoreError` instead of `DbError`; import the legacy builders and
  `legacy::import()` from `aster_forge_tasks`. (#172)

- **Release schema snapshots: released entries never change** —
  `aster_forge_db_migration::test_support::assert_schema_snapshot` checks each table of a
  crate's Forge migration sets against a committed snapshot, `schema/<backend>/<table>.sql` on
  SQLite, PostgreSQL and MySQL: the set's entries in order, and the table's `SchemaCapture` (#210)
  after them. The release-PR workflow stamps the entries of every published crate `(released)`
  and records the schema they shipped (`scripts/ci/stamp-schema-snapshots.py`). From then on a
  change to a released entry's schema fails, a released entry cannot be renamed, removed or
  reordered, and once every entry is released a schema change needs a new entry
  (`AddForgeColumns`, `CreateForgeTable`). Before the first release nothing is stamped, and
  `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1` regenerates the snapshots (never a released schema).
  `aster_forge_db_migration`, `aster_forge_audit`, `aster_forge_auth` (MFA, verification
  tokens and cooldowns, checked together in `tests/verification.rs` with `mfa` on),
  `aster_forge_mail` and
  `aster_forge_tasks` commit theirs. (#169)
- **One-time verification tokens in `aster_forge_auth` (feature `verification`)** —
  links and codes in `aster_forge_auth_verification_tokens`, domain
  `com.astercosm.forge.auth` (`DOMAIN`, `verification::migrations()`), with
  `VerificationTokenStore` (built with a `CodeHashKey`) as their store.
  - One row per purpose (`VerificationPurpose`, reverse DNS) and subject
    (`VerificationSubject`: `account:<id>` built only from an `AuthTxn` holding
    the account, `flow:<hex>`, or `<rdns>#<id>` for a product flow); issuing
    again supersedes. Every issue gets a new `IssueId` fence (on `IssuedLink`,
    `IssuedCode`, `VerificationRecord`), for mail idempotency keys.
  - Links are 256-bit secrets stored as SHA-256; codes (6 to 10 digits, 1 to 20
    attempts) are stored as HMAC-SHA-256 under `CodeHashKey` (derived from the
    master key with label `aster-forge/verification-code-hash/v1`, or given),
    bound to purpose and subject. Wrong and malformed codes spend an attempt,
    which holds once the caller commits.
  - Unknown, expired, used, superseded, fenced and exhausted tokens are one
    answer (`None` / `CodeVerdict::Rejected`). `find_link` reads without a lock
    so the product learns the account to lock; `consume_link_in` consumes only
    the issue it found.
  - Writes take `&AuthTxn<'_, Token, H>` (generic over the holder, so anonymous
    `flow:` subjects work) and a per-call `&dyn Clock`, read after the row lock;
    an account subject in a transaction that does not hold that account is
    `AccountNotHeld`. Issuing locks with ensure-and-lock (no shared-to-exclusive
    upgrade). `Lifetime::not_after` caps an expiry at `min(now + ttl, cap)`.
  - `revoke_in`, `delete_account_in` (account deletion, instead of a foreign
    key), `find_pending` and the bounded `delete_expired`. Errors are
    `VerificationStoreError` with fixed `Display` texts.
  - `AuthTxn` stores generic over the holder bound `stage::Holder` (sealed).
    The MFA and verification tests share `tests/database_support`, and the
    schema snapshots of both domains are checked by one test. (#150)
- **Verification cooldowns in `aster_forge_auth` (feature `verification`)** —
  how often something is sent per purpose and subject, in
  `aster_forge_auth_verification_cooldowns` (domain `com.astercosm.forge.auth`,
  the second entry of `verification::migrations()`), with `CooldownStore`
  (built with a `CooldownKey`) as its store. It closes #150 with the tokens.
  - `try_start_in(&AuthTxn<'_, Cooldown, H>, &dyn Clock, &VerificationPurpose,
    &[CooldownSubject], CooldownPeriod)` starts the cooldowns of all its
    subjects or none: `CooldownDecision::Started`, or `CoolingDown {
    retry_after }` (the longest wait, 1 second to the period) with nothing
    changed. A refusal never extends a cooldown; started at `t0`, a subject
    refuses through `t0 + period - 1` and starts again at `t0 + period`.
  - The start is a write of the caller's transaction: a rolled-back send
    leaves no cooldown, and instances agree exactly (no cache, no fallback).
    Rows are locked in digest order with ensure-and-lock, so concurrent calls
    over overlapping subjects in any order queue instead of deadlocking, and
    the clock is read after the locks. The order covers one call: pass every
    subject of one decision in one call, and make separate calls in one
    transaction in the same order everywhere (opposite orders across calls can
    deadlock, a retryable `DbError`).
  - Subjects are `CooldownSubject::Subject` (a `VerificationSubject`: an
    account held by the transaction, else `AccountNotHeld`; a flow; a product
    flow) or `CooldownSubject::Address` (a `NormalizedEmail`, registered or
    not, as `address:<email>`). Only the HMAC-SHA-256 of the encoded subject is
    stored, under `CooldownKey::derive(&MasterKey)` (label
    `aster-forge/verification-cooldown/v1`); rotating the master key ends
    running cooldowns early.
  - `CooldownPeriod` (1 second to 1 day) deserializes from seconds and refuses
    0 and larger values while configuration loads. Bounded `delete_expired`;
    errors are `CooldownStoreError` with fixed `Display` texts. (#150)
- **Second factors in `aster_forge_auth` (feature `mfa`)** — TOTP and
  recovery codes in Forge-owned tables, domain `com.astercosm.forge.auth.mfa`
  (`MFA_DOMAIN`, `mfa::migrations()`), with `MfaStore` as their store.
  - **TOTP**: RFC 6238 (HMAC-SHA1, six digits, 30-second steps, 20-byte
    secrets), accepting the current step and one step either side. A
    monotonic `last_used_step` (RFC 6238 §5.2) means a code, or any code of
    the same or an earlier step, never verifies twice, even concurrently; a
    code matching two steps of the window spends the later one. Digits shared
    with a step that was outside the window when they were accepted are a
    guess-equivalent collision, documented as accepted residual risk and
    bounded by the budget. Enrolment is staged next to the active secret and
    expires after `TOTP_ENROLLMENT_TTL` (300 s); the confirming step is spent,
    so the confirming code cannot be replayed. Secrets are sealed with the
    product's `MasterKey` under context
    `com.astercosm.forge.auth.mfa/totp-secret/v1`, bound to account and slot,
    and resealed on acceptance during a key rotation.
  - **Recovery codes**: 10 by default (1 to 32), 80 random bits each, stored as
    a prefixed SHA-256 and consumed by one conditional update, so each is used
    at most once and only by its account.
  - The compared columns (`code_hash`, unique per account, and the
    confirmation's `pending_envelope` fence) are `ddl::binary_key`: byte for
    byte on every backend (`utf8mb4_0900_bin` on MySQL), so values differing
    only in case or a trailing space never match.
  - **Budget**: `SecondFactorBudget` is a GCRA tier per account on the
    cache's `GcraLimiter`. Every check takes an attempt first; an attempt over
    the budget returns `Limited` without touching the store. The budget is per
    account on a shared Redis cache and per instance on a memory cache (N
    instances admit up to N × `burst_size`, refilling N attempts per period).
    The product passes the `GcraFallback` for a Redis outage to
    `SecondFactorBudget::new`, with no default: `Local` keeps checking
    against per-instance buckets, `Refuse` fails every check with
    `MfaStoreError::Budget` until Redis is back.
  - Every write takes an `AuthTxn` at the `Mfa` stage inside the product's
    auth transaction; an error the callback returns rolls back the
    code or step, never the budget attempt (taken in the cache first). Errors
    are structured (`MfaStoreError`), with no secret, code or driver text in
    `Display`.
  - `adopt_totp_secret_in` lets a product's one-off import migration move a
    secret it decrypted with its own key into Forge's table, with the latest
    step the product accepted (`Option<TotpStep>`) as the replay marker;
    `None` needs the product's TOTP verification stopped first, until its
    last accepted step has left Forge's window (90 s when it accepts at most
    one step ahead and the clocks agree). The mark rejects steps up to it;
    it covers every accepted code only if the product recorded the later of
    two same-digit steps, as Forge spends.
    (#142)
- **`AccountId` and the auth lock-order witness** — `aster_forge_auth::AccountId(i64)`
  is the product's account id. With feature `store` (no database TLS backend),
  `AuthTxn<'t, Stage>` witnesses the global lock order of auth writes: (open →)
  account → flow → mfa → cooldown → token → identity. Only
  a transaction boundary over `AuthConnection::new(&db)` makes one, at `stage::Open`, for
  the transaction it begins (#477). The witness borrows
  that transaction for the callback, only moves forward by value
  (`account_locked`, `advance`), is neither `Clone` nor `Copy`, and lends the
  transaction as `&impl ConnectionTrait` (no savepoint, commit or rollback).
  Forge's stores take their own stage, so they cannot lock out of order; the
  product's own SQL through `transaction()` keeps the order itself. Two calls
  are two transactions. Compile-fail doctests cover every way around it. (#142)
- **Expand-only add-column entries** — `aster_forge_db_migration::AddForgeColumns` is the
  entry for a new column on an existing Forge table, next to `CreateForgeTable`, with its DDL
  frozen in the entry's module. Only expand steps can be written: `AddedColumn::nullable(name,
  type)` and `AddedColumn::with_default(name, type, constant)` (`NOT NULL DEFAULT`, which an old
  writer's insert falls back to), and non-unique `ForgeIndex`es (a unique one fails the build);
  there is no unique, primary-key, auto-increment, drop, rename or retype form. Each column is added only
  when `has_column` is false and each index only when `has_index` is false, so a rerun after an
  interrupted first run completes the entry. `ddl::timestamp_type` and `ddl::binary_key_type`
  give the backend's type for an added column. `test_support::assert_expand_only` checks the
  rendered DDL on every backend (a `ColumnType::custom` that smuggles a constraint, a `NULL`
  default), and `assert_forge_identifiers` now takes either entry (`test_support::ForgeEntry`).
  Tested on SQLite, PostgreSQL and MySQL: fresh and upgrade runs equal the entity, a rerun is a
  no-op, an interrupted entry completes, `down` restores the previous shape, and a writer that only
  knows the pre-add columns still inserts and reads. (#207)

- **The schema-equals-entity check compares each server's own description of the table
  (breaking for domain tests)** — `aster_forge_db_migration::test_support::
  assert_schema_equals_entities` no longer reads each catalog by hand. It creates the entity's
  table on a scratch database of the same backend and compares two `SchemaCapture`s
  (`test_support::capture_schema`, new): PostgreSQL's deparsers (`pg_get_*def`, `format_type`,
  plus owned sequences), MySQL's `SHOW CREATE TABLE` plus triggers, and SQLite's stored `CREATE`
  text, normalized only for order and spelling. Precision, collation, partial and expression
  indexes, generated columns, defaults, check constraints, foreign-key actions, triggers and table
  options now compare as the server stores them; the old reader could not see MySQL collations at
  all. Domain tests declare what the entity cannot express: `EntityTable::binary_key(column)`
  (new, matching `ddl::binary_key`) for byte-wise keys, and an entity's unique column as its
  migration's `unique_index`, which is now required. A migrated `aster_forge_*` table that no
  `EntityTable` declares fails. The check's regression suite is
  `tests/schema_cases.rs` with fixture cases per backend, every finding of #202's reviews among
  them. (#210)

- **Locatable panic fallback on stderr (breaking)** — `aster_forge_panic`'s
  `PanicOutput::Human` now carries a `StderrFallback`, the application's
  explicit choice of what stderr gets when the private report was not written
  (writer unavailable, failed or busy). `Summary`, the default
  (`PanicOutput::default()`), keeps today's single summary line. `Locatable`
  adds the application name, version, platform, timestamp, panic location and
  at most `LOCATABLE_BACKTRACE_FRAMES` (32) backtrace frames from the same
  capture as the private report, never the panic payload or thread name.
  `FullReport` adds the complete private report, payload and thread name
  included. A written report still prints only the summary; `Silent` and
  `Sink` never get a fallback, so a JSON sink's output stays its own
  documents. The notice and its fallback go out in one write, and stderr
  errors are ignored, so a closed or broken stderr never changes the exit
  status. Migration: replace `PanicOutput::Human` with
  `PanicOutput::Human(StderrFallback::Summary)` or `PanicOutput::default()`.
  (#92)
- **The mail outbox table moves into `aster_forge_mail` (breaking, RFC 0001 phase 3)** —
  `aster_forge_mail_outbox` is now owned by `aster_forge_mail`: the crate-private entity and
  `MailOutboxStore` behind feature `store`, the migration set `aster_forge_mail::migrations()`
  (domain `com.astercosm.forge.mail`, entry renamed to
  `com.astercosm.forge.mail/m20261204_000001_mail_outbox`; unreleased, so no compatibility
  name) and `aster_forge_mail::legacy` (the frozen `mail_outbox` builders and `import()`)
  behind feature `migrations`. `MailOutboxStore` is a `ForgeStore` built only with
  `MailOutboxStore::connect(&ready)`; it returns `MailOutboxEntry` DTOs instead of the entity
  `Model`, offers `create`, `create_in(&DatabaseTransaction, ..)`, `count_active` and
  `dispatch_due`, and keeps claiming and marking rows internal. Its error is
  `MailOutboxStoreError`: `InvalidEntry { field: MailOutboxField, problem:
  MailOutboxFieldProblem }` replaces the `DbError::NonRetryable` validation strings, and
  `Database(DbError)` keeps the driver failure (with its retry classification) as its source,
  the same shape as `AuditLogStoreError`; `dispatch_due` takes an injected
  `&dyn aster_forge_utils::time::Clock` (production passes `SystemClock`; the listing, each claim
  and each mark read it when they run, so tests control the due and takeover thresholds now that
  the claim and mark functions are crate-private) and requires `E: From<MailOutboxStoreError>`.
  The store keeps no `Db` suffix
  because the crate has no backend-neutral store trait of that name. Neither feature selects a
  database TLS backend. Removed without replacement: `aster_forge_db::mail_outbox` (entity,
  `MailOutboxDbStore`, `create_mail_outbox_row`), the `mail-outbox`, `mail-outbox-core` and
  `mail-outbox-native-tls` features of `aster_forge_db` and `aster_forge_db_migration`,
  `aster_forge_db_migration::mail_outbox_migrations()`, `LegacyImport::mail_outbox()`, the
  `mail_outbox` legacy builders in `aster_forge_db_migration::legacy`, `schema::mail_outbox` and
  `aster_forge_mail`'s `persistence` feature. `aster_forge_db` no longer depends on
  `aster_forge_mail`, which removes that RFC 0001 layer exception and the cycle that blocked the
  `tasks` and `runtime` moves. Migration: depend on `aster_forge_mail` with `migrations` (or
  `store` for runtime-only consumers); extend `aster_forge_mail::migrations()` instead of
  `mail_outbox_migrations()`; connect `MailOutboxStore` from the `ForgeReady`; replace
  `create_mail_outbox_row(db, ..)` with `store.create_in(&txn, ..)` (or `create`); read
  `MailOutboxEntry` fields where the entity `Model` was used; match `MailOutboxStoreError`
  (and implement `From<MailOutboxStoreError>` for the dispatch error) instead of `DbError`; pass
  `&aster_forge_utils::time::SystemClock` as `dispatch_due`'s first argument;
  import the legacy builders and `legacy::import()` from `aster_forge_mail`. (#172)

- **Explicit, reverse-DNS-named Forge migration sets (breaking)** —
  `aster_forge_db_migration` drops the static `ForgeMigrator`. Each domain
  contributes a `ForgeMigrationSet::new(domain, tables).entry(...)`, named by
  its `ReverseDns` (the same constant as its store's `ForgeStore::DOMAIN`) and
  carrying its `TableSpec`s; products collect the domains they use with
  `ForgeMigrations::new().extend(set)…` (order irrelevant: sets run in domain
  order). Entries are recorded as `<domain>/<entry>`, e.g.
  `com.astercosm.forge.audit/m20261202_000103_audit_logs`; the unreleased
  entries since #170 are renamed, and a history with the old names is refused
  as unknown. `run_product_migrations::<M>(&db, forge, &options)` now returns
  `ForgeReady`: under one lock it inspects the history (`UnknownHistory` before
  any change), runs the Forge entries, runs the product Migrator, verifies the
  history, and after the commit and the lock's release verifies every declared
  table and column on `db` and reports every gap in one error. Each step logs
  through tracing; `ForgeMigrationsError` names the failing step (`Assembly`,
  `UnknownHistory`, `History`, `Lock`, `ForgeEntries`, `ProductMigrations`,
  `Pending`, `Schema`), replacing `Migration`. A domain extended twice, an
  invalid entry name (`[a-z][a-z0-9_]*`, at most 126 bytes) or a duplicate
  entry is an assembly error before any database access.
  `inspect_forge_history` and `verify_forge_migrations_applied` take the
  `&ForgeMigrations`. Until RFC 0001 moves the tables, the crate provides one
  set function per current table behind its feature (`runtime_lease_migrations`,
  `scheduled_task_migrations`, `mail_outbox_migrations`, `audit_log_migrations`,
  `system_config_migrations`); their domains are
  `com.astercosm.forge.{runtime,tasks,mail,audit,config}`, defined as
  `aster_forge_db::schema::<table>::DOMAIN`. `ForgeReady` is re-exported, and
  `schema::ReverseDns` re-exported from `aster_forge_db`. (#186)
- **Atomic GCRA limits in `aster_forge_cache` (breaking)** — a `GcraLimiter`
  takes one attempt from a GCRA bucket ("leaky bucket as a meter", the model
  crates.io uses for publish limits): a burst of `B`, then one more every `T`,
  so at most `B + t/T` attempts over any interval `t`, with no window-boundary
  exception.
  - **Startup.** `GcraLimiter::new(cache, redis_eviction).await?` runs the
    backend's checks once, only in products that use GCRA. On Redis it
    requires Redis 5.0 or later (`INFO server`) and applies the product's
    `RedisEvictionPolicy` to `INFO memory` (not `CONFIG GET`, often disabled
    on managed Redis). Every failure is a structured `GcraStartupError` and
    refuses to start: `RedisVersionUnsupported`, `RedisVersionUnknown`,
    `RedisEvictionUnsafe { maxmemory, policy }`, `RedisEvictionUnknown
    { field }`, `RedisCheckRefused { command, error }` (an ACL `NOPERM`),
    `RedisUnavailable { command, error }`, or `Unsupported` for a backend that
    cannot decide atomically. Cache construction runs none of this: it takes
    no GCRA parameter, issues no `INFO`, and works on any Redis.
  - **Enforced by construction.** `CacheBackend::gcra_acquire` takes a
    `&GcraReady` proof that only `GcraLimiter::new` can build, so no caller
    skips the checks by calling the backend. `check_gcra_support` and
    `gcra_acquire` have no default implementation; wrappers forward both.
  - **`redis_eviction` (fail-fast default).** A GCRA limit on Redis holds only
    while Redis keeps buckets until they expire: an evicted bucket starts full
    again. The default `require_no_eviction` refuses to start unless Redis has
    `maxmemory 0` or `maxmemory-policy noeviction`, with an error naming the
    setting found and `accept_eviction_risk`. `accept_eviction_risk`, for a
    Redis that is also a general-purpose cache with eviction, starts anyway
    and logs one warning with the observed setting.
  - **Configuration.** `GcraLimitConfig { seconds_per_request, burst_size }`
    and `RedisEvictionPolicy` are serde types in `aster_forge_cache`.
    `GcraLimitConfig` is valid by construction: `burst × period` over 100
    years is rejected when the configuration loads. The middleware's
    in-process limits take the same type, so a product configures each tier
    once.
  - **Decisions and errors.** `acquire` returns `GcraOutcome`
    (`GcraDecision::{Allowed, Limited, Refused}` plus
    `GcraSource::{Backend, LocalFallback}`), or a structured `GcraError` when
    there is no decision: `InvalidKey { len, max }` for keys over 512 bytes,
    `ClockOutOfRange`, `Unsupported`, `CorruptState`, `Unavailable`,
    `CommandFailed`.
  - **Own namespace.** GCRA buckets are their own namespace. On Redis they sit
    under a reserved binary prefix that no `&str` key can produce; on memory
    they sit in a separate map. No byte-API call can read, overwrite, delete or
    invalidate a bucket, and buckets refill on their own (there is no reset).
  - **Time.** Redis decides atomically in one Lua script using the server's
    `TIME`, so every instance shares one clock. The memory backend and the
    Redis fallback read the limiter's `aster_forge_utils::time::Clock` after
    taking their lock. All
    values stay below 2^53, and a differential test checks the script against
    the Rust arithmetic exactly.
  - **Bounded state.** Redis keys expire at an absolute deadline of
    `ceil(TAT/1000) + 1` ms (`PEXPIREAT`): never before the TAT and at most
    2 ms after it. Memory keeps at most `DEFAULT_GCRA_BUCKET_CAPACITY`
    (262,144) live buckets per store (`with_gcra_capacity`) and never evicts a
    live one, since that would hand out a fresh budget. A new bucket beyond the
    cap is `Refused { reason: CapacityExhausted }`, logged and counted.
  - **Outage.** While Redis is unavailable, the caller's explicit
    `GcraFallback` applies. `Local` (recommended) decides with this instance's
    bucket, reported as `GcraSource::LocalFallback`, with a warning each time;
    the documented worst case is `N × B` across `N` instances. `Refuse` returns
    `Unavailable`. A command error never falls back.

  Migration:
  - `CacheBackend` implementors and wrappers add `check_gcra_support` and
    `gcra_acquire`: forward both, or return `GcraStartupError::Unsupported`
    and `GcraError::Unsupported`. There is no default implementation.
  - Products that use GCRA add `redis_eviction` to their `[rate_limit]`
    configuration (or keep the default) and build one `GcraLimiter` at
    startup. Their Redis must be 5.0 or later, its cache user must be allowed
    to run `INFO`, and, under the default, it must not evict. Products that
    share one evicting Redis between the cache and security limits must now
    choose explicitly.
  - Products replace their own rate-limit tier type with `GcraLimitConfig`;
    the TOML shape (`seconds_per_request`, `burst_size`) is unchanged.
  - `aster_forge_middleware` takes a `GcraLimitConfig` where it took
    `seconds_per_request, burst_size`: `rate_limit_quota(limit)`,
    `NormalizedStringRateLimiter::{new, with_clock}`,
    `build_ip_rate_limit_config{,_with_rejection_response}` and the Axum
    `IpRateLimitConfig::{new, with_clock}`. It re-exports the type and now
    depends on `aster_forge_cache` with no backend enabled. (#189, #206)
- **Every cache degradation is counted (breaking)** — the cache reports each
  runtime degradation to `CacheMetricsRecorder::record(CacheEvent)` from where
  it happens: `RedisCircuitOpened { reason: Unavailable | Timeout }` once per
  outage, `RedisCircuitClosed` once per recovery, `RedisCommandFailed
  { operation }` for every command error, `StartupFellBackToMemory` when
  `FallbackToMemory` builds a memory cache, and `Gcra(GcraEvent)`. The
  fallback circuit gains a probing state: recovery after the cooldown used to
  find the circuit already cleared and was neither logged nor counted. Every
  opening starts a new epoch, so a late success for a request sent before the
  outage no longer closes the circuit early.
  `aster_forge_metrics::CacheClientMetrics` (feature `cache`, a new same-layer
  dependency on `aster_forge_cache`) records them under `aster.cache.*`.

  Migration:
  - Every cache constructor (`create_cache`,
    `MemoryCache::new`, `RedisCache::new`, `RedisCache::from_credentials`)
    takes a `CacheMetrics`: `CacheMetrics::new(Arc::new(
    CacheClientMetrics::new(&provider)?))`, your own recorder, or
    `CacheMetrics::disabled()` as an explicit choice. A custom recorder
    implements `record(CacheEvent)`. (#205)

- **`ReverseDns` identifiers** — `aster_forge_utils::reverse_dns::ReverseDns` is the one
  reverse-DNS identifier type (`com.astercosm.forge.audit`): at least 2 segments, each starting
  with a lowercase ASCII letter, containing only `[a-z0-9_-]`, not ending with `-`, at most 63
  bytes; at most 128 bytes in total. `ReverseDns::new` is a `const fn` (an invalid literal in a
  `const` item fails to compile) and `ReverseDns::parse` validates runtime values; there is no
  unvalidated constructor. `ReverseDnsError` names the rule and segment and never contains the
  input. `segments()`, `is_within(&namespace)` (whole-segment prefix) and `Display` are provided;
  the `serde` feature (de)serializes it as a string and validates on deserialize. (#184)
- **`ForgeStore` and `ForgeReady`: verified store construction (breaking: the shared table
  check, also behind `RuntimeLeaseDbStore`'s schema check, now rejects a same-named view)** —
  `aster_forge_db::schema::verify(&db, Vec<TableSpec>)` checks every table and column (read from
  the entities with `TableSpec::of::<E>()`; specs of one table merged and read once) on `db`,
  reports every gap in one `SchemaOutdated` in check order, and is the only constructor of
  `ForgeReady`, which is always for the pool that was checked. `ForgeStore { const DOMAIN: ReverseDns; type Config; fn tables();
  fn assemble(Verified<Self>, Config) }` provides a synchronous `connect_with(&ready, config)`
  (and `connect(&ready)` for `Config = ()`; required inputs are construction arguments, so a store
  never exists half-configured) that checks in memory that
  the store's tables are in the verified set, without a query, and fails with `StoreNotReady`
  naming the store, its domain and what is missing; `Verified<S>` and `ForgeReady` have private
  constructors, so no store method needs to check the schema. `SchemaPreflight::new(&db)
  .require::<S>()….run()` returns a `ForgeReady` for runtime-only consumers; requiring a store
  twice is `SchemaPreflightError::DuplicateStore`, raised before any catalog query. Catalog
  errors keep driver text out of the message. The table check rejects a same-named view on every
  backend (`PostgreSQL` checks the relation kind and accepts partitioned tables, `MySQL` requires
  `BASE TABLE`, `SQLite` follows `temp`, `main`, then attach order) and reports it as the new
  `SchemaGap::NotATable` (a shadowing object, not a missing migration); `SQLite` generated
  columns count as columns. The catalog helpers are no longer feature-gated. Existing stores move to `ForgeStore` with the RFC 0001 table moves;
  until then the `forge_schema` test lists their tables as `TODO(RFC-0001)` exceptions. (#185)
- **Canonical usernames and login identifiers** — `aster_forge_validation`
  gains `username::{UsernamePolicy, Username}` and `login::LoginIdentifier`.
  A `Username` holds one value: trimmed, checked against the product's
  `const` policy (`UsernamePolicy::ASCII_4_TO_16` is the rule both products
  share) and ASCII-lowercased, so usernames are case-insensitive by
  construction. `derive` and `with_suffix` build candidates for provisioned
  accounts. `LoginIdentifier::parse(input, &policy)` reads an email when the
  input contains `@`, otherwise a username, and `canonical()` is the one key
  account lookup and login backoff share. (#157)

- **One credential-verification entry point** — `aster_forge_auth`'s new
  `credentials` feature (no JWT needed) adds
  `CredentialVerifier::verify(attempt, lookup)`, the single path for every
  local password check (web login, Yggdrasil `authenticate`, WebDAV Basic
  auth, password linking). The order is fixed by the API: the identifier is
  parsed by the verifier's `IdentifierParser`, a `LoginIdentifier` under the
  product's `UsernamePolicy` or an `ExactIdentifier` (#379); empty,
  oversized or unparsable identifiers are rejected at once, touching no
  bucket, lookup or hash, since no account can match them; the login backoff
  of the parsed identifier and source is checked (refused attempts do no
  lookup, no hash and are not recorded); the product's lookup runs; one queued
  hash permit verifies the password against the account's hash, or against a
  dummy hash made with the same policy when there is no account, no local
  password or an unusable stored hash (the dummy runs on the same permit, so
  an unusable hash queues exactly once, like an unknown account); the backoff
  is checked again so a queued burst attempt never learns its result; and the
  account is handed back only in `CredentialOutcome::Accepted`, so account
  state is never observable without the password. Every rejection is an
  opaque `CredentialRejection` whose reason is for audit only; only `Backoff`
  is distinguishable, and unknown accounts back off the same way. A rejection
  records one failure, an acceptance a success; `needs_rehash` asks for a
  rehash after the product's state checks. `CredentialError` variants display
  fixed text and keep the lookup's error as their source. Accepted residual
  risk: a hash with older Argon2 parameters costs its own parameters, not the
  dummy's, until it is rehashed on login. (#152)
- **Exact credential identifiers for product namespaces (#379)** —
  `aster_forge_auth` (feature `login-backoff`) adds `ExactIdentifier`: an
  account name in a reverse-DNS namespace (`ReverseDns`, e.g.
  `com.astercosm.drive.webdav`) kept exactly as given, never trimmed,
  case-folded or Unicode-normalized, so `WebDAV` accounts such as `My.Dav` or
  `dav@host` are no longer parsed as usernames or email addresses.
  `ExactIdentifier::new(namespace, value)` refuses an empty value, one over
  `MAX_EXACT_IDENTIFIER_BYTES` (255) bytes, control characters and invisible
  format characters (Cf) with a `ValidationError` for the `identifier` field;
  products check stricter rules first. `Debug` shows the namespace, never the
  value. Its bucket hashes a kind tag, the namespace and the value, so the
  same value in two namespaces, or equal to a username, never shares a
  bucket. The verifier and backoff changes that accept it are under
  "Changed".

- **Validated master keys and purpose-bound secret sealing (breaking for
  deployments with weak keys)** — `aster_forge_crypto`'s new `master-key`
  feature adds `MasterKey`, the one validation rule for secret-envelope master
  keys: 32–1024 bytes of printable ASCII, no surrounding whitespace, at least
  8 distinct characters. Keys are never trimmed, so existing envelopes stay
  readable; `Debug`/`Display` are redacted and the key is zeroed on drop.
  `MasterKey::new` returns its own `MasterKeyProblem`, whose message names the
  fix and never the key, so `CryptoError` keeps the same variants whatever
  features are enabled. Products validate at startup and refuse to start on
  any problem; there is no warn-and-continue mode. `MasterKey::generate()`
  makes 32 random bytes as hex, and `derive_subkey(label)` derives
  independent HKDF-SHA256 subkeys. `secret-envelope` now includes
  `master-key` and adds `SecretSealer`, which binds a key to one
  `SecretContext` (another context's sealer cannot open its envelopes, even
  through the previous key) and can fall back to the key from before a
  rotation for opening (`OpenedSecret::needs_reseal`). The envelope format is
  unchanged: frozen envelopes written by the earlier `encrypt_secret` for
  AsterDrive's MFA and storage-credential contexts and AsterYggdrasil#102's
  signature key are tested to open. (#145)

  **Upgrade notes.** A deployment whose key is shorter than 32 bytes, has
  surrounding whitespace, has fewer than 8 distinct characters or contains
  non-printable-ASCII characters refuses to start once its product adopts
  `MasterKey`, with an error naming the problem. Keys the products generated
  themselves (64 hex characters) are unaffected. AsterDrive's
  storage-credential wrapper trimmed its key, so removing the whitespace from
  the configuration keeps those envelopes readable; its MFA wrapper did not
  trim and had no length check, so MFA secrets sealed with a padded or short
  key cannot be opened by any `SecretSealer`. They stay recoverable: migrate
  them with `decrypt_secret` and the old key bytes, then seal them again under
  a valid key (or have users enroll MFA again).

- **Generated secrets written back to `config.toml`** —
  `aster_forge_config`'s new `generated-secrets` feature adds
  `ensure_generated_secrets`, which fills missing (absent or empty) secrets
  into the product's static configuration and persists them atomically and
  durably in one sequence (private temporary file set to exactly `0600` on
  Unix whatever the umask, fsync, rename, directory fsync on Unix; a failed
  directory sync after writing is a `DirectorySync` error, since the new
  secrets' durability is unknown)
  under a sidecar lock held until the directory is synced, so concurrent
  starts write once and load the same value, and a start that finds the key
  already present waits on a shared lock (when a lock file exists) instead of
  using a key that is not yet durable. It keeps comments and formatting
  (`toml_edit` re-serializes the document, so this is not a byte-for-byte
  guarantee), never generates or writes back a secret supplied through its
  environment override (`report.content()` holds the file's values; products
  apply their overrides after loading it), only reads the file when nothing
  is missing (read-only mounts work), and, when it must write, refuses
  symlinks, hard-linked files, FIFOs and read-only files with typed errors.
  It logs nothing, since it runs before logging is set up (#430): what the
  operator should know (keys and file, never a value) goes into the caller's
  `aster_forge_logging::StartupNotes` (#495); the returned
  `GeneratedSecretsReport` has `content()` and `written()`.
  Known limitation: hard links are not detected on Windows, where std's link
  count is unstable. (#145)

- **Forge-owned tables in their own history (breaking)** — Forge's
  infrastructure tables carry the `aster_forge_` prefix (`aster_forge_runtime_leases`,
  `aster_forge_scheduled_tasks`, `aster_forge_mail_outbox`, `aster_forge_audit_logs`,
  `aster_forge_system_config`; indexes `idx_aster_forge_*`; every identifier
  within PostgreSQL's 63 bytes, checked by a test). The Forge migration sets
  create each in its final shape and record their entries in their own history
  table, `aster_forge_migrations` (see **Explicit, reverse-DNS-named Forge
  migration sets**). `run_product_migrations` runs them, then the product
  Migrator, under one cross-process lock, verifies the history there, and
  verifies the tables after the commit. Products no longer list Forge
  entries: `forge_migrations()` and the "last line forever" and "no dependency
  on Forge tables" rules are gone; product migrations may rely on the Forge
  tables existing, through Forge's stores and import helpers only. Before
  anything runs, the Forge history is classified (`inspect_forge_history`):
  - `Empty` runs everything;
  - `Current` runs what is pending;
  - a history with entries this build does not know fails with
    `ForgeMigrationsError::UnknownHistory`, advising an upgrade from a
    supported release line or a backup restore.
  `ForgeMigrationsPending` now lists only `not_applied`. Each table joins
  through its feature (`scheduled-task`, `mail-outbox`, `audit-log`,
  `system-config`); disabling one after it ran is refused as an unknown
  history. Forge squashes its list into a baseline at 1.0.
  Migrations are history, entities are current state:
  - Each entry is a module of `aster_forge_db_migration` with its own frozen
    DDL.
  - `aster_forge_db` has no DDL and no migration names. Its `create_*`/`drop_*`
    builders, the per-table constants and the `FORGE_*_MIGRATION` names are
    gone.
  - Every table, column and index name lives in `aster_forge_db::schema`
    (hidden; used by the entries, so a rename fails to compile).
  - A schema change is an entity change plus a new entry in the same PR. On
    all three backends a test checks that the final migrated schema equals the
    entities, plus a facade round trip; it checks final-schema consistency only
    and cannot tell a new entry from an edited shipped one, so shipped entries
    staying unchanged is a review rule until the schema snapshot gate (#169). Unit tests pin each entity's table and columns to `schema`.
  - Entities declare the column lengths and defaults of the DDL.
  - Runtime lease ids and scheduled task ids, namespaces and names compare byte for byte on MySQL
    (`utf8mb4_0900_bin`).
  - `RuntimeLeaseStoreError::SchemaOutdated` now carries an
    `aster_forge_db::schema::SchemaGap` naming the missing table or columns. It checks
    every column the store uses and names no migration.
  - A runtime-only consumer depends on `aster_forge_db` alone; CI checks that
    no table feature pulls in the migration crate or `sea-orm-migration`.
  (#139)
- **Frozen legacy builders and importers (`legacy`, to be deleted at 1.0)** —
  `aster_forge_db_migration::legacy` keeps the pre-prefix builders, names and
  constants that products' shipped migrations call, byte for byte (a test pins
  their SQL on every backend). Products change only the import path from
  `aster_forge_db::` to `aster_forge_db_migration::legacy::`. A product adopts
  the Forge tables with one product migration per legacy table:
  - `LegacyImport::{runtime_leases, scheduled_tasks, mail_outbox, audit_logs,
    system_config}()` with `.run(manager)` checks before changing anything and
    returns a typed `LegacyImportError` (`TargetMissing`, `ShapeMismatch`,
    `DuplicateKeys`, `Conflicts`; `DuplicateKeys` lists every unique key the
    legacy table holds twice compared byte for byte). It copies server-side with `INSERT … SELECT` in one
    transaction, verifies the counts (else rolls back: `CountMismatch`,
    `Incomplete`), moves the PostgreSQL sequence past the copied ids (never
    below 1, so tables with only ids below 1 or none import too), keeps stored
    `AUTO_INCREMENT` ids of 0 on MySQL (a statement-scoped
    `NO_AUTO_VALUE_ON_ZERO`), drops the legacy table last, and is idempotent
    (`NoLegacyTable`, `Imported { inserted, already_present }`). Column names
    are compared as the backend compares quoted identifiers, in every check
    (the legacy table's columns, derived-column lookups): exactly on
    PostgreSQL, so a quoted case variant of an expected column is refused as
    unexpected rather than dropped with the table, and without ASCII case on
    SQLite and MySQL, so an upper-case configured name maps its lower-case
    column. A source whose name starts with `aster_forge_` (in any case, on
    every backend) is a Forge table and refused with `ForgeTable` by `run`
    and `discard` before anything changes, since dropping it would drop a
    Forge table (#287).
  - `.discard(manager)` drops short-lived state (leases, login flows, pending
    tokens) without importing it.
  The module is marked `TODO(1.0)`: it is deleted once AsterDrive (0.9.0
  or 1.0.0) and AsterYggdrasil (0.1.0) have squashed their migration
  histories.
- **SQLite migration lock** — `with_migration_lock` starts the SQLite callback
  with `BEGIN IMMEDIATE`, so a second starter waits for the write lock (up to
  the busy timeout) instead of failing to upgrade its read lock.
- **FTS tables keyed by any integer column** —
  `sqlite_fts_up_statements_with_rowid(&config, rowid_column)` uses
  `rowid_column` as the FTS `rowid` in the backfill and all three triggers
  (validated like the other identifiers), so tables keyed by another integer
  column, such as `user_profiles.user_id`, can use the builder.
  `sqlite_fts_up_statements` keeps keying by `id` and its emitted SQL is
  unchanged (shipped migrations replay it). The new builder's update trigger
  fires on any change of the key or indexed text, including a key changed
  through the `rowid` alias, and re-keys the FTS row. Search identifiers may no
  longer be all digits, and SQLite FTS names may not start with a digit
  (MySQL full-text names still may). (#146)

- **Atomic cache counter (breaking for `CacheBackend` implementors)** —
  `CacheBackend::increment(key, delta, ttl_secs) -> Option<u64>` atomically
  adds to a counter and returns the new value. The TTL applies only when the
  call creates the key (a counter's window starts at its first increment and
  is never extended); `None` uses the default TTL and `Some(0)` retains
  nothing. Values stay within `0..=i64::MAX` (`MAX_COUNTER_VALUE`): overflow,
  a non-integer value or a key of another Redis type returns `None` and leaves
  the key unchanged. Redis runs one Lua script (plain `EVAL`, returning the
  value as a string so Lua doubles cannot round it); memory uses moka's
  per-key compute. Outages and command errors count in the local fallback like
  other writes, rejected values do not. `parse_counter` reads counters back.
  The method has no default, so wrappers and test fakes must implement or
  forward it (AsterDrive's two test fakes are the only product
  implementations). The contract runs on memory and a real Redis
  (`tests/increment_contract`).
- **Login failure backoff** — `aster_forge_auth`'s new optional
  `login-backoff` feature adds `LoginBackoff`, a shared primitive for product
  login entry points (`check` / `record_failure` / `record_success`) that
  replaces the copies in AsterYggdrasil and AsterDrive. A bucket is the
  normalized identifier plus the client source (`LoginBackoffKey`; IPv6 by
  /64, IPv4-mapped IPv6 as IPv4), so one source is slowed per identifier but
  cannot lock the owner out from other sources; a success resets only its own
  source. The default `LoginBackoffPolicy` backs off 2/4/8/16/32/60 s from the
  third failure in 15 minutes. State lives in `aster_forge_cache` (memory or
  Redis): each failure is one atomic `CacheBackend::increment` of a counter for
  the current window-long epoch of an injected `Clock`, so concurrent failures
  are all counted exactly; a failure counts during its own epoch and the next,
  so a source failing at the cap stays there across windows (the next epoch is
  read too, for instances with skewed clocks). The backoff deadline is one
  key, so `check` is a single read; `retry_after` is clamped to the policy's
  maximum delay. Policies bound the threshold, the doublings and the durations
  (30 days). The backoff fails
  open on cache errors, an invalid clock or cancellation.
  `LoginBackoff::disabled()` and a no-op cache always allow. Products keep source extraction (`aster_forge_middleware::client_ip`
  with trusted proxies), ordering, what counts as a failure and 429 rendering.
  `login-backoff-redis-tests` runs the same contract against a Redis
  container. (#125)
- **Transaction side effects** — `transaction::with_effects` runs a transaction
  whose callback records side effects in a product-owned `TransactionEffects`
  collector, then applies them exactly once with the `TransactionOutcome`
  (`Committed`, `CommitOutcomeUnknown`, `RolledBack`): idempotent follow-ups such
  as cache invalidation run when the commit may have succeeded, irreversible
  ones only after a confirmed commit. Dropping the future before the
  transaction ends is logged.
  `with_effects_retry` adds bounded retries with a fresh collector per
  attempt, each finished with that attempt's outcome; an unknown commit
  outcome is never replayed.
- **Commit failure injection** — The `test-support` feature exposes
  `testing::commit_failure::fail_commit`, which makes a real SQLite or
  PostgreSQL COMMIT fail through a deferred foreign key so products can test
  their effects and error handling for an unknown commit outcome without
  changing repository signatures.
- **Deterministic interleavings for race tests** — `pause_point!("name")`
  marks a step in async production code where a race test can stop an
  operation. Without the `test-support` feature it expands to a compile-time
  name check only, so release builds contain no code and gain no dependency.
  With the feature, `testing::interleave::Scenario` arms points, spawns labelled tasks, waits until a task
  is paused at a point (`PausePoint::reached`), lets other hits through
  (`pass`) and releases the paused one, so a test can force "A reads, B writes,
  A writes" instead of relying on sleeps. `Scenario::spawn` takes a `Send`
  future; `Scenario::spawn_local` takes one that is not `Send` (an actix-web
  handler holding its `HttpRequest`) and runs it on the current `LocalSet`,
  which an actix test body already runs in. Both share the registration,
  pauses, cancellation and timeouts, and return the same `ScenarioTask`;
  `TaskTimeout` names how the task was spawned (`TaskSpawn`), so a local task
  joined outside its `LocalSet` says so (#380). Points are scoped to the
  scenario through a Tokio task-local, so parallel tests never see each
  other's points.
  The test's waits (`reached`, `join`) are bounded and fail with an error
  naming the point or task and listing the paused tasks; a paused task itself
  waits for the test. `reached` fails at once when no task is running, and
  `join` tells completion, cancellation (`TaskCancelled`) and panics
  (`TaskPanicked` with the message) apart. Composes with `fail_commit` for
  "unknown commit outcome, then a concurrent write" scenarios.
- **Release builds refuse `test-support`** — `aster_forge_db` now has a
  build script that fails any build whose Cargo `PROFILE` is `release` (the
  `release` and `bench` profiles and every profile inheriting from `release`)
  while `test-support` is enabled, directly or through
  `database-container-tests`. A product that enables the feature in normal
  `[dependencies]` instead of `[dev-dependencies]` would otherwise ship live
  pause points and commit-failure injection through feature unification. The
  error names the feature and points at
  `cargo tree -e features -i aster_forge_db`. Release-profile test runs set
  the test-only escape hatch `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`
  (exactly `1`; changing it reruns the check). Dev-derived profiles are not
  guarded; aster-automation's dependency-graph guard covers them.
- **Read snapshots** — `transaction::with_read_snapshot` runs several reads against one committed
  snapshot
  (`REPEATABLE READ READ ONLY` on PostgreSQL/MySQL, a WAL read transaction on
  SQLite) and always releases it with a rollback.
- **Backend-aware row locking** — `lock::LockingSelect` (`one_for_update`,
  `all_for_update`) applies `FOR UPDATE` on PostgreSQL/MySQL
  and relies on the single-connection SQLite writer otherwise.
- **Prometheus scrape Basic auth** — `aster_forge_middleware` gains a
  `metrics-auth` feature with `actix::metrics_auth::MetricsBasicAuth` and
  `MetricsBasicAuthMiddleware`, the
  complete scrape-credential mechanism previously hand-written in AsterDrive
  and AsterYggdrasil. One instance per process owns a private
  `PasswordHashRuntime`, verifies with `try_verify_password` (a saturated
  budget fails closed with a `WARN`, never queues), checks the password before
  the username, and answers every rejection with the same empty `401`,
  `WWW-Authenticate: Basic realm="<product realm>"` and `no-store`; accepted
  responses are forced to `no-store` and a disabled configuration is a
  passthrough. Parsing accepts exactly one `Authorization` header with a
  case-insensitive `Basic` scheme followed by one or more spaces, at most 8192 header bytes, 256 username
  bytes and 4096 password bytes, and rejects non-UTF-8 payloads and control
  characters. The checker is registered once per process as
  `web::Data<MetricsBasicAuth>` and the middleware reads it from app data like
  the scrape resource reads its provider; a missing registration fails closed.
  Products keep their configuration schema, realm and route wiring
  (`prometheus_resource(path).wrap(MetricsBasicAuthMiddleware)`) and delete
  their local `MetricsAuth`. The feature does not select an `aster_forge_auth` JWT
  backend; the product's dependency graph must. The Actix service template
  now validates `[observability]`, mounts the scrape route only when
  `observability.prometheus.enabled` is set and wraps it with the checker.
- **Idempotent task ensure** — `aster_forge_tasks::ensure_active_task` freezes
  the request-path contract that AsterDrive (`ensure_thumbnail_task`) and
  AsterYggdrasil (`ensure_texture_preview_task`) hand-wrote: the latest task
  for a target in `Pending`/`Processing`/`Canceling`/`Retry` yields
  `AlreadyActive` and wakes consumers, `Failed` yields `PreviouslyFailed`
  without a rebuild, and no task, `Succeeded` or `Canceled` enqueues and wakes.
  Lookup, enqueue and wakeup are injected closures over the product's own
  table; products map their status through `LifecycleTaskRecord` into
  `TaskLifecycleState`. A dedupe-key collision is reported by the enqueue
  closure as `TaskEnqueueOutcome::Deduplicated(holder)` and classified by the
  holding row, so a first-request race resolves to one `Enqueued` and one
  `AlreadyActive`; a key still held by a `Succeeded`/`Canceled` row surfaces
  as `DedupeKeyHeld` instead of a silent no-op.
- **SeaORM lint list** — `clippy.toml` disallows raw transaction
  begin/commit, `lock_exclusive` and `DbErr::sql_err`, naming the Forge
  replacement for each. The block is managed by aster-automation's shared
  clippy contract, which distributes it to products gated by their locked
  `aster_forge_db` version; raw uses opt out with
  `#[expect(clippy::disallowed_methods, reason = "...")]`. Entities never
  create tables (#177): the entity DDL builders
  (`Schema::create_{table,table_with_index,index,enum}_from_entity`,
  `Schema::create_enum_from_active_enum`, `SchemaBuilder::{register, apply}`)
  are disallowed as well, gated by `aster_forge_db_migration`, so a table, in
  tests too, comes only from its migration entries through
  `run_product_migrations`; only the schema-equals-entity check builds entity
  DDL.

- **Runtime lease fencing** — A leader whose renewal stalls can no longer keep
  acting unchecked after another instance takes over (#124).
  - *Local deadline*: every acquisition or renewal sets a deadline on the
    monotonic clock (request sent + TTL − safety margin). Once it passes
    without a successful renewal, the supervisor cancels the workload token
    and stops the workload without waiting for the pending renewal call.
    `RuntimeLeaseConfig::safety_margin` (and
    `LeasedScheduledRuntimeConfig::lease_safety_margin`) defaults to one fifth
    of the TTL and is reduced when it would expire a healthy leader before its
    next renewal. Renewals are scheduled from the previous send, an
    acquisition that returns after its own deadline starts no workload, and
    one that returns during shutdown is released. The derived renew
    interval's one-second floor never exceeds half the TTL, and an explicit
    interval above three quarters of the TTL is replaced by half the TTL.
    Shutdown arriving while a deadline-stopped workload is stopping still
    releases the lease. Cancellation stays cooperative: the scheduled runner
    checks the token before and after claiming, a firing claimed after
    cancellation is released (keeping `next_run_at`) so the next leader can
    run it at once, but cancellation and task admission are not strictly
    exclusive; task bodies observe `group.shutdown_token()`. The scheduler
    stops reporting ready when a renewal is abandoned.
  - *Fencing token*: every acquisition increments a lease generation; renewal
    never does and release keeps it. Workloads receive a `RuntimeLeaseFence`
    (`ScheduledRuntimeTaskGroup::lease_fence()`, and as the second argument of
    the `run_runtime_lease_supervisor` / `run_leased_background_tasks` start
    closure). `RuntimeLeaseDbStore::check_fence_in(txn, &fence)` locks the
    lease row inside the caller's transaction and returns
    `RuntimeLeaseFenceError::Superseded` once another acquisition has
    happened, so destructive tasks such as blob cleanup roll back instead of
    racing the new leader. The docs state what the lease does and does not
    guarantee.
  - *Schema*: the Forge migrator creates `aster_forge_runtime_leases` with the
    64-bit `generation NOT NULL DEFAULT 0` column (see **Forge-owned tables in
    their own history**). `RuntimeLeaseDbStore` verifies the schema on first use (or through
    `verify_schema()`) and fails with
    `RuntimeLeaseStoreError::SchemaOutdated` naming the missing Forge
    migration instead of degrading. During the rollout old nodes acquire
    without bumping the generation and delete the row on release (restarting
    generations at 1), so before relying on fence checks: run the migrations,
    finish the rollout, and stop and drain leased tasks started during the
    mixed-version window, using only freshly acquired fences afterwards. An
    acquisition past its deadline is released and the supervisor backs off;
    a generation at `i64::MAX` is refused (`GenerationExhausted`) instead of
    being reissued.
- **One empty database per test on any backend in `aster_forge_test` (#365)** —
  `MysqlTestContainer::create_database(name)` returns a `MysqlTestDatabase`
  (`name`, `url`, `connect`, `cleanup`) that owns the database's lifecycle as
  `PostgresTestDatabase` does on PostgreSQL: the name is registered to the
  process before `CREATE DATABASE`, so a run that dies first leaves it to the
  next run's cleanup. The new `aster_forge_test::database::TestDatabase`
  (features `postgres` and/or `mysql`) is one handle over a file-backed SQLite
  fixture (`TestDatabase::sqlite(scope)`), or an isolated database with a
  unique name on a suite's shared PostgreSQL or MySQL container
  (`TestDatabase::postgres(&suite, prefix)`, `TestDatabase::mysql(&suite, prefix)`),
  with `url`, `connect` (a SQLite pool has one connection) and `cleanup`.
  `aster_forge_db_migration`'s migration tests and the database tests of
  `aster_forge_audit`, `aster_forge_auth`, `aster_forge_config`,
  `aster_forge_external_auth`, `aster_forge_mail`, `aster_forge_runtime` and
  `aster_forge_tasks` (#366) use it in place of their own copies.
- **`LockedOne::into_option` (#373)** — `aster_forge_db::lock::LockedOne::into_option(self)
  -> Option<Locked<'t, M>>` replaces the `match` every caller wrote for "the locked row, if
  any". It keeps the `Locked` witness; `Absent` becomes `None`, which locked nothing and is no
  witness for a clock reading. There is no `LockedOne` accessor that drops the witness: a caller
  that wants only the model writes `.into_option().map(Locked::into_row)`. Product adoption:
  replace local helpers such as AsterDrive's `db::repository::locked::found_row`.

### Removed

- **`aster_forge_db::DEFAULT_POOL_SIZE` is no longer public (breaking)** — the default pool size stays 10 for `DatabaseConfigInput::default().pool_size` and products resolving a `DatabaseConfigInput`; the constant is crate-private and the root re-export is gone. No product named it.
- **the offset pagination shape (breaking, #908)** — `aster_forge_api` no longer has
  `OffsetPage`, `LimitOffsetQuery`, `load_offset_page` or `DEFAULT_FOLDER_LIMIT`, and
  `aster_forge_db` no longer has the `pagination` module (`fetch_offset_page`). `CursorPage` is
  the one page shape (engineering-standards §3): a keyset listing stays correct under concurrent
  inserts and deletes, and offset's one consumer was Drive's folder and admin lists, which
  migrate to cursor queries at their next Forge bump. `DEFAULT_FILE_LIMIT` stays: the cursor
  file lists still use it.
- **`aster_forge_api::deserialize_nullable_patch_option` (breaking, #896)** — the
  `Option<NullablePatch<T>>` + `deserialize_with` shape was the unsafe half of the PATCH API:
  serde's `Option` path intercepted an explicit JSON `null` before `NullablePatch`'s own
  `Deserialize` ran, so a DTO field without the helper attribute silently turned "clear" into
  "keep" (AsterYggdrasil#236 lost sixteen admin PATCH fields exactly that way). The one API is
  the bare `NullablePatch<T>` field with `#[serde(default)]`: the omitted/null/value semantics
  live in the type's `Deserialize` impl, and a missing `default` fails loudly on `{}` instead
  of silently keeping the old value. Migrate `Option<NullablePatch<T>>` fields to the bare
  type and match `NullablePatch::Null` / `NullablePatch::Value` (or `is_present()`) in the
  service; re-exported from `aster_forge_api`'s root is only `NullablePatch` now.

### Changed

- **Assumed accounts keep their credentials on password reset (`aster_forge_auth`, #1013)** — a reset of an `Assumed` account keeps its passkeys, linked logins, app passwords and external identities as a `Proven` account does; `Unchecked` and awaiting-activation accounts still lose them (`ResetCredentials::{Kept, Removed}`, `ResetPreview`).
- **Requiring a password change ends a due access review (`aster_forge_auth`, #1013)** — `AdminChange::PasswordChange(PasswordChangeDue::Required)` ends a due review like `TemporaryPassword`, audited as `AccessReviewFinished` with the administrator as the actor; other session-ending changes still leave it due.
- **`SessionProofError::Restricted` carries the session's restriction (breaking, `aster_forge_auth`, #1013)** — the variant is now `Restricted(Restriction)` (`MustChangePassword` or `ReviewAccess`), so a product maps the refusal without reading the live request again. Update exhaustive matches and `Err(SessionProofError::Restricted)` patterns.
- **CI matrix batching** — When more than 20 Linux jobs are selected, up to four short stable
  jobs with the same extra MSRV requirement can share a runner. Jobs with declared services or
  Rust build caches stay separate. The test sets and commands are unchanged.
- **CI and release checks** — Each master push keeps its own template check. Rust CI and Full
  Validation share synchronized dependency inputs across each matrix and still verify the lock on
  every runner. Large plans keep their job count and coverage. Only confirmed runner shortages
  can retry a pending release after master advances; both exact-commit checks remain required.
- **`aster_forge_db_migration::MigrationLockError` classifies commit failures (breaking)** — migration commits go through `aster_forge_db::transaction::commit`; `MigrationLockError` adds `CommitRolledBack(DbError)` and `CommitOutcomeUnknown(DbError)` (the unknown outcome's operator detail says to check migration history), and commit failures no longer report `Database` (#506).
- **`LeasedScheduledRuntimeConfig::claim_ttl` returns a `Result` (breaking)** — the builder accepts one second through 366 days inclusive. Shorter TTLs return `TaskCoreError::ScheduledClaimTtlTooShort` (#506); longer ones return the new `TaskCoreError::ScheduledClaimTtlTooLong { max_secs }` rather than risking overflow on every tick. Product adoption: handle both variants in exhaustive matches and propagate construction errors at startup. The two-minute default is unchanged.
- **Client address middleware (breaking)** — Actix and Axum require one valid `Host` for HTTP/1.1, even with an absolute target. HTTP/1.0 can omit it; HTTP/2 and HTTP/3 may supply `:authority` instead. Both adapters return an empty 400 for invalid authority and an empty 500 for a missing peer. Include a valid `Host` in HTTP/1.1 test requests.
- **System configuration** — `ensure_defaults` checks newly inserted settings against stored overrides in the same transaction and rolls back on refusal. `delete_custom_in` no longer deletes a registered key whose legacy row is still marked custom. In mixed transactions lock a dependency-validated setting before other rows. Consecutive invalid Redis reload messages now warn once per subscription until a valid message arrives.
- **`MailOutboxDispatchConfig::new` returns a `Result` (breaking)** — zero `batch_size` and zero `drain_max_rounds` are refused; the fields are private and retry delays use `mark_sent_retry_delays_ms` (#506).
- **`ExternalFlows::unlink_in` and `delete_provider_in` require `HeldSession` (breaking)** — the weak `Held<'_, S>`/`AuthTxn` witnesses are no longer accepted, so forgetting `AccountStore::lock_session` is a compile error; bearer-session revocation orders by `max(rotated_at, created_at)` (#506). Product adoption: pass the held session directly to `unlink_in`. An administrator deleting a provider must pass the actor’s session proof into the transaction, lock that session, re-check product authorization, and pass the resulting `HeldSession` to `delete_provider_in`. A transaction alone is not sufficient.
- **`aster_forge_validation` rejects Unicode format characters and control characters in names (breaking)** — filenames, `DisplayText` and `PublicAssetUrl` reject Unicode Cf (including Bidi controls); `PublicAssetUrl` also rejects C0 controls and `is_public_asset_url` rejects `/\` paths (#506).
- **`aster_forge_db` transaction retry backoff is jittered** — transaction delay now uses the same exponential backoff with 50–150% jitter as connection retry (#506).
- **`aster_forge_logging` checks for an existing subscriber before installing the `log` bridge and prunes old rotated files when rotation fails** — repeated init reports `SubscriberInstalled` before `LogLoggerInstalled`; failed rotation still applies retention to files older than the current one (#506).
- **`aster_forge_config` reload payloads are bounded and lock failures keep the stronger error** — `ConfigReloadMessage::decode` refuses payloads over 1 MiB (`ReloadMessageTooLarge`), and `classify_lock_failure` preserves `change.needed`'s refusal instead of replacing it with the lock error (#506).
- **Documented contract rules** — dependency-validator upsert serialization/lock row; config reload recovery; runtime lease panic isolation and direct-store zero TTL; db statement/lock timeout responsibility (#91), `mode=rwc` rule and write-probe `role`; audit batch deadlocks on MySQL and PostgreSQL, `.audit-*.tmp` leftovers, registration-order rule; cache Redis `default_ttl = 0`, pending delete behavior and eviction counting; crypto envelope length contract/PartialEq stance/rotation bound/`MIN_MASTER_KEY_DISTINCT_BYTES` heuristic; auth O32/O41 residual notes and openidconnect Display coupling; tls `custom-provider` detection (#249); validation idna persistence contract/username bytes/copy-number normalization; utils normalized-origin predicates and `CredentialedUrl` serialization warning; middleware ASCII-only rate-limit folding; api cursors are not an authorization boundary (#506).
- **WebDAV method headers reject repeated non-list fields and combine `Timeout` lines** — a request with more than one `Depth`, `Overwrite`, `Destination`, `If` or `Lock-Token` field line now gets 400 instead of silently using the first (RFC 9110 §5.3: only list fields may repeat); `Timeout` is a `1#TimeType` list (RFC 4918 §10.7), so all its field lines are combined in received order before the first readable candidate is selected. Any non-UTF-8 `Timeout` line is still 400.
- **Dropped transaction boundaries and dropped pending effects log edge-triggered** — the first dropped boundary future or pending effects of a failure run logs WARN, repeats log DEBUG, and the next boundary that completes ends the run with INFO (process-wide `FailureEdge`). Normal, failed and rolled-back transaction paths are unchanged.
- **`aster_forge_crypto::validate_password_hash` is a Forge-internal contract** — hidden from generated docs and documented for `aster_forge_metrics`' Basic auth config validation only; its signature and behavior are unchanged.
- **`aster_forge_webdav` refuses excessive `If` groups and `DELETE Depth: 1`, and its lock refusal text is fixed** — `parse_if_header` accepts at most 1,024 tagged resource groups and returns 400 past that bound; `parse_delete_depth` rejects `Depth: 1` with 400 like `COPY` (DELETE has no one-level recursive meaning); `DavLockRefusal::Display` no longer interpolates the client-influenced lock root (the root stays available through `lock_root()` and the 423 `DAV:lock-token-submitted` href); lock-token submission uses constant-time comparison.
- **Runtime CORS pass-through responses carry `Vary: Origin`, and default security headers add `Content-Security-Policy` (`aster_forge_middleware`, breaking for Actix middleware naming)**: a public-origin `Pass` response still grants no CORS headers but tells shared caches to key on `Origin`; the new framing policy mirrors `X-Frame-Options: SAMEORIGIN` while script/style policies remain product-owned. When the product response sets `X-Frame-Options: DENY` without a CSP, the default is `frame-ancestors 'none'` so `DENY` keeps its effect; products that already set their own `Content-Security-Policy` keep it. Actix `security_headers::actix::default_headers()` now returns the dedicated `DefaultSecurityHeaders` middleware (was `actix_web::middleware::DefaultHeaders`) so it can inspect the response before choosing the CSP; callers keep using `.wrap(default_headers())`.
- **`aster_forge_webdav` adapters have one symmetric surface and PROPFIND depth policy
  (breaking)** — the Actix-only convenience wrappers that duplicated transport-neutral calls are
  removed: `gate_request_method`, `converted_headers`, `plan_http_conditionals`,
  `capability_error_response`, `method_gate_error_response` and `conditional_plan_error_response`
  (call `wire::response` / `methods::conditional` and pass the result to `into_response`;
  `converted_headers` becomes `convert_header_map`). `protocol_error_response` on Actix now
  takes `&DavProtocolError`, as Axum already did. Both adapters now also expose
  `ensure_empty_body` and `collect_bounded_body`, and both `DavPreparedBody` types have `xml()` and
  `bytes()`. `PROPFIND Depth: infinity` is governed by `DavPropfindDepthPolicy::{FiniteOnly,
  AllowInfinity}`: `parse_propfind_depth`, `DavRequestHead::parse_known_method` and the adapters'
  `request_head` take the policy, and `FiniteOnly` refuses `Depth: infinity` or an absent `Depth`
  with the new `DavProtocolErrorKind::PropfindFiniteDepth` (403 `DAV:propfind-finite-depth` XML
  via `protocol_error_response`). Product adoption: replace removed wrappers with their neutral
  counterparts composed with `into_response`, borrow the error in `protocol_error_response`, and
  pass the product's `DavPropfindDepthPolicy` to `request_head`/`parse_known_method` (add the
  `PropfindFiniteDepth` arm to exhaustive `DavProtocolErrorKind` matches). A request with more
  than one `Host` header line is refused with 400 even when the target is absolute-form (RFC 9112
  §3.2), aligning `request_origin` with the middleware.
- **The migration lock timeout is backend-neutral and bounds the PostgreSQL wait
  (`aster_forge_db_migration`, breaking)** — `MigrationLockOptions` renames
  `with_mysql_timeout_seconds` to `with_lock_timeout_seconds` and `mysql_timeout_seconds` to
  `lock_timeout_seconds` (default 300 seconds), and `MigrationLockOptionsProblem::MysqlTimeoutOutOfRange`
  becomes `LockTimeoutOutOfRange`. PostgreSQL's advisory-lock poll now waits up to the same
  timeout and returns `MigrationLockError::Timeout` instead of polling forever; MySQL and SQLite
  behave as before. Product adoption: replace the old builder/getter names and the renamed
  problem variant (`AsterDrive` calls `.with_mysql_timeout_seconds(...)` and `AsterYggdrasil`'s
  coordination test asserts `mysql_timeout_seconds()`).
- **Runtime lease renewal errors retry before the local deadline (`aster_forge_runtime`, #899)** —
  a failed `store.renew()` (a guarded transaction holding the lease row until a lock timeout or
  deadlock, a dropped connection) no longer cancels the leased workload on the first error. The
  supervisor retries every half renewal tick, capped at one second, until the local deadline; a
  successful retry resets the deadline and keeps the same acquisition, while the deadline passing
  without a successful renewal stops the workload and reacquires as before. `FencedWrite::Fenced`
  still stops the workload immediately, and the fence and local deadline semantics are unchanged.
  Renewal failures are edge-triggered in logs (first WARN, repeats DEBUG, recovery INFO).
- **Refused registration mails and a full deferred queue are reported (`aster_forge_auth`,
  feature `accounts`, #944)** — `AccountFlows::queue_registration_mail` returns
  `Result<(), RequestRefused>`: `Err(RequestRefused::WorkerStopped)` or
  `Err(RequestRefused::Full)` means the registration's mail (or a taken address's notice) was
  not queued; the registration itself committed and its answer is unchanged. A full queue is
  also no longer answered `Ok(())` by `request_password_reset` and `request_activation`: it
  returns the new `RequestRefused::Full` (answer it like `WorkerStopped`, 503), and the
  per-episode WARN now reads `account flow queue full: requests are refused`. Breaking:
  `RequestRefused` has a new variant (exhaustive matches add an arm) and
  `queue_registration_mail` returns a `Result`.
- **Dropped `#[non_exhaustive]` from product-facing enums (breaking, #915)** — `AuditLogField`
  (`aster_forge_audit`), `CredentialRejectionReason`, `ExternalAuthField`, `MfaField`,
  `CooldownField` and `VerificationField` (`aster_forge_auth`), `GcraRefusal`
  (`aster_forge_cache`), `MailOutboxField` (`aster_forge_mail`), `TaskField` and
  `ScheduledTaskField` (`aster_forge_tasks`). A variant added later is now a breaking change:
  products match these enums exhaustively, with no wildcard arm. The five signed
  `#[non_exhaustive]` enums kept are `CacheEvent`, `GcraEvent` and `RedisCircuitReason`
  (`aster_forge_cache`), `WaitBound` (`aster_forge_db`) and `HttpProxySetting`
  (`aster_forge_http`).
- `aster_forge_runtime`: component shutdown phases now run only for components that started
  (`#937`). A component without startup phases always shuts down (its resources exist from
  registration). A component with startup phases shuts down once at least one of them began
  executing; a component whose startup phases were never reached (startup cancelled earlier, or
  an earlier required phase aborted) is skipped and absent from `ShutdownReport`. A started
  component still runs its shutdown phases when only some of its startup phases ran, so its
  shutdown phases must tolerate its own later startup phases not having run. Previously every
  registered shutdown phase ran, and each component had to tolerate its startup never having
  executed (#911); components that relied on that tolerance for never-started shutdowns no
  longer receive them.
- `aster_forge_tasks`: a `BackgroundTaskComponent` whose `TaskConsumerConfig` was refused now
  spawns none of its groups (its other `.spawn` workers and consumers included). Its required
  `task_consumer_config` startup phase always fails, so the runtime never starts; with #937 a
  startup cancelled or aborted before that phase skips the unstarted component's shutdown, and
  spawning workers at registration would have left them running while its dependents shut down.
- `aster_forge_middleware`: the CORS combination `CorsAllowedOrigins::Any` +
  `allow_credentials = true` is now an invalid runtime policy (previously the middleware
  reflected every request origin with `Access-Control-Allow-Credentials: true`). Reject it
  where the policy is parsed with the new `RuntimeCorsPolicy::validate` (`InvalidPolicy`
  error), and the shared engine now refuses to grant CORS headers for it on every request
  path: the response carries no CORS grant and the error goes to the product's `map_error`
  as the new `CorsMiddlewareErrorKind::InvalidPolicy` (map it like `InvalidResponse`, a 5xx
  configuration problem). List the origins explicitly instead, or serve the wildcard without
  credentials. This is a breaking change: exhaustive `CorsMiddlewareErrorKind` matches gain
  the `InvalidPolicy` arm.
- `aster_forge_runtime`: `AsterRuntime::run()` now installs the termination signal
  listeners before startup (Unix) and returns the new `AsterRuntimeError::SignalInstall`
  when the platform refuses them (a seccomp profile, a hardened container). Previously the
  failure was logged, the runtime shut down immediately, and `run()` returned `Ok`, so an
  orchestrator saw a graceful exit with status 0 and restarted in a loop. Windows has no
  synchronous install point: registration happens in the background wait task there, and a
  registration failure is logged and triggers the stop flow, so `SignalInstall` is not a
  full startup check on Windows. Exhaustive
  `AsterRuntimeError` matches gain the `SignalInstall` arm.
- `aster_forge_mail`: `MailOutboxRetryPolicy::new(max_attempts, max_error_len)` now
  validates its attempt budget and returns `Result<Self, MailOutboxRetryPolicyError>`
  (previously a plain value): `max_attempts` below one is refused with
  `MailOutboxRetryPolicyError::NoAttempts` instead of silently turning every delivery's
  first transient failure into a terminal one, and a zero `max_error_len` is refused with
  the new `MailOutboxRetryPolicyError::NoErrorLength` instead of storing an empty
  `last_error` on every failed row. This is a breaking change: exhaustive
  `MailOutboxRetryPolicyError` matches gain the `NoErrorLength` arm.
- `aster_forge_cache`: `CacheConfig` deserialization now rejects unknown fields (the same
  strictness as the logging configuration). A misspelled `[cache]` key fails the startup and
  names the refused key instead of silently falling back to the field's default; the legacy
  `redis_url` alias is still accepted.
- `aster_forge_config`: `ConfigNotificationError::Channel(tokio::sync::broadcast::error::RecvError)`
  is replaced by the typed variants `ChannelClosed` and `ChannelLagged { skipped }` (the
  transparent passthrough wrapped a driver type that is not a Forge redacting type). The
  `Display` texts are fixed; the lagged variant reports the number of dropped notifications.
  Exhaustive `ConfigNotificationError` matches gain the two arms.
- `aster_forge_middleware`: the Actix `ClientAddressKeyExtractor` no longer falls back to a
  hardcoded English 429 body ("Too many requests, retry in Ns"). Its rejection response is
  now required at construction: `ClientAddressKeyExtractor::new(rejection_response)` replaces
  `Default` + `with_rejection_response`, with the same contract the Axum limiter already
  enforces — the builder arrives preset with `429 Too Many Requests` and `Retry-After`, the
  implementation writes the body. The `RateLimitKeyExtractor` trait documents the contract;
  implementors that relied on the default body must supply their own envelope.
- `aster_forge_metrics`: `MetricError::InvalidValue`'s `Display` no longer says "or counter
  overflow", and a product counter addition past `u64::MAX` is no longer rejected by a
  write-only per-series mirror (no snapshot ever read it). The addition goes to the
  OpenTelemetry SDK like every other one; `try_inc` still rejects closed providers, invalid
  labels and exhausted series limits.
- Upgrade `fuser` to 0.21.0 and `testcontainers` to 0.29 (with bollard 0.22), plus the
  compatible-range refresh pulled in alongside (`actix-web` 4.24, `actix-service` 2.1,
  `chrono` 0.4.46, `cookie` 0.18.4, `lettre` 0.11.26, `process-wrap` 11.1, `rand` 0.10.5,
  `redis` 1.8.5, `rustls` 0.23.49, `serde` 1.0.230, `tracing` 0.1.45, `roxmltree` 0.21.3,
  `toml_edit` 0.25.22). No Forge API changes: the one `fuser` break
  `aster_forge_cloud_files_linux` touches is `Filesystem::destroy()` taking `&self` (fuser
  0.20), and the `testcontainers` 0.29 breaks (blocking pause, copy sources, network
  attachments, the bollard 0.22 types and error variants) all fall outside the APIs
  `aster_forge_test` and the container tests use. rustls 0.23.49 deprecates
  `ClientConfig::builder()`; the two `aster_forge_tls` tests that pin the process-default
  provider behavior redis-rs relies on keep calling it under `#[expect(deprecated)]`.

- **`parse_single_string_enum_selection` drops the legacy single-item array form (breaking,
  `aster_forge_config`, #886)** — the helper only parses the plain string form (trimmed); a value
  in any other shape, `["quality"]` included, reaches the product's `parse` as-is and is refused
  with `NotAllowed` like an unknown value, so a hand-edited array row refuses at startup naming
  the key and the accepted values. `ConfigValueProblem::NotExactlyOne` existed only for that
  branch and is removed. No released product's write path ever stored the array form (writes
  serialize through the enum's `Display`), so no stored value needs migrating.

- **`flow_mail` receives the delivery's profile (breaking, `aster_forge_auth`, #887)** —
  `AccountHooks::flow_mail(mail, profile, context)` gains `profile: Option<&Self::Profile>`:
  the profile row `lock_profile_in` locked for a deferred delivery's admission — a password
  reset or activation link mailed again (a registration's activation mail arrives the same
  way), or a taken-address notice — handed to the product at compose time, so a mail can greet
  by the profile's display name and name the envelope `To` accordingly (`to_name` through
  `MailOutboxDelivery` → `Mailbox::new`; lettre encodes the header). Mails composed outside a
  delivery that locks a profile — an email change's link and notices, the notices of changes, a
  sign-in's email code, the external mail step, its linked notice, an invitation — pass `None`,
  and the product falls back to the username. Implementations add the parameter; the hook stays
  synchronous and transaction-free.

- **Create a disabled account in one transaction (breaking, `aster_forge_auth`, #883)** —
  `NewAccount` gains `status: AccountStatus`. `AccountFlows::create_account_in` inserts the
  account with that status through `lifecycle::next` and `Write::Create`; a disabled account
  no longer has to be created active and disabled by a second update. Registrations, invitations
  and provider-created accounts still pass `AccountStatus::Active`. Existing `NewAccount`
  callers add `status`; no second creation entry point or compatibility shim is added.

- **`TotpImport::check` runs in the upgrade preflight (breaking, `aster_forge_auth`, #880)** —
  - `check(&PreflightConnection, &AccountImport, &[ImportedTotp]) -> Result<TotpImportCheck,
    TotpImportError>` replaces `check(&SchemaManager, &[ImportedTotp]) ->
    Result<Option<TotpImportReport>, TotpImportError>`.
    `TotpImportCheck::{AlreadyImported, Importable, Refused(TotpRefusals)}`: `None` is
    `AlreadyImported`, and `TotpImportReport::is_importable` is no longer public.
  - It needs no Forge table: until the account import moved the legacy users, an account exists
    when they have its id. `run` is unchanged, and still judges every record itself.
  - `TotpRefusals` implements `RefusedCheck`, and `TotpImportError` converts into
    `PreflightError`. `TotpImportError` gains `LegacyUsers(AccountImportError)`.
- **`AccountImport::check` runs in the upgrade preflight (breaking, `aster_forge_auth`, #875)** —
  - `check(&PreflightConnection) -> Result<AccountImportCheck, AccountImportError>` replaces
    `check(&SchemaManager) -> Result<Option<ImportReport>, AccountImportError>`.
    `AccountImportCheck::{AlreadyMoved, Importable(ImportReport), Refused(ImportRefusals)}`:
    `None` is `AlreadyMoved`, and a report that refuses values is now `Refused`, so
    `ImportReport::is_importable` is no longer public.
  - `ImportRefusals` implements `RefusedCheck`, so a product pushes it into its
    `PreflightRefusal`; `import_report()` gives the whole `ImportReport`, which a command line
    prints. `AccountImportError` converts into `PreflightError`. `run` and `fix` are unchanged.
  - `PreflightConnection` (`aster_forge_db_migration`) gains `query_one`, `has_table` and
    `has_column`, and `new(&SchemaManager)` for a check outside a run, such as a command line's.

- **An address refused for its structure says which rule it broke (breaking, `aster_forge_mail`,
  `aster_forge_validation`, #873)** —
  - `validate_email` and `NormalizedEmail::parse` give each structure rule its own message (exactly
    one `@`, an empty local part, an empty domain, a domain without a dot, an empty domain label,
    and for `parse` a domain UTS46 refuses) instead of `invalid email format` for all. The kind
    stays `Malformed`, and no message holds the address.
  - `MailConfigProblem::InvalidEmail` holds the `ValidationError` instead of its
    `ValidationErrorKind`, and its `Display` is that error's message. `MailConfigProblem` and
    `MailConfigError` are no longer `Copy`. A caller that read the kind calls `error.kind()`.

- **Upgrade refusals move to the preflight (breaking, `aster_forge_db_migration`, #874)** —
  - `ForgeMigrationsErrorKind` has a fourth kind, `RefusedData` (`refused_data`), for
    `PreflightRefused`: nothing changed, and the rows to fix are only in `operator_detail()`. A
    product that matches the kinds adds the arm (AsterYggdrasil's `src/db/runtime.rs:114`
    `migration_error`); AsterDrive does not match them.
  - `ForgeMigrationsError` has the variants `PreflightRefused(PreflightRefusal)`,
    `Preflight(DriverError)` and `PreflightUnfit(Box<dyn Error + Send + Sync>)`.
  - `NameKeyColumns::check(&PreflightConnection) -> Result<Option<NameKeyRefusal>,
    NameKeyColumnsError>` replaces `check(&SchemaManager) -> Result<(), NameKeyColumnsError>`:
    it runs in the preflight, and the collisions are its `Some` answer. `NameKeyColumnsError::
    Refused { collisions }` becomes `Refused(NameKeyRefusal)` (`fill`'s refusal), whose
    `collisions` field is the same list; `NameKeyRefusal` implements `RefusedCheck`.
  - `MigrationLockOptions` no longer derives `PartialEq` and `Eq`: it holds the preflight's
    function pointer, whose comparison is meaningless. Compare its getters instead.

- **`wire_enum!` borrows its wire string: `as_str(&self) -> &str` and `Display`, and no
  `From<Enum> for String` (breaking, `aster_forge_macros`, #867)** — a known variant gives its
  value, `Unknown(value)` gives `value` as it came; `as_str` takes the enum's visibility, and
  `Display` writes it. `Serialize` is written from `as_str` instead of serde's `into = "String"`,
  which cloned the value first; the JSON is unchanged, and `Deserialize` still goes through
  `From<String>`. `From<Enum> for String` is removed, as `as_str` and `to_string()` cover it:
  replace `String::from(x.clone())` with `x.as_str()` (or `x.to_string()` for an owned string),
  and a hand-written `Display` that did so with nothing. AsterACME is the only consumer
  (alpha.1); its call sites change when it bumps.

- **Confirming an email change to the account's own address proves it instead of reporting a
  change (breaking, `aster_forge_auth::flows`, #865)** — new variant
  `EmailChangeConfirmation::Proven` and new audit event `AccountEvent::ProvenByEmailChange`
  (`proven_by_email_change`). A product proves an unproven address (AsterYggdrasil's first
  administrator, assumed after setup) by asking for an email change to that same address; when
  `confirm_email_change` finds the link's address is the account's current one, it answers
  `Proven`, writes the proof (nothing pending, the address proven now), clears the change's
  allowance, spends the link and audits `ProvenByEmailChange`, with no `FlowMail::EmailChanged`
  notice and no `EmailChanged` audit. Before, it answered `Changed`, audited `EmailChanged` and
  mailed the "your address was changed" notice to the same address. A link for another address
  still answers `Changed` with its audit and notice; the link checks, single use, the session
  requirement and the locks are unchanged. The new variants break exhaustive matches on
  `EmailChangeConfirmation` and `AccountEvent`.

- **`DatabaseOpen::open` refuses TiDB as TiDB (breaking, `aster_forge_db`, #863)** — new
  variant `UnsupportedServer::TiDb`, refused as `ServerProblem::Unsupported { server:
  UnsupportedServer::TiDb, minimum }` at any version, the same shape as `MariaDb`. TiDB is known
  by the `-TiDB-` its `VERSION()` carries (`8.0.11-TiDB-v8.5.3-serverless`). Before, a self-hosted
  TiDB failed the server query with a driver error (it has no `@@log_bin`, read since #799), and
  before #799 its leading `8.0.11` was refused as a `MySQL` too old. The version and the binary log settings are now read
  in two statements, the second only for a server the first accepts. The `Unsupported` message
  now reads "…which Forge does not support: use MySQL 8.0.19 or later, or PostgreSQL" (no
  `#174`). There is no compatibility path for TiDB. A new variant breaks exhaustive matches on
  `UnsupportedServer`.

- **Changing your own password asks for what a confirmation would, in one request, instead of a
  recent sign-in (breaking, `aster_forge_auth::flows`, #861)** — `AccountFlows::change_password`
  locks the session with `Recency::Any`. The live session counts as one factor, as in
  `AccountStore::reverify`: an account without a second factor proves the other with the current
  password (the product's `CredentialVerifier`, with the sign-in backoff, as before); an account
  with an active TOTP (feature `mfa`) also gives its second factor in the same request, a TOTP
  code or a passkey with user verification (what `reverify` takes; no recovery code). New fields
  of `PasswordChangeRequest` (feature `mfa`): `second_factor: Option<ReverifyInput>` and
  `budget: &SecondFactorBudget` (pass the budget the product's confirmations take: a code takes one
  attempt first). New answers (feature `mfa`): `PasswordChange::SecondFactorNeeded` (the account
  has TOTP and none was given, or a password or a presence-only passkey: show the code field) and
  `PasswordChange::WrongSecondFactor`; a spent budget answers `Backoff`. The factor is checked in
  a transaction of its own under the account's lock (the factor row's lock, at the `Mfa` stage),
  and the change's transaction reads again whether the account has TOTP. So a user whose sign-in
  is older than `RECENT_SIGN_IN` fills in one form, with no "confirm it's you" first, and a
  session restricted to a password change (a temporary password, an administrator's
  requirement), which can't confirm in place, can now change it at any age. The unlocked recency
  check before the password check is gone, so a session's wrong passwords are counted by the
  sign-in backoff (as a sign-in's are). `SignInAgain` now means only that the session ended, the
  account may no longer sign in, or its password or sessions changed meanwhile. The change
  records no sign-in: every other `Recency::Recent` action is unchanged.

- **Lock-taking code gets a clock that only reads after a lock (breaking, `aster_forge_db`,
  #849, #852)** — `aster_forge_db::clock::TxnClock` is the narrower handle inside a `Clock`: it has
  `now(&held)` and nothing else (no constructor outside the crate, no `now_unlocked`, no way to
  the `TimeSource`), and `Clock` derefs to it. `Clock::now_unlocked` stays on `Clock`. A
  function that takes a lock takes `&TxnClock`, so a reading there needs the lock's witness, and
  a helper that drops the witness (`Locked::into_row`) before the reading no longer compiles.
  `Inserted::stamp` takes `&TxnClock`, and so do Forge's own lock-taking internals in
  `aster_forge_auth`, `aster_forge_config`, `aster_forge_mail`, `aster_forge_tasks` and
  `aster_forge_audit` (the functions that are handed a clock). In a store, the reading after
  a lock is made by a function without `self` that gets `&self.clock` as `&TxnClock` (#852:
  the task queue's executor, fence and claim; the MFA store; the verification tokens and
  cooldowns; the external sign-in flows and identities; invitations), so `now_unlocked` does
  not compile there either. The store keeps its `Clock` for its unlocked readings, so the rest
  of a store method's body, and a closure that captures a `Clock`, are left to the shared CI
  guard. #852 changes no public signature. Product adoption: callers that pass `&Clock` are unaffected (deref
  coercion); a product's own lock-taking functions should take `&TxnClock` too, and a call of
  `Clock::now` written with the path (`Clock::now(&clock, &row)`) becomes
  `TxnClock::now(&clock, &row)`.

- **A task kind's attempt count is an associated constant (breaking, `aster_forge_tasks`,
  #830)** — `TaskHandler::max_attempts(&self)` is replaced by `const MAX_ATTEMPTS: NonZeroU32`
  (default one), next to `LANE`, so a product that shows "attempt 2 of 3" beside a stored task
  reads `K::MAX_ATTEMPTS` without a handler and keeps no second copy of the number. Product
  adoption: move each `fn max_attempts(&self) -> NonZeroU32 { N }` to
  `const MAX_ATTEMPTS: NonZeroU32 = N;` and read the constant where the count is shown
  (Yggdrasil's `texture_preview::MAX_ATTEMPTS` copy goes).

- **An activation link lives as long as the registration window (breaking, `aster_forge_auth`,
  #827)** — an activation link has no lifetime of its own any more: it lives one registration
  window (`FlowPolicy::with_registration_window`, the policy's when the link is mailed) and never
  past the account's own window end (`Account::registration_expires_at`); an account imported
  awaiting activation, which has no end, gets one window. A link mailed late in the window ends
  with it, and a window change applies to the links mailed after it. The link allowances split
  from the lifetime: `LinkAllowances::new(new_links, repeats)`, `MailPolicy::new(lifetime,
  LinkAllowances)` (was `MailPolicy::new(lifetime, new_links, repeats)`), and
  `MailPolicies.activation` is a `LinkAllowances` (was a `MailPolicy`). Product adoption:
  Yggdrasil deletes its `activation_lifetime` conversion and its fallback
  (`src/services/auth/local/flow_policy.rs`) and passes the allowances alone; every product
  wraps the reset and email-change allowances in `LinkAllowances::new`.

- **An upkeep run catches up instead of stopping at one batch (breaking, `aster_forge_tasks`,
  `aster_forge_audit`, `aster_forge_mail`, `aster_forge_auth`, #820)** — every domain's
  deleting upkeep step goes through the new `UpkeepSteps::drain`: it calls again (at most
  10,000 rows a call) while a call deletes anything, and stops at a call that deletes nothing or
  once the run's draining steps have taken the run's time budget (60 seconds, the shortest
  upkeep interval). A call short of its limit is no sign of being caught up: the stores skip
  rows another transaction holds (`SKIP LOCKED`, left for a later run), and one held at the head
  of a selection ends a call short while rows past it are left. Once caught up, a step costs one
  empty selection a run. The budget is checked between
  calls and every step makes its first call, so a run takes at most the budget, the call that
  overshoots it and one call of each later step. A step the budget ended says so in the run's
  summary, and the next run goes on; a failing call's WARN carries the rows its step deleted
  before it. Before, each step deleted at most 10,000 rows a run, so a site writing more than
  that an interval never caught up. Each table drains on its own: ended sessions and expired
  pending sign-ins are two steps, and unactivated registrations count only the names they
  freed (their placeholders are reported apart). `DELETE_BATCH` (256 rows a transaction) and `KeyOrdered` are unchanged.
  `UPKEEP_BATCH` is exported only with `test-support` (no product names it).
- **A scheduled task's body stops with its runtime (`aster_forge_tasks`, #820)** — on a shutdown
  or a lost lease, the runner drops the running body at its next await and releases the claim,
  so the next leader runs the firing again; what the body committed stays, and the stopped run
  is not recorded. Before, the body ran on until it finished, past the shutdown grace for a long
  one, and beside the next leader after a lost lease.
- **One typed page size owns the clamp: `PageLimit` (breaking, `aster_forge_api`,
  `aster_forge_audit`, `aster_forge_auth`, `aster_forge_config`, `aster_forge_tasks`, #818)** —
  `aster_forge_api::PageLimit` is a cursor page's size, at least 1 and at most the endpoint's
  maximum; `PageLimit::new(requested, max)` is its one constructor.
  - `LimitQuery::limit_or(default, max)` and `LimitQuery::limit()` return `PageLimit` (were
    `u64`); the default is now clamped too. The query still deserializes `limit` as an integer,
    so the OpenAPI parameter is unchanged. A `max` of 0 counts as 1: `limit_or(d, 0)` with a
    requested limit used to panic (`u64::clamp(1, 0)`) and now gives 1.
  - `CursorPage::from_overfetch` takes `PageLimit` (was `NonZeroU64`). `PageLimit::overfetch()`
    is the rows to read (one more than the page), and `at_most(max)` cuts it to a store's own
    ceiling.
  - The stores' cursor listings take `PageLimit` (were `u64`): `AuditLogQuery::limit`,
    `AccountPageQuery::limit`, `AccountStore::page_deleted` and `invitation_page`,
    `ExternalIdentityStore::list_for_account`, `SystemConfigStore::list_page`,
    `ScheduledTaskDbStore::events` and `TaskQueue::list`. Each still cuts to its ceiling.
    `SYSTEM_CONFIG_PAGE_MAX_LIMIT` is a `u64`. `TaskQueue::list` now reports the page size it
    used, after the 1,000 ceiling (it reported the requested size).
  - Product adoption: build the page size once at the handler, `query.limit_or(default, max)`,
    and pass it down. A repository's `NonZeroU64::new(limit.clamp(1, max)).unwrap_or(..)` and
    `limit.get().saturating_add(1)` become `limit` and `limit.overfetch()`.
- **A failing scheduled task carries its severity (breaking, `aster_forge_tasks`, #817)** — a
  run that finds the system degraded returns the new `ScheduledRunOutcome::Degraded { code, text }`:
  it counts as a failure as `Failed` does, and `ScheduledHealth::Failing` now has a `severity`
  field (`ScheduledSeverity::{Degraded, Failed}`, the last run's), which `statuses()` returns. A
  failure run whose first run was degraded starts with the new `ScheduledRunEvent::Degraded`
  event. The severity is stored in the scheduled task migration's new `failure_severity` column
  (the entry is unreleased, so it is edited in place). Product adoption: a health check returns
  `Degraded` instead of `Failed` with an agreed code (Yggdrasil's `SYSTEM_DEGRADED` /
  `SYSTEM_UNHEALTHY` go), and a reader matches `ScheduledHealth::Failing { severity, .. }` instead
  of comparing `last_error_code`; matches on `ScheduledHealth::Failing { since, consecutive }`
  add `..`, and matches on `ScheduledRunOutcome` / `ScheduledRunEvent` add the `Degraded` arm.
  Code that builds a `ScheduledHealth::Failing { .. }` directly (in practice, tests) now supplies
  `severity`.

- **The client-address middleware supports TCP listeners only, and says so** — a Unix-socket
  listener gives no connection peer, so every request is refused with a 500 (unchanged); the
  ERROR now reads `no connection peer: Unix-socket listeners are not supported; listen on TCP
  (axum: into_make_service_with_connect_info)`, and the crate docs state the limit.
- **The workspace denies the #688 lints, and aster-automation is pinned to v0.1.8 (#688)** —
  `[workspace.lints.clippy]` denies `arithmetic_side_effects`, `indexing_slicing` and
  `string_slice` (the aster-automation lint floor), and `map_err_ignore`,
  `wildcard_enum_match_arm`, `future_not_send`, `let_underscore_must_use`,
  `significant_drop_in_scrutinee`, `iter_over_hash_type`, `let_underscore_future`,
  `unused_result_ok` and `exit`. Every crate's `cfg_attr(not(test), deny(...))` list is the same
  panic list (the per-crate `indexing_slicing` in `aster_forge_auth` and `allow_attributes` in
  `aster_forge_webdav` are now workspace lints). Every aster-automation caller is pinned to the
  v0.1.8 commit (it carries v0.1.7's floor and the clippy contract `clippy.toml` already
  matches), and `validate-repository` checks the floor (`workspaceLintFloor`).
- **The external sign-in's flow cleanup skips held rows, and its identity deletes lock in key
  order (`aster_forge_auth`, #543)** — `ExternalStores::delete_expired_flows` deletes the expired
  login flows, then the pending flows, through `aster_forge_db::retention::delete_in_batches`
  (`lock::KeyOrdered` with `skip_locked` and the recheck `expires_at <= now`): a flow a sign-in
  step or another cleanup holds is left for the next run instead of waited for. Deleting a
  provider's identities and an account's identities goes one primary key at a time in key order,
  so the two never deadlock over the same rows.
  Consuming a login or pending flow, extending a pending flow, unlinking an identity and recording
  a sign-in are one-row writes under the lock their step already holds.

- **`ExternalIdentityStore::unlink_in` answers `Unlink` (breaking, `aster_forge_auth`, #687)** —
  it returns `Unlink::Unlinked` or `Unlink::NotLinked` (unknown, another account's, already
  unlinked) instead of a `bool`; a product answering "not found" for an identity the account does
  not have matches `NotLinked`.

- **A deletion's purge is Forge's (breaking, `aster_forge_auth`, #706)** — `AccountFlows::new`
  takes the product's `TaskQueue` (where a deletion queues `AccountPurge`), `AccountHooks` gains
  `type PurgeEffects`, `purge_effects` and `purge_deleted_in`, and `account_deleted_in` no longer
  queues the product's purge task (it only closes public access). `AccountStore::lock_deleted` and
  `DeletedLock` are crate-private: the purge is Forge's, and no product locks a deleted account
  for it any more. `FlowError::Tasks` is
  the task queue's error when queuing the purge fails. The `accounts` feature now enables
  `aster_forge_tasks/store`. A product's queued legacy purge rows keep their own kind: Yggdrasil's
  adoption rewrites `account_purge` to `com.astercosm.forge.auth.account_purge` in its own
  migration before Forge's task import runs (or drains them first).
- **An accepted password hands out its account only through the admission, which replaces an
  outdated hash (breaking, `aster_forge_auth`, #801)** — `CredentialVerifier::admit(accepted,
  &store)` is the one way from a `VerifiedCredential` to its account; the credential itself is
  opaque (no `account()`), so a product that skips the admission has no account to use. The
  store decides first (`LoginStore::refusal`, a `Send` future, with every check the product
  adds), and a refusal returns `Admission::Refused` with nothing hashed or written, so a refused
  account's right password costs what a wrong one does. An admitted login whose stored hash is
  outdated has the password that verified hashed again and stored, fenced on the hash the lookup
  read (`LoginStore::replace_hash`), then comes back as `Admission::Admitted(Admitted)`; a failed
  upgrade is logged at WARN (its kind only) and the login is admitted all the same, the next one
  retrying. The credential keeps the submitted password in `Zeroizing` only when a rehash is
  due; the product never passes it again. `AccountStore` implements `LoginStore<LoginAccount>`
  with the locked sign-in's own rule (the lifecycle's `Event::SignIn`), read without the lock:
  since `find_login_in` finds only accounts that may sign in, the refusal a login meets is
  `Reason::AccessReviewInProgress`; `lock_first_factor` decides again under the lock. A password
  first factor comes only from an admitted login: `FirstFactor::password(&Admitted)`.
  - Removed: `VerifiedCredential::{account, identifier, into_account, needs_rehash}`,
    `AccountStore::rehash` and `accounts::Rehash`. The password hash runtime's blocking jobs
    hold their copy of the password in `Zeroizing` (feature `password` now enables `zeroize`).
  - Adoption: put the product's own checks in a `LoginStore` (wrap `AccountStore` for Forge's
    accounts; a table of the product's own, such as AsterDrive's `WebDAV` accounts, implements
    it directly, `replace_hash` as a conditional update on the old hash), then call
    `verifier.admit(accepted, &store).await?` and use `Admitted::into_account()` or
    `FirstFactor::password(&admitted)`. Map `Admission::Refused` by its `Reason`:
    `AccessReviewInProgress` keeps the access review's prompt (finish the review in the reset's
    session, or reset again), as `SignInLock::AccessReviewInProgress` does; the others answer as
    a wrong password does. Delete the product's own rehash calls.

- **Forge's write transactions run at `READ COMMITTED` on `MySQL` and `PostgreSQL`, set explicitly
  (breaking, `aster_forge_db`, #799)** — `begin_write`, and so every boundary
  (`with_transaction`, `with_transaction_effects` and both retrying runners), begins a top-level
  `MySQL` or `PostgreSQL` transaction at `READ COMMITTED`, whatever the server's, the role's or
  the database's default (`MySQL`'s is `REPEATABLE READ`; a `PostgreSQL` role or database with
  `default_transaction_isolation = 'repeatable read'` no longer changes it). Every statement, a
  plain `SELECT` included, reads the latest committed rows instead of a snapshot fixed at the
  transaction's first plain read. Before, a `MySQL` transaction that read anything before it
  waited for a lock could miss rows the lock's holder committed: a `lock::KeyOrdered` key read
  then left them unwritten (an identity linked during a provider deletion, a token written during
  an expired registration's removal). Product SQL inside Forge's transactions runs at this level
  too, and each write transaction sends one statement more (one round trip). `MySQL` no longer
  takes gap locks for those transactions' searches, and releases the locks of rows that fail a
  condition. Only `name_key`'s `fill` relied on gap locks, to hold inserts off on `MySQL`; the
  stopped product, which `fill` already required, now does that alone, and `KeyOrdered`'s
  `MySQL`-only caveats are gone. A savepoint keeps its outer transaction's level; `SQLite` gets no
  setting; there is no switch back. **Deployment:** with binary logging on (`log_bin`), `MySQL`
  refuses writes at `READ COMMITTED` under `binlog_format=STATEMENT`; opening the database now
  refuses such a server with the new `ServerProblem::StatementBinlog`. `ROW` (`MySQL`'s default
  since 5.7.7) and `MIXED` work. `with_read_snapshot` is unchanged.

- **The last bool returns and fields of #687's table become enums (breaking, `aster_forge_crypto`,
  `aster_forge_auth`, #687)**:
  - `OpenedSecret::sealed_with()` returns `aster_forge_crypto::SealedWith::{Current, Previous}`,
    replacing `needs_reseal()`: `Previous` (only the key from before a rotation opened it) is when
    to seal the secret again with the current key. MFA's TOTP verification reseals on it.
  - The verification store's `revoke_in` (crate-private) returns nothing: no caller read whether
    the removed token was live.
  - Link mails carry `Mailing::{New, Again}` internally (the store's issued link and plan, the
    delivery's outcome, `LinkMail` and `FlowAudit`) instead of `repeat: bool`; a `FlowAudit` of an
    event that mailed no link has none. The public predicates `LinkMail::is_repeat` and
    `FlowAudit::is_repeat` stay.
  - Product adoption: a caller of `OpenedSecret::needs_reseal()` matches `sealed_with()`; nothing
    else changes for products.

- **Revoking one session answers `Revocation` (breaking, `aster_forge_auth`, #687)** —
  `Sessions::revoke_in`, `sign_out_in` and `revoke_bearer_in` return
  `sessions::Revocation::{Revoked, NotLive}` (were `bool`). `NotLive` is what `false` meant:
  nothing written, because no live session matched (unknown, another account's, already revoked,
  or a launcher token a rotation replaced). Product adoption: match `Revocation` where the answer
  was read as a `bool` (sign out, sign out one device, a launcher's invalidate).

- **The own password change, the reset, the activation and the delivery decide in the account
  lifecycle (breaking, `aster_forge_auth`, #676 part 2)** — `accounts::lifecycle::next` decides
  four more events, and the executor writes what it decides; the flows lose their own checks.
  The flows' public API and behaviour stay, except that an activation after the account's
  registration window ended is now refused (47, #676 Q4; the upkeep removes such an account).
  - New events: `Event::ChangeOwnPassword`, `Event::ConfirmReset` (the `MailedLink` it came by,
    the new password's hash once there is one, the link's address and password sign-in as facts),
    `Event::ConfirmActivation` (its link, the address and the session version as facts) and
    `Event::Deliver` with `Delivery { PasswordReset, Activation, AddressTaken }` (whether the
    account's state takes a queued mail; the allowance, the link and the mail stay the delivery's).
  - New needs: `Need::Admits` (the product's profile and admission of the mail flow) and
    `Need::NewPasswordHash` (asked once nothing else refuses the reset, so a dead link still costs
    no hash). `lifecycle::preview(state, &event)` is the check before the lock: the locked rule,
    a `Need` counting as passing.
  - New effects: `Write::Password`, `Write::Reset`, `Allowances::Clear(Purpose)`,
    `Effects::spend_link` (the link the event came by, spent first at the link stage; one spent
    meanwhile rolls the transaction back) and `Hook::AccountRecovered(ResetCredentials)`. `Links`
    names a `Purpose` (`Links::Of(Purpose) | Links::All`, was `PasswordReset | EmailChange | All`).
    New reasons: `Reason::LinkNotValid`, `Reason::NotEligible`.
  - `ResetCredentials` moves from `flows` to `accounts::lifecycle` (the lifecycle decides it);
    `AccountHooks::account_recovered_in` takes it from there. The link a reset or an activation
    came by is an opaque `lifecycle::MailedLink` (the verification store's `FoundLink` is
    crate-private, #792).
  - `Live::reset_credentials()` is the one rule for what a reset does with the account's
    credentials: the reset decides by it, and `preview_password_reset` shows it.
  - The delivery's debug log: the outcome `no_profile` is now `not_admitted` (the product's
    profile and admission are one step), and the stage `admission` is now `profile`.
  - Adoption: products that implement `account_recovered_in` import `ResetCredentials` from
    `aster_forge_auth::accounts::lifecycle`; products that match the lifecycle's `Event`, `Need`,
    `Hook`, `Links`, `Reason`, `Write` or `Allowances` add the new variants.

- **Setting a browser session's cookies takes proof that the request's source was checked
  (breaking, `aster_forge_auth`, #829)** — `BrowserSessions::check_source` answers
  `Result<SourceChecked, BrowserRefusal>` (was `Result<(), BrowserRefusal>`), and
  `BrowserSessions::issue(checked, issued)` takes that `SourceChecked`. Only the source check makes
  one (and, since #845, an external sign-in's callback that signs the account in); it is neither `Clone` nor `Copy`, and `issue` consumes it, so the cookies are set only on a
  request whose source passed. `refresh` checks its request itself, as before. `authenticate`
  hands out no proof: a cookie session's route that sets new cookies (a password change, the
  access review's finish) calls `check_source` too. The proof says only that the source passed,
  not which credential the request carried: a client that authenticates with
  `Authorization: Bearer` gets its new pair in the response body (`IssuedSession::into_tokens`),
  and the product sets no cookie on its paths.
  - Modes: `RequestSourceMode::OptionalWhenPresent` for every step that has no session yet (the
    password and passkey sign-in, the second-factor step, the first setup, a registration, an
    invitation's acceptance) and for a cookie session's own new pair; `Required` only for a step
    of the external sign-in started from a page. A browser's cross-site `POST` names its source
    and is refused; a request that names none is not a browser's.
  - Adoption: on each route that sets a session's cookies but an external sign-in's callback
    (#845), `let checked = browser.check_source(&request, mode)?;` (`403` on the refusal), then
    `browser.issue(checked, issued)`.

- **An external sign-in's callback hands over the source proof (breaking, `aster_forge_auth`,
  #845)** — `ExternalSignIn::SignedIn` gains `checked: SourceChecked`, the proof
  `BrowserSessions::issue` takes. The callback is the provider's redirect, a top-level navigation
  from another site (a browser sends `Sec-Fetch-Site: cross-site` and no `Origin`), which
  `check_source` refuses in every mode, so since #829 a product could not set the session's cookies after an external
  sign-in. The callback's flow is the proof instead: `begin_callback` takes it only in the browser
  that started the sign-in (its `__Host-` binding cookie; on plain HTTP the cookie has no prefix,
  the deployment's choice) with the `state` of that start, once.
  Only `SignedIn` carries the proof, made once the transaction that signs the account in has
  committed; `SignInToLink`, `VerificationRequired`, `Rejected` and errors carry none.
  `SourceChecked` has exactly these two makers, and still no public constructor.
  - Adoption: the callback route calls no `check_source`; match
    `ExternalSignIn::SignedIn { first_factor, how, return_path, checked }` and pass `checked` to
    `browser.issue(checked, issued)` once the sign-in completes (drop it when a second factor is
    due: that step checks its own source). The mail step's confirmation and every mailed link are
    posted by the product's page, so their routes keep `check_source`.

- **A browser sign-in, refresh and sign-out hand the product the session's account (breaking,
  `aster_forge_auth`, #821)** — `IssuedSession` gains `account()` (the `AccountId`), `username()`
  and `restriction()`, as the lock that issued the session read them. The restriction is the one
  the access token carries: on a sign-in or a carry-over it is decided from the account, and on a
  refresh (a rotation or within the grace window) it is the session row's own.
  `BrowserSessions::issue` answers `Answered<BrowserSession>` (was `Answered<SessionId>`), and
  `BrowserRefresh::Rotated` carries a `BrowserSession` (was a `SessionId`), with `session()`,
  `account()`, `username()` and `restriction()`. The product tells the client where to go next
  and writes its audit from them, with no token and no restriction rule of its own.
  `SignOut::Revoked { account, username }` (was `Revoked`) names the account whose session it
  revoked, as the lock that revoked it read it, whichever cookie named the session (the access
  cookie, or the refresh cookie once the access token expired): the product's sign-out audit.
  - Adoption: read `answer.session()` where the `SessionId` was used; replace any
    `Sessions::live(&access_token)` made only to learn a new pair's account or restriction with
    `IssuedSession`'s or `BrowserSession`'s `account()`, `username()` and `restriction()`.

- **Registration, the owner's email change, the email-code and provider proofs and a wrong
  activation password decide in the account lifecycle (breaking, `aster_forge_auth`, #676 part
  2)** — `accounts::lifecycle::next` now decides every account flow; the flows keep no checks of
  their own.
  - New events: `Event::Register` (refused with the new `Reason::PasswordSignInOff` while password
    sign-in is off; `AccountFlows::register_in` still answers `FlowError::Disabled`),
    `Event::RequestEmailChange`, `Event::CancelEmailChange`, `Event::ConfirmEmailChange`,
    `Event::FailActivation`, `Event::CreateThroughProvider` and `Event::ProveThroughProvider`
    (feature `external`), and `Event::ProveByEmailCode` (feature `mfa`).
  - New need `Need::AdmitsNewAddress` (the product's `admits_new_address_in`). New effects:
    `Write::PendingEmail`, `Hook::AccountCreated { display_name }`; `Write::Create` names the
    standing it inserts. `Hook` takes a lifetime (still `Copy`).
  - Audit changes: `AccountEvent::ActivationFailed` is written only while the account would take
    the activation by that link (active, awaiting it with no window or one still running, the
    link to its own address: the confirmation's rule); a wrong password on a link the account
    would refuse writes nothing now (47, #676 B2 Q1). The new `AccountEvent::ProvenByEmailCode`
    (`proven_by_email_code`) is written when an email code proves an assumed address, nothing
    when it was proven (47, #676 B2 Q2).
  - `AccountFlows::email_codes_in(&pending, &context)` takes the product's context: offered for
    an assumed address, it composes the proof's audit (`AccountHooks::flow_audit`), which the
    second-factor step writes only when a code proves the address. `EmailCodeError` gains
    `Audit`, `KeyTaken` and `LifecycleMismatch`, and `MfaStoreError` converts from
    `aster_forge_audit::AuditLogStoreError` (`From`).
  - A provider's silent proof no longer proves an address awaiting activation: only the
    activation link, a reset or an administrator's activation ends that wait and its window (47,
    #676 Q4). The external sign-in refused such an account before the proof already; the rule is
    now the lifecycle's (`Reason::AwaitsActivation`).
  - The executor applies a decision at the stage a flow holds the account at when the flow's
    stage order does not fit its full run: the email change decides before its allowance and
    writes after it, the silent proof runs with the account held at the identity stage, and the
    provider's creation goes on to the provider's lock and the flow after it. Only the row's
    writes, the product's hooks and audits without a notice; anything bound to another stage is
    refused before anything is written.
  - Adoption: pass the context to `email_codes_in`; products that match the lifecycle's `Event`,
    `Need`, `Hook`, `Write`, `Reason` or `AccountEvent` add the new variants; a product that
    numbers audit actions gives `proven_by_email_code` its own.

- **Forge owns the browser session's transport (breaking, `aster_forge_auth`,
  `aster_forge_middleware`, #734, #732)** — `aster_forge_auth::browser::BrowserSessions` sets and
  reads a browser session's `<prefix>-access`, `<prefix>-refresh` (`HttpOnly`) and `<prefix>-csrf`
  (readable by the page) cookies, each living its token's remaining lifetime, a fresh CSRF token
  with every pair. `authenticate(&BrowserRequest)` answers `BrowserAuth::{Cookie, Bearer,
  Anonymous, Refused(BrowserRefusal)}`: the access cookie wins over `Authorization: Bearer`, and
  with the cookie an unsafe method passes only from a trusted source with the double-submit token
  (`BrowserRefusal::{CsrfMissing, CsrfInvalid, UntrustedSource, MalformedSource}`, answer `403`).
  `refresh` reads the refresh cookie only (a refresh token in a request body is no longer an
  entry), always after the source and token checks, and clears the cookies on a refusal.
  `sign_out` revokes the session the access cookie names or, the access token expired, the one the
  refresh cookie names (#732), and clears the cookies; `check_source` covers unsafe requests no
  session authenticates (a sign-in form). `CookieTransport` is built for each request,
  `CookieTransport::for_request(&request_origin, &public_origins, CookiePrefix::new(prefix)?)`,
  and the request reads and sets every Forge cookie with it, decided by host: a request at a
  configured public origin's host takes that origin's scheme (`PublicSiteOrigins::scheme_for`), so
  an `https` origin keeps `__Host-` and `Secure` even behind a TLS-terminating proxy outside the
  trusted list; any other request (a fresh install's too) takes its own scheme (its
  `RequestOrigin`, a trusted proxy's `X-Forwarded-Proto`); one install served over an HTTPS and a
  LAN HTTP origin gives each request its own. It is not the listener's
  `aster_forge_utils::net::Scheme`. Every Forge cookie (the external sign-in's and the pending
  sign-in's too) is named with the product's prefix, since cookies do not isolate by port; the
  source check trusts the configured public origins, or on a fresh install the request's own origin
  (the new `RequestOrigin::is`, `RequestOrigin::scheme`, `PublicSiteOrigins::contains` and
  `PublicSiteOrigins::scheme_for` in
  `aster_forge_utils`), and `BrowserSessions::new(sessions, public_origins, prefix)` replaces the
  policy struct: `BrowserRequest` carries the request's `RequestOrigin`, and the product renders
  the answers with `BrowserSessions::transport(&request)` (the CSRF cookie's name for the page:
  `BrowserSessions::csrf_cookie_name(&request)`). A `RequestOrigin` keeps the
  connection's (or trusted proxy's) scheme when the `Host` is missing or unparsable;
  `response_headers` adds `Cache-Control: no-store` (`NO_STORE`) to every response carrying them.
  Over plain HTTP the names carry no `__Host-` and the cookies no `Secure`; the CSRF checks are
  the same. The CORS middleware's same-origin pass is the new
  `RuntimeCorsPolicy::public_origins` (the product's public origins setting; with none configured
  the policy decides every request), never the request's `Host`: a DNS-rebinding page sends a
  matching `Origin` and `Host`. `RuntimeCorsConfig::request_origin` is removed; every
  `RuntimeCorsPolicy` literal gains the field.
  `aster_forge_middleware::csrf` and its Actix and Axum adapters are removed: the source
  check (`RequestSourceMode`) moved into `aster_forge_auth::browser` (`OwnOrigin` is gone), and products
  call `BrowserSessions` instead of `ensure_double_submit_token`, `ensure_request_source_allowed`
  or `CsrfConfig`. **Users sign in once after the upgrade**: the old cookie names and the refresh
  cookie's old path (`Path=/` now, which `__Host-` requires) are simply ignored.

- **Forge's retention and expiry cleanups are its upkeep's (breaking, `aster_forge_audit`,
  `aster_forge_mail`, `aster_forge_auth`, #706)** — `AuditLogStore::delete_expired`,
  `MailOutboxStore::delete_expired`, `VerificationTokenStore::delete_expired` and
  `CooldownStore::delete_expired` are now methods of crate-internal traits (`AuditLogRetention`,
  `MailOutboxRetention`, `verification::ExpiredRows`) exported only with `test-support`, for tests
  that pass their own budget; products register the domains' upkeep instead.
  `DEFAULT_MAIL_OUTBOX_RETENTION` is removed: the retention's default is the product's key
  default. `Sessions::delete_expired`, `AccountFlows::delete_unactivated` and
  `ExternalStores::delete_expired_flows` stay public until the open auth changes that touch their
  files land, then follow. `TaskQueue::purge_finished` only purges (an operator's cleanup): the
  quarantine recheck and count moved to the queue's upkeep, which runs it on every pass whatever
  the retention. With a retention reaching back before the Unix epoch (`Duration::MAX` included)
  it sends no query and returns 0; it used to bind a time out of PostgreSQL's and MySQL's range
  and fail. It deletes in transactions of at most 256 tasks (it ran its whole `limit` in one
  transaction, holding `SQLite`'s writer lock throughout); a failure keeps the batches committed
  before it.

- **The verification token store is crate-private: one way in, through the flows (breaking,
  `aster_forge_auth`, #612)**: `VerificationTokenStore`, its issue, mail, find, consume, revoke
  and delete methods, its results (`IssuedLink`, `IssuedCode`, `FoundLink`, `LinkPlan`,
  `VerificationRecord`, `PendingVerification`, `CodeVerdict`, `VerificationKind`), `LinkSecret`,
  `IssueId` and `LINK_SECRET_CHARS` leave the public API. The account flows and external sign-in
  issue, mail and consume every link and code; a product sets their policy (`CodePolicy`,
  `Lifetime`, `TokenTtl`) and keys (`TokenKeys`), and `VerificationStoreError` stays as
  `FlowError::Tokens`. The test-support read `VerificationTokenStore::list` and
  `VerificationTokenSnapshot` are removed (`test-support` keeps `CooldownStore::slots`), and the
  docs example that built links on the store directly is gone. Codes are account-subject only
  and build with `mfa` only (the email codes are their one use): the general
  `issue_code_in`/`consume_code_in`, `find_pending` and `PendingVerification` are removed, and
  `accounts` or `external` alone build links only. Product adoption: none; neither AsterDrive
  nor AsterYggdrasil calls the store.
- **Bool returns and fields with domain meaning become enums (breaking, `aster_forge_auth`, #687)**:
  - `AccountStore::rehash` returns `accounts::Rehash::{Stored, Stale}` (was `bool`). `Stale` is
    what `false` meant: nothing written, because the hash is no longer the one the login was read
    with (the password changed or was removed, the account was deleted), or the login had none.
  - `LinkDescription.email` is `external::sign_in::ReportedAddress::{None, NoOtherAccount(String),
    AnotherAccount(String)}`, replacing `email: Option<String>` with `address_has_another_account:
    bool`, whose "no address but another account" could not happen. An address that doesn't parse
    is `NoOtherAccount`: no account can have it.
  - `tools/forge-release` (outside the workspace) refuses `bool` parameters too:
    `max-fn-params-bools = 0` in its `clippy.toml` and `fn_params_excessive_bools = "warn"` in its
    `Cargo.toml`.
  - Product adoption: a `rehash` caller matches `Rehash` (or ignores it); the link page matches
    `ReportedAddress` where it read the two fields.
- **auth's public surface: test-only items out of production files, pages as `CursorPage`, enums for
  bool parameters (breaking, `aster_forge_auth`, #612, #728, #687)**:
  - Pages: `ExternalIdentityStore::list_for_account` returns
    `aster_forge_api::CursorPage<ExternalIdentity, IdentityCursor>` (`IdentityPage` removed).
    `AccountStore::page_deleted_in(conn, limit, cursor) -> DeletedPage` becomes
    `page_deleted(limit, cursor) -> CursorPage<DeletedEntry, DeletedCursor>`: the total and the page
    are read in one read-only snapshot on the store's own connection, and an unreadable row holds
    its place as `DeletedEntry::Unreadable` (was a separate `unreadable` list).
  - Enums for bool parameters: `AccountHooks::account_recovered_in` takes
    `flows::ResetCredentials::{Kept, Removed}` (was `credentials_removed: bool`), and
    `ResetDone::credentials()` replaces `credentials_removed()`. `clippy.toml` sets
    `max-fn-params-bools = 0` (#687's last sites).
  - Clock errors keep their source: `MfaStoreError::Clock` and `VerificationStoreError::Clock` carry
    the `TimestampProblem` (were unit variants).
  - `CodePolicy::not_after` is removed (build the policy with a capped `Lifetime`), and
    `CodePolicy::ttl()` is renamed `lifetime()`.
  - No test-only item in a production file any more (#490): the hashing budget is held in tests
    through a pause point (`password_hash.permit_acquired`) instead of a read-back of the
    semaphore, and the schema tests' column lists and entity tables live in the test modules.

- **An `AuthTxn` witness is `Send` and `Sync` at every stage (breaking, `aster_forge_auth`, #688)** —
  the stage marker is `PhantomData<fn() -> S>`; `stage::Holder` requires `Sync` and
  `accounts::HoldsAccount` `Send` and `Sync`, so the store and flow futures that borrow a witness
  are `Send` on a multi-threaded runtime without the caller naming bounds.
  `sessions::SessionKind` and `sign_in::SignInPurpose` require `Sync`,
  `ExternalFlows::delete_provider_in` bounds its holder by `stage::Holder`, and
  `CredentialVerifier::admit` requires its account `A: Send` and its store `Sync`: Forge's own
  types already are.
- **Auth errors keep their causes (breaking, `aster_forge_auth`, #688)**:
  - `AccountStoreError::CorruptRow` gains `problem: CorruptValue` (its `source()`): `Unwritten`
    (a value the store never writes), `PublicId(AccountPublicIdError)`,
    `Address(ValidationError)` or `OutOfRange(TryFromIntError)`. A pattern naming the fields adds
    `..`; `Display` is unchanged and never shows the value.
  - `ExternalAuthStoreError::Clock` carries the `TimestampProblem` (`Clock(_)` in a pattern), as
    the account, MFA and verification stores' `Clock` do.
  - `PasswordWorkError`: `try_verify_password` answers `Closed`, not `Busy`, for a closed
    semaphore (no runtime closes it).
  - A session, pending sign-in, verification or external flow expiry adds with a checked add
    instead of chrono's panicking `+`. The add is defensive and unreachable (the time is a stored
    reading); it would answer the store's `Clock(TimestampProblem::AfterYear9999)` (a `DbError` for
    a pending sign-in).

- **Forge builds the URLs of mailed links, on the origin the request named (breaking,
  `aster_forge_auth`, `aster_forge_utils`, #737)**:
  - `LinkMail`, `ExternalStepMail` and `InvitationMail` lose `link()` (and
    `ExternalStepMail::pending()`) and gain `url(page: LinkPage) -> String`: the public origin
    fixed at the request, the product's page path, and the secret in the fragment (`#token=…`,
    plus `&pending=…` for the external mail step), never in a query, a path or a `Referer`. The
    URL carries the secret: it goes into the mail's payload, never into a log.
  - `FlowPolicy::new` takes the product's `aster_forge_utils::url::PublicSiteOrigins` (its
    `public_site_url` setting, maybe empty on a fresh install) as its last argument. Every call
    that mails a link takes the request's `&aster_forge_utils::url::RequestOrigin`, which the
    client-address middleware resolves once per request (below): `request_password_reset`, `request_activation`, `NewRegistration::request`,
    `request_email_change`, `resend_email_change`, `issue_invitation_in` and the external sign-in's
    `request_email_verification`. Forge picks the configured origin it names, else the first, fixes
    it at the request (a later `set_policy` leaves a queued mail as it was), and refuses the call
    with `RequestRefused::NoPublicOrigin` / `FlowError::NoPublicOrigin`, writing nothing, while
    none is configured. Products answer that as their "public site URL required", and refuse to
    save a configuration that turns on a link mail with no origin.
  - `aster_forge_middleware::client_ip`: `ClientAddressMiddleware` (Actix) and `client_address`
    (Axum) also store the request's `RequestOrigin` in its extensions, next to `ClientAddress`:
    the connection's scheme and `Host`, or, from a trusted proxy only, its last
    `X-Forwarded-Proto` / `X-Forwarded-Host` (`TrustedProxies::request_origin(peer,
    OriginFields { scheme, host, forwarded_proto, forwarded_host })`, the type's only
    constructor; `net::Scheme::{Http, Https}` is the listener's). The connection's scheme is the
    listener's: Actix reads its app config's `secure()`; the Axum layer's state becomes
    `client_ip::axum::ClientAddressConfig::new(trusted_proxies, Scheme)` (was the bare
    `TrustedProxies`), since Axum doesn't tell a handler whether its connection is TLS. Handlers
    read the origin with `web::ReqData<RequestOrigin>` / `Extension<RequestOrigin>`; products
    never build it from headers (Actix `ConnectionInfo` honours forwarded headers from any
    client).
  - `aster_forge_utils::url`: `PublicSiteOrigins::for_request(&RequestOrigin) -> Option<PublicOrigin>`
    replaces `public_site_origin_for_request` (default ports compare equal to none);
    `PublicOrigin` (new) is the chosen origin. Plain
    `http://` origins are accepted (the operator's deployment, a LAN install say; the landing
    page's `POST` then carries the token in cleartext).
  - `flows::LinkPage::new(path)` is the product's page, declared as a `const` (checked: one leading
    `/`, RFC 3986 path characters only, no `?`, `#` or `%`); the page reads the fragment with
    script and submits it with `POST`.
  - The three link flows' `MailPolicy`s are passed as one `flows::MailPolicies { password_reset,
    activation, email_change }` (were three positional arguments of the same type, which could be
    swapped).
  - Products drop their own link URL building (`public_app_url_or_path` and its relative-path
    fallback).

- **Provider URLs may be plain `http` (breaking, `aster_forge_external_auth`, `aster_forge_utils`,
  #729)** — whether a deployment runs over `http` is the operator's choice (a self-hosted provider
  on a LAN), so a provider's issuer, endpoints and icon URL take `http` or `https` on any host;
  other schemes and fragments are still refused. `ExternalAuthFieldProblem::NotHttps` is gone (an
  `ftp:` URL is `NotHttpScheme`), and `NotPathOrHttps` becomes `NotPathOrHttpUrl`.
  `aster_forge_utils::url::is_https_or_loopback_http` is removed (no caller left; use
  `has_http_scheme`). Microsoft's fixed `https://login.microsoftonline.com` checks are unchanged.

- **Forge sets and reads its sign-in cookies through cookie intents (breaking, `aster_forge_auth`,
  #729)** — the new `cookies` module is the one place a Forge cookie's name, value, `Max-Age` and
  attributes are decided. A flow that sets or clears a cookie answers `Answered<T> { answer,
  cookies: Vec<CookieIntent> }`; the product renders each intent with its `CookieTransport`
  (`Https`, or `PlainHttp`, the operator's choice, without `Secure` and `__Host-`, so their
  guarantees are lost) through `CookieTransport::render(&intent) -> SetCookie` and copies the
  header onto the response, whatever the answer. Reading goes the same way: the product hands Forge
  the request's raw `Cookie` headers (`CookieHeaders::new(&values, transport)`), and Forge picks its
  own cookies (the newest eight of a kind, only names Forge could have written). The external
  sign-in: `start_login` answers `Answered<LoginStart>` (`LoginStart` keeps only
  `authorization_url`, and its `Debug` hides it; `browser_secret` and `cookie_max_age` are gone,
  the cookie is `__Host-aster-forge-external-sign-in-<random>` for 70 minutes); `begin_callback`,
  `describe_link`, `request_email_verification`, `complete_link`, `decline_link` and
  `confirm_email_verification` take `CookieHeaders` instead of `BrowserProofs`; `begin_callback`,
  `finish_callback`, `request_email_verification`, `complete_link`, `decline_link` and
  `confirm_email_verification` answer `Answered<_>`. One clearing rule: the cookie clears when its
  flow is consumed (from the committed step's own row, never by a read after the commit) or over
  (expired or used, for an answer that wrote nothing); a rolled-back refusal keeps the flow live,
  and its cookie. The pending sign-in: `PendingToken::cookie()` replaces `token()`
  (`__Host-aster-forge-pending-sign-in-<id>`, its token as value, for `PENDING_SIGN_IN_LIFETIME`),
  `Sessions::find_pending(CookieHeaders)` reads it (newest first), and every ending answer carries
  its clearing: `ContinuedLock::SignInAgain(CookieIntent)`, `SignInDecision::SignInAgain(_)` (a
  continued sign-in's intent, `()` for the others), and a continued sign-in completes into
  `Answered<SignedIn>`. Also (#708): a callback decided after the login flow's deadline that would
  leave a pending flow (the link page, the mail step) is `ExternalRejection::LoginExpired` and
  writes nothing, so every pending flow starts while the cookie covers it.

- **`aster_forge_auth`'s features are the combinations a product chooses (breaking, #692,
  #696)** — `tokens`, `credentials`, `verification` and `flows` merge into `accounts` (the account
  kernel): no product builds one of them alone. The features are now `password` (hashing only:
  `aster_forge_middleware`'s `metrics-auth`), `accounts` (AsterYggdrasil, AsterDrive at adoption),
  `mfa` (AsterDrive), `external` (AsterYggdrasil), the new `invitations` (AsterDrive), `migrations`
  (a product's migration crate) and the test features. A product implements only what its
  features call: `AccountHooks::account_created_in` needs `external`; `FlowMail::SecondFactorRemoved`
  and `EmailCode` (with `CodeMail`) need `mfa`; `ExternalMailStep` and `SignInMethodAdded` (with
  `ExternalStepMail`, `MethodNotice`) and `AccountEvent::CreatedThroughProvider`,
  `ProvenThroughProvider` and `IdentityLinked` need `external`; the invitation flow, `FlowMail::Invitation`,
  `AdminRequest::Invite`, `AdminAction::Invite`, `AuditedAccount::NotInvited`,
  `AccountEvent::CreatedThroughInvitation`, `FlowError::InvitationEndedMeanwhile`,
  `AccountStoreError::CorruptInvitation`, `FlowPolicy::with_invitation_lifetime` and their audits
  need `invitations` (the invitation table stays in the accounts domain either way, one schema
  per domain); `EmailCodePolicy`, `EMAIL_CODE`, `AccountEvent::EmailCodeSent` and
  `FlowPolicy::new`'s `email_codes` parameter need `mfa`.
  `AdminAction::ALL` is a slice. `mfa`, `external` and `invitations` are not additive: every
  crate in a build that implements `AccountHooks` or matches `FlowMail` enables the same ones, and
  a product never enables `database-container-tests`. The crate's 17 test sets are 10. Product
  adoption: replace `tokens`, `credentials`, `verification` and `flows` with `accounts` in
  `features` (a migration crate: the server's features plus `migrations`); add `invitations` if
  the product issues invitations; drop `email_codes` from `FlowPolicy::new` without `mfa`; delete
  the mail, request and audit-event arms of features it doesn't enable.
- **Compared text columns are byte-exact on MySQL (`utf8mb4_0900_bin`) and PostgreSQL (`COLLATE "C"`) (breaking schema, unreleased tables, #713)** — `ddl::binary_key` replaces `short_text` for four columns that queries compare. On MySQL they used the table's default collation, which ignores case and trailing spaces:
  - mail outbox `status`;
  - audit `action` and `entity_type`;
  - scheduled tasks `claim_owner_id`.

  The tables are unreleased, so their original migration entries change in place, and the schema snapshots are regenerated on all three backends. Each crate's schema test declares the columns with `EntityTable::binary_key`, so on MySQL and PostgreSQL it requires their byte-exact collation (`ddl::binary_key`'s comparison is tested once in `aster_forge_db_migration`).

- **Clippy refuses sea-query's raw column type builders in Forge (#713)** — `ColumnDef::{text, string, string_len, char, char_len, json, json_binary}` and sea-orm-migration's `schema` shorthands that call them (`string`, `text`, `char`, `json`, `json_binary` with their `_len`/`_null`/`_uniq` forms) are Forge-local `disallowed-methods` entries, with a canary test in `aster_forge_db_migration` (`raw_column_canary`) that fails clippy if an entry stops resolving. A column's type comes from an `aster_forge_db_migration::ddl` helper.
  - The unreleased Forge entries that used `string_len` (audit, mail, config, tasks' scheduled tasks, auth's verification tokens and external sign-in tables) now use `ddl::short_text`. Their DDL is unchanged: the schema snapshots are identical on all three backends.
  - Three columns keep `text` under an `#[expect]` that names the cap holding them within it:
    - audit `details` (`AUDIT_LOG_DETAILS_MAX_BYTES`, 65,535);
    - mail `last_error` (only the outbox's own short fixed messages: `MailDeliveryError`'s `Display` and the claim-release note);
    - config `value` (`SYSTEM_CONFIG_VALUE_MAX_BYTES`, 65,535).
  - The frozen legacy builders and the test fixtures carry file-level expects.
  - Products receive the same rule through aster-automation's contract (aster-automation#44, b305fe902f26d761896a41bc0d3e288517020d95), gated on `aster_forge_db_migration` `0.1.0-beta.1`. Their shipped migrations are tracked in AsterDrive#874 and AsterYggdrasil#185.

- **The leased scheduled group registers `ScheduledTask`s and keeps their outcomes (breaking,
  `aster_forge_tasks`, #695)** — `LeasedScheduledRuntimeConfig::new(namespace, lease,
  lease_store, schedule_store)` and `ScheduledRuntimeTaskGroup` have no type parameters (they had
  `Name`, `Outcome`, `State`, `PanicFn` and `RecordFn`): the product's state, panic mapping and
  outcome record hook are gone, since Forge records every run as the task's run status. Tasks are
  registered with `group.register(ScheduledTask { name, display_name, interval, jitter_cap, run
  })`, where `interval` (`Fn() -> Duration`, read after every run) and `run` (`Fn() -> Fut`, `Fut`
  yielding `ScheduledRunOutcome`) capture what they need, so a Forge domain can build a task of
  its own. `ScheduledRuntimeTaskGroup::scheduled`, `singleton_worker`, `shutdown_token`,
  `lease_fence` and `state` are removed (no product called the last four). The scheduled path no
  longer uses `RecordedTaskHooks` (`run_periodic_task` still does). Products drop their
  `system_runtime` history rows, record function and panic outcome.
- **The scheduled catalog's claim protocol is crate-private (breaking, `aster_forge_tasks`,
  #695, #687)** — `ScheduledTaskDbStore`'s `ensure_scheduled_task`, `claim_scheduled_task`,
  `renew_scheduled_task_claim`, `release_scheduled_task_claim` and `complete_scheduled_task`
  are now the methods of the `ScheduledTaskStore` trait, which, with `ScheduledTaskCatalogEntry`,
  `ScheduledTaskClaimRequest`, `ScheduledTaskClaim`, `ScheduledTaskClaimRenewal`,
  `ScheduledTaskCompletion` and `ScheduledTaskEnsured`, is exported only with `test-support`: the
  leased group drives it, products never did. Its answers are enums: renew, release and complete
  return `aster_forge_runtime::FencedWrite` (`Applied` / `Fenced`) instead of `bool`, ensure
  returns `ScheduledTaskEnsured` (`Added` / `Present`). `ScheduledTaskCompletion` carries the
  run's `outcome` and `started_at` besides its `finished_at`. Every write of a scheduled task row
  is one row by its full primary key (#543's one-row exemption; the pending #543 sites of this
  crate are gone).
- **No second task catalog (breaking, `aster_forge_tasks`, `aster_forge_runtime`, #695)** —
  `runtime_task_registry!`, `RuntimeTaskDefinition`, `RegisteredRuntimeTaskKind`,
  `RuntimeTaskName` and `BackgroundTaskComponent::definitions` are deleted, and so are
  `aster_forge_runtime::RuntimeTaskDescriptor`, `RuntimeComponentDescriptor::tasks` and
  `RuntimeComponentBuilder::task`: nothing read the descriptors, and a scheduled task's name and
  display name live in its `ScheduledTask`. Products keep their presentation codes as product
  semantics: they map each `ScheduledTaskStatus::name` (and `ScheduledTaskEvent::task_name`) to
  their i18n code with their own `match` on the `ScheduledTaskName`s they register, and drop the
  `.definitions(..)` call.
- **A scheduled task name may have several segments (`aster_forge_tasks`, #695)** —
  `ScheduledTaskName` accepts reverse-DNS segments joined by `.`
  (`com.astercosm.forge.audit.upkeep`), so a task a Forge domain builds never collides with a
  product's one-segment names. `ScheduledTaskNameError`'s messages name the segment rules.

- **The Linux and Windows cloud files adapters take enums, not `bool` (breaking,
  `aster_forge_cloud_files_linux`, `aster_forge_cloud_files_windows`, #687)**:
  - Linux: `LinuxMountConfig::with_kernel_threads(threads, LinuxFuseDevice::{Shared,
    ClonedPerWorker})`, and its `clone_fd()` getter becomes `fuse_device()`.
    `LinuxWritebackStore::sync` and `LinuxWritableEngine::sync_file` take
    `LinuxSyncScope::{DataAndMetadata, DataOnly}` where they took `data_only`.
    `LinuxWritableEngine::rename` and `LinuxRenameRequest::new` take
    `LinuxRenameMode::{Replace, NoReplace}`, and the `no_replace()` getter becomes `mode()`.
  - Windows: `set_placeholder_in_sync(path, WindowsInSyncState::{InSync, NotInSync})` and
    `dehydrate_placeholder(path, range, WindowsDehydrateMode::{Foreground, Background})`.
  - A product implementing `LinuxWritebackStore` changes the type of `sync`'s second parameter.
- **A password policy, enforced where Forge hashes a new password (breaking, #736)** —
  `aster_forge_auth::credentials::PasswordPolicy` is Forge's floor, always enforced: 8 to 128
  printable ASCII characters (`0x20` to `0x7E`; control characters and anything outside ASCII
  are refused), then the product's one optional rule, given at startup with
  `CredentialVerifier::with_password_rule(fn(&str) -> Result<(), PasswordRuleViolation>)` (a
  stable code the product maps to its message). A refusal is `PasswordRejected::Floor { min, max
  }` or `PasswordRejected::Rule(PasswordRuleViolation)`. The password is hashed and verified as
  typed, and sign-in applies no rule: stored passwords set before it (non-ASCII, longer) still
  sign in. Request validators check with `CredentialVerifier::password_policy()`, the one way to
  reach the floor and the rule. `CredentialVerifier::hash_new_password(password)` checks it and
  now returns `Result<NewPasswordHash, NewPasswordError>`, with
  `NewPasswordError::{Rejected(PasswordRejected), Work(PasswordWorkError)}` (was
  `Result<Option<NewPasswordHash>, PasswordWorkError>`, `None` over the byte limit; a policy
  password is at most 128 bytes, well inside the 1024-byte sign-in cap).
  `NewRegistration::password` and `NewAccount::password` are `&NewPasswordHash` (were
  `&PasswordHash`), so registration and administrator creation can no longer skip the policy;
  tests make one with `accounts::test_support::new_password_hash`. `PasswordChange` and
  `PasswordReset` answer `PasswordRejected(PasswordRejected)` instead of `PasswordTooLong`.
  Products delete their own byte-counting length checks, pre-check with
  `verifier.password_policy().check(..)`, and map `PasswordRejected` to their codes. Removed:
  `CredentialLimits` and `CredentialVerifier::with_limits` (no product set other limits; the
  verifier always uses `DEFAULT_MAX_IDENTIFIER_BYTES` and `DEFAULT_MAX_PASSWORD_BYTES`).

- **XML options take enums, not `bool` (breaking, `aster_forge_xml`, #687)** — `ParseOptions`'s
  `trim_whitespace: bool` field and setter become `whitespace: Whitespace` and
  `ParseOptions::whitespace(Whitespace::{Kept, Trimmed})` (default `Kept`), and `XmlWriteOptions`'s
  `write_document_declaration: bool` becomes `document_declaration: DocumentDeclaration` with
  `XmlWriteOptions::document_declaration(DocumentDeclaration::{Omitted, Written})` (default
  `Omitted`). Both enums are at the crate root. Write `.whitespace(Whitespace::Trimmed)` where
  `.trim_whitespace(true)` stood and `.document_declaration(DocumentDeclaration::Written)` where
  `.write_document_declaration(true)` stood.
- **The product-implemented task traits are gone (breaking, `aster_forge_tasks`, #695)** —
  replaced by the API above, with no shims: `ClaimedTaskExecutionStore`,
  `ClaimedTaskExecutionConfig`, `process_claimed_task`, `run_claimed_task_batch_with_store`,
  `ExecutableTaskRecord`, `TaskPermanentFailure`, `TaskRetryUpdate`, `TaskClaimStore`,
  `TaskClaimRequest`, `TaskClaimCandidate`, `ClaimedTask`, `ClaimableTaskRecord`,
  `claim_due_for_lane`, `task_claim_candidates`, `available_lane_capacity`,
  `claim_limit_to_u64`, `TaskLaneConfig`, `DispatchLane`, `TaskHeartbeatStore`,
  `TaskHeartbeatOutcome`, `spawn_task_heartbeat_with_interval`, `TaskRecord`, `task_registry!`,
  `LifecycleTaskRecord`, `TaskEnqueueOutcome`, `ensure_active_task`, `BackgroundTaskSpec`,
  `ErasedBackgroundTaskSpec`, `TaskSpecAdapter`, `TaskProcessFuture`, `decode_payload_as`,
  `decode_result_as`, `serialize_payload`, `serialize_result`, `TaskLease`, `TaskLeaseGuard`,
  `TaskExecutionContext`, `drain_dispatcher` (tests use `TaskConsumers::run_due`),
  `task_token_temp_dir`, `prepare_task_temp_dir`, `cleanup_task_temp_dir_for_lease` (`task_temp_dir` and
  `cleanup_task_temp_dir_for_task` take a `&Path`),
  `TaskCodecStep` and the `TaskCoreError` variants only they returned. `TaskLifecycleState` is
  `TaskStatus`. A cancellation of a queued task is no longer finished in the request's
  transaction: `CancelOutcome::Canceled` is gone, and the consumer finishes it. A manual retry
  restarts the stored steps under the task's row lock. The `store` feature implies
  `runtime-component`. `TaskConsumer::name` borrows from the consumer (`fn name(&self) -> &str`),
  so a consumer can own its name; an implementation returning a `&'static str` still compiles.

- **`FailureEdge` answers with enums (breaking, #687)** — `FailureEdge::failed()` returns
  `FailureRun::{Started, Continued}` and `FailureEdge::recovered()` returns
  `Recovery::{RunEnded, Unchanged}`, both re-exported at `aster_forge_logging`'s root, instead of a
  `bool` whose meaning differed between the two calls. Write `edge.failed() == FailureRun::Started`
  (or `match`) where `if edge.failed()` stood. `aster_forge_cache`'s fallback circuit reports its
  opening and closing with the same two enums.
- **The auth entry points take the request's `ClientAddress` (breaking, `aster_forge_auth`,
  #735)** — `LoginBackoffKey::new(identifier, client)`, `CredentialAttempt::source`,
  `flows::PasswordChangeRequest::source` and `AccountFlows::confirm_activation(.., source, ..)`
  take `aster_forge_utils::net::ClientAddress` instead of `IpAddr`, so only an address the
  client-address middleware resolved from the trusted proxies reaches the login backoff. Pass the
  handler's `ReqData<ClientAddress>` / `Extension<ClientAddress>` as it is (was `client.ip()`).
  `login_backoff_source` is private now (no caller outside the backoff). `AuditLogCreate::ip_address`
  stays a `String` (a persisted column): products fill it with `client.ip().to_string()`.

- **A lease renewal answers with `FencedWrite` (breaking, `aster_forge_runtime`, #687)** — `RuntimeLeaseStore::renew` and `RuntimeLeaseDbStore::renew` return
  `FencedWrite::{Applied, Fenced}` instead of whether ownership was still held. A store double
  returns `Ok(FencedWrite::Fenced)` after a release where it returned `Ok(false)`. (The task
  heartbeat store this also changed is gone with the product task traits, #695.)

- **One public Basic credentials parser and challenge (breaking, `aster_forge_middleware`, #738)** —
  `basic_auth::actix::BasicCredentials::parse(headers)` (exactly one header, a case-insensitive
  scheme, the 8 KiB header and field caps, no control characters; `username()`, `password()`,
  `Debug` shows neither) and `basic_auth::actix::basic_challenge(realm)` are public, and metrics
  auth uses them. The challenge now carries `charset="UTF-8"` (RFC 7617 §2.1), so the metrics
  scrape's `WWW-Authenticate` is `Basic realm="<realm>", charset="UTF-8"`. `metrics_auth::actix::
  MetricsRealm` is `basic_auth::actix::BasicRealm`, and `MAX_AUTHORIZATION_HEADER_LEN`,
  `MAX_USERNAME_LEN` and `MAX_PASSWORD_LEN` move to `basic_auth::actix`.
- **One client address per request (breaking, `aster_forge_utils`, `aster_forge_middleware`,
  #735)** — `aster_forge_utils::net::ClientAddress` is the request's client; the only entry is
  `TrustedProxies::client_address(peer, forwarded_for)`, whose `peer` is the connection's peer.
  `ip()` gives the address and `Debug` hides it. `aster_forge_middleware::client_ip::actix::
  ClientAddressMiddleware::new(trusted_proxies)` and `client_ip::axum::client_address` (with
  `from_fn_with_state(trusted_proxies, ..)`) store it in the request's extensions; handlers read it
  with `web::ReqData<ClientAddress>` / `Extension<ClientAddress>`, which fail with a 500 without the
  middleware. A request without a connection peer is refused with a 500 and an ERROR (before, it
  shared one `127.0.0.1` bucket). Removed: `client_ip::{actix, axum}::{client_ip,
  real_ip_from_headers, direct_peer}`, `client_ip::MISSING_PEER_KEY`,
  `aster_forge_utils::net::real_ip_from_forwarded_for`, and `build_ip_rate_limit_config` (use
  `build_ip_rate_limit_config_with_rejection_response`). The IP rate limiters key by the stored
  address and no longer take `TrustedProxies`: `TrustedProxyIpKeyExtractor::new(trusted)` is
  `ClientAddressKeyExtractor::default()`, `build_ip_rate_limit_config_with_rejection_response` and
  `IpRateLimitConfig::{new, with_clock}` lose their `trusted` argument, and the axum
  `peer_resolver` is gone (no product used it). Install the client-address middleware outermost;
  without it an enforced IP limit answers 500 with an ERROR.

- **Every local password attempt takes from the identifier's attempt bucket (breaking, #733)** —
  `CredentialVerifier::verify` takes one attempt from a GCRA bucket keyed by the parsed identifier
  alone (the backoff's canonical form or exact value, without the source), after the
  identifier-and-source backoff admitted it and before the password is looked at, any lookup or
  hash, whatever the attempt's result, so every local password entry bounds guessing one account
  from many sources. An empty bucket answers the existing `CredentialOutcome::Backoff {
  retry_after_seconds }` (429), recording nothing; the DEBUG event says which limit answered
  (`cause`), and empty buckets log at most one WARN a minute per process, with a count. Many sources
  together can keep an identifier's password sign-in refused while an attack lasts; that is
  accepted (O65, #745 for trusted ranges). `LoginBackoff::new(cache, limiter, namespace, policy,
  clock)` takes the product's one `GcraLimiter` (on the same cache).
  `LoginBackoffPolicy::new(threshold, window, initial, max, attempts)` takes an `AttemptBucket {
  limit, fallback }`: the product's auth tier and what decides while Redis is down (`Local`
  multiplies the guessing budget by the instances during the outage, `Refuse` refuses password
  sign-in). `LoginBackoffPolicy` has no `Default` any more: products build it, with the shared
  schedule in `DEFAULT_LOGIN_BACKOFF_THRESHOLD`, `DEFAULT_LOGIN_BACKOFF_WINDOW`,
  `DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY` and `DEFAULT_LOGIN_BACKOFF_MAX_DELAY`, and
  `LoginBackoff::policy()` is removed. Products drop their own per-username buckets in front of
  password entries.

- **A task lease lasts at most one day (breaking, `aster_forge_tasks`, #695)** —
  `LeaseTtl::secs::<N>()` does not compile past 86,400, and `LeaseTtl::from_secs` returns
  `Result<LeaseTtl, LeaseTooLong>` (refuse the setting at startup). Products lease tasks for
  seconds; the task store uses the bound to treat a stored lease more than a day after the row's
  last write (a sentinel such as 2038 or 2099) as written outside it, so such a task is
  quarantined and holds no cluster slot.
- **`AuditLogStore::delete_expired(retention, limit)` deletes in bounded batches (breaking,
  `aster_forge_audit`, #543)** — it deletes at most `limit` rows per call, oldest first, in
  batches of 256 keys, one transaction each, through `lock::KeyOrdered` with `skip_locked` (a row
  another transaction holds is left for the next run), instead of one `DELETE` over every expired
  row. `limit` is a maintenance tick's budget: a product calls it once per tick, and a backlog is
  caught up over several ticks. `SystemConfigStore`'s seeding
  deletes the retired keys through `KeyOrdered` too.

- **One cursor page type, read in one snapshot (breaking, `aster_forge_api`, `aster_forge_audit`,
  `aster_forge_config`, #728)** — `aster_forge_api::CursorPage<T, C>` is the page a store returns
  and an API serializes: it no longer bounds `T` and `C` on the struct (serializing it and its
  `OpenAPI` schema still need them, through the derives), so a store page of rows needs neither, and
  it gains `CursorPage::from_overfetch(items, total, limit: NonZeroU64, cursor_of)` (cut to
  `limit`, `next_cursor` from the last item kept); the last page has no `next_cursor`. `CursorSlice`
  (and its `has_more`) is gone: build a `CursorPage` with `from_overfetch`. `aster_forge_audit::AuditLogPage` is gone:
  `find_with_filters_cursor` returns `CursorPage<AuditLogEntry, AuditLogCursor>`, whose `limit` is
  the clamped page size. `aster_forge_config::system::SystemConfigStore::list_page(limit, cursor:
  Option<&IdCursor>)` replaces `list_page(SystemConfigPageRequest { limit, after_id })` (removed),
  returns `CursorPage<SystemConfigEntry, IdCursor>` with a `next_cursor`, and reads its total and
  page in one read-only snapshot: before, they were two reads that a concurrent write could set
  apart. `SYSTEM_CONFIG_PAGE_MAX_LIMIT` is a `NonZeroU64`. The auth pages follow in their own PR.
- **External sign-in adoption gaps (breaking, #708)** — `aster_forge_auth::external::sign_in::LoginStart`
  carries `cookie_max_age: Duration` instead of `expires_at`: the browser cookie's one lifetime,
  covering the callback and every later step that checks the cookie (the mail step, its link and
  the link page, up to 60 minutes after the callback), 70 minutes. `expires_at` was only the login
  flow's 10 minutes, so a cookie set to it failed every mail link opened later. `ExternalFlows`
  and `ExternalStores` implement `Debug` (the parts' names only, for any hooks).
  `ExternalIdentityStore::list_for_account(account, limit: u64, cursor: Option<&IdentityCursor>)`
  returns `IdentityPage { items, total, next_cursor }`, the total read in the same snapshot as the
  page (was `(account, after, limit: NonZeroU32)` and `{ items, next }`); `MAX_IDENTITY_PAGE` is a
  `u64`. `AccountStore::page_deleted_in` takes `cursor: Option<&DeletedCursor>`. The auth and audit
  store lists are now `{ items, [unreadable], total, next_cursor }` with `limit: u64` and
  `cursor: Option<&C>`; `AccountStore::page_in` alone counts nothing (`count_in`, #504). A shared
  page type and the config store's list follow in #728.
- **External sign-in, config and panic flags are enums (breaking, #687)** —
  `aster_forge_external_auth::flow::ExternalAuthProfile::email_verified: bool` is
  `email_verification: EmailVerification::{Verified, Unverified}`; `normalize_issuer_url_input`
  and `normalize_manual_endpoint_input` take `provider::normalize::EndpointRequirement::{Required,
  Optional, Unsupported}` instead of `required` / `supported` bools (the endpoint's two bools had
  three meaningful states); `ExternalAuthProviderDescriptor::requirement(ProviderEndpoint)` gives
  that value from a descriptor, so a product passes it straight through. `normalize_issuer_url_input`
  now refuses an issuer under `Unsupported` (`NotSupported`); before, it took any issuer it was
  given. `ExternalAuthProviderRegistry::register` refuses a descriptor that requires a manual
  endpoint while `manual_endpoint_configuration_supported` is false, with the new
  `ExternalAuthError::DriverRequiresUnsupportedEndpoint { kind, endpoint }`: no administrator could
  save such a provider. `aster_forge_config::system::SystemConfigStore::rewrite_value_in`
  returns `ValueRewrite::{Rewritten, AlreadyStored, Declined, NoRow}` instead of whether it wrote;
  `config_value_audit_string` takes `ConfigSensitivity` (now available without `store`) instead of
  `is_sensitive: bool`, and `SystemConfigEntry::sensitivity()` reads a row's. The persisted
  `is_sensitive` and `requires_restart` fields of `SystemConfigEntry` and `ConfigSeedRecord` stay
  `bool`: they mirror table columns. `aster_forge_panic::PublicDiagnostic::report_written: bool` is
  `report: PrivateReport::{Written, Unavailable}`. In `aster_forge_cloud_files_core`,
  `ContentRangeSet::insert` and `ContentStorageEntry::{record_provider_range,
  observe_platform_materialization, set_pinned, acquire_lease, release_lease}` return
  `StoreWriteStatus` (`Applied` or `AlreadyApplied`) instead of whether they changed anything,
  and `set_pinned` and `ContentStorageStore::set_content_pinned` take `ContentPin::{Pinned,
  Unpinned}`. `ChangeBatch::new` and `RecoveryPage::new` take `PageContinuation::{More, Last}`
  instead of `has_more: bool`, and `ChangeBatch::into_parts` returns it; `has_more()` stays.
- **`json_text_column_for_final_schema` is large text, and `nullable_json_text_column_for_backfill`
  is gone (breaking, `aster_forge_db_migration`, #713)** — the final-schema helper creates
  `mediumtext` on `MySQL` (16 MiB) instead of `text` (64 KiB, whose strict mode fails a longer
  write); a backfill's nullable first step is `ddl::large_text(backend, name)`. A product
  migration released before this creates the new type on a fresh install while an upgraded
  database keeps its `text`: raise those columns with a product migration. AsterDrive:
  `storage_policy_credentials.metadata`, `storage_policy_authorization_flows.context` and
  `storage_connector_application_configs.metadata` (`external_auth_providers.options` stays `text`
  on a fresh install too: its migration's `enforce_provider_options_not_null` modifies it back).
- **Config values are capped at 65,535 bytes on every backend (breaking, `aster_forge_config`,
  #713)** — `SystemConfigStoreError` gains `ValueTooLarge { key, max_bytes }` (no
  `#[non_exhaustive]`: products keep their exhaustive matches and map it to a validation error).
  `upsert_in`/`upsert`, `rewrite_value_in` (only a rewrite that changes the value; a stored value
  it leaves unchanged passes whatever its length) and `ensure_system_value_if_missing` refuse a value over `SYSTEM_CONFIG_VALUE_MAX_BYTES` before it
  is written. `MySQL` already refused it in strict mode; on `PostgreSQL` and `SQLite` a longer
  value was stored before. The legacy `system_config` import fails on such a value, naming its key,
  its length and the cap: shorten it in `system_config` and run the migration again.
  A registry default over the cap is the registry's mistake: `ensure_defaults` returns
  `InvalidRegistry` with `ConfigValueProblem::TooLarge` (a new variant), not `ValueTooLarge`.
  `LegacyImportError` gains `TooLong` and `UnmappedByteLimit`. `aster_forge_mail`: a payload over 1 MiB
  (`MAIL_OUTBOX_PAYLOAD_MAX_BYTES`) is refused as `MailOutboxField::Payload` /
  `MailOutboxFieldProblem::TooLong`.
- **`aster_forge_mail::truncate_error` is gone (breaking, #713)** — `MailOutboxRetryPolicy::
  truncate_error` cuts through `aster_forge_utils::text::FreeText`, which also replaces NUL;
  external auth's provider snapshots replace NUL the same way.
- **Metrics and middleware flags are enums (breaking, #687)** — `MetricsRecorder` takes
  `record_http_stream_failure(.., failure: StreamFailure::{Cancelled, Transport})` instead of
  `cancelled: bool`, and `role_readiness(RoleReadiness::{Ready, NotReady})` instead of `ready: bool`
  (both at `aster_forge_metrics`'s root). `aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth::authorize`
  returns `ScrapeAccess::{Allowed, Refused}`, and `NormalizedStringRateLimiter::{new, with_clock}`
  and `rate_limit::axum::IpRateLimitConfig::{new, with_clock}` take
  `rate_limit::RateLimitEnforcement::{Enforced, Disabled}` instead of `enabled: bool` (the
  product maps its TOML toggle once).
- **Database flags are enums (breaking, #687)** — `aster_forge_db::DbError::PastDeadline` carries
  `cut: DeadlineCut::{Statement, Commit}` instead of `commit_in_flight: bool`.
  `DbQueryMetric::outcome: DbQueryOutcome::{Succeeded, Failed}` replaces `failed: bool`, in the
  field and in `DbQueryMetric::new`. In `aster_forge_db_migration`,
  `MigrationLockOptions::with_postgres_transaction(bool)` is `without_postgres_transaction()` (the
  callback transaction stays the default), and `ForgeMigrationsError::SqliteForeignKeyState`
  carries `requested: ForeignKeyEnforcement::{On, Off}` (the connection reports the other one)
  instead of two bools. `DbHandles::sqlite_read_write_split()` is `is_sqlite_read_write_split()`.
  Behind `test-support`, `aster_forge_db::testing::interleave::InterleaveError::TaskTimeout`
  carries `future: AbortedFuture::{Dropped, NotDropped}` instead of `dropped: bool`.
- **Buffered writer reports are enums (breaking, #687)** — `aster_forge_runtime::BufferStopReport`
  carries `drain: DrainDeadline::{Met, Elapsed}` instead of `deadline_elapsed: bool`, and
  `BufferedWriterSnapshot` carries `direct_commit: CommitRisk::{Clear, MayHaveCommitted}` instead of
  `direct_may_have_committed: bool`. `aster_forge_audit::AuditWriterPhaseError::DrainIncomplete`
  carries the same `drain: DrainDeadline`.
- **Existence and conditional-match answers are enums in `aster_forge_utils` and
  `aster_forge_webdav` (breaking, #687)** — `aster_forge_utils::http_validators` gains
  `Existence::{Exists, Missing}`, `EtagMatch::{Matched, NotMatched}` and
  `IfMatchStrength::{StrongTag, NoStrongTag}`: `if_match_header_matches`,
  `if_none_match_header_matches`, `if_match_headers_match` and `if_none_match_headers_match` take
  `resource: Existence` instead of `resource_exists: bool` and return `EtagMatch` (the `_headers_`
  forms `Option<EtagMatch>`, `None` without the header) instead of `bool` / `Option<bool>`;
  `if_match_headers_have_strong_tag` is renamed `if_match_headers_strength` and returns
  `Option<IfMatchStrength>`.
  `aster_forge_utils::url::normalize_origin` and `normalize_origin_with_additional_schemes` take
  `OriginWildcard::{Allowed, Refused}` instead of `allow_wildcard: bool`. In
  `aster_forge_webdav`, every "did it exist" flag is an `Existence` named for when it was observed:
  `DavConditionalResource::exists` → `existence`, `DavMutationRequest::destination_existed` and
  `DavMutationOutcome::destination_existed` → `destination_before`,
  `DavTreeTransferOutcome::Committed { replaced }` → `Committed { destination_before }`,
  `DavLockAcquireResult::resource_existed` → `resource_before`, and
  `mutation_success_response(destination_before: Existence)`. `DavPath::join_child` and
  `path::child_relative_path` take a `DavResourceKind` instead of `is_collection: bool`.
  `IfStateCondition::{Token, Etag}` carry `sense: IfConditionSense::{Matches, Not}` instead of
  `negated: bool`. `DavStreamOutcome::{Cancelled, Failed}` and `DavMultiStatusProgress` carry
  `response_start: DavResponseStart::{NotStarted, Started}` instead of `response_started: bool`.
  `plan_atomic_proppatch` takes `DavPropertyProtection::{Protected, Writable}` items, and
  `is_protected_live_property` is replaced by `live_property_protection`, which returns one.
- **Cache writes answer with enums (breaking, #687)** — `CacheBackend::set_bytes_if_absent`
  returns `SetIfAbsent::{Claimed, NotClaimed}`, and `CacheBackend::fill_in_group` and `CacheExt::fill`
  return `FillOutcome::{Stored, NotStored}`, instead of `bool`; both enums are at
  `aster_forge_cache`'s root, both `#[must_use]`. `NotClaimed` fails closed: it covers a live
  value, an insert of the key in flight and a full local reservation set, so the caller never
  acts as the first writer when it cannot tell; a `Claimed` with a TTL of `0` keeps nothing. A
  product implementing `CacheBackend` (a wrapper that forwards) changes the two return types.

- **A registration goes through the account flows, and its window follows the flow policy
  (breaking, #681)** — `RegistrationWindow` moves from `AccountStore`'s connect configuration into
  `FlowPolicy` (`with_registration_window`, default `DEFAULT_REGISTRATION_WINDOW` = one day), so
  `AccountFlows::set_policy` changes it for the next registration; a registration already made
  keeps the `registration_expires_at` (and name hold) it was given. `AccountStore::connect(&ready,
  ())`; `FlowStores::connect` loses its window argument; `RegistrationWindow` and its bounds are
  `aster_forge_auth::flows::{RegistrationWindow, RegistrationWindowBounds}`.
  `AccountFlows::register_in(auth, NewRegistration { username, email, password, standing })` is
  the one way a registration creates its account and replaces `AccountStore::create` with
  `NewStanding::AwaitingActivation`, `AccountFlows::activation_mail` and
  `AccountFlows::hold_taken_address_in`: it answers `Registration::Created { created, then }`
  (`then` is `AfterRegistration::Activation(mail)` for an account awaiting activation, or
  `AfterRegistration::SignIn(first_factor)` for one that may sign in at once: the password it
  registered with as a first factor, so the product signs it in without a second hash, #682; valid
  only once the registration committed), `AddressTaken(notice)` (awaiting activation: the name
  held), `EmailTaken` (assumed: not hidden) or `UsernameTaken`, and refuses with
  `FlowError::Disabled` while password sign-in is off. `NewStanding` moves to `flows`;
  `NewAccount` loses `standing` (`AccountStore::create` makes an assumed account: an
  administrator's, an invitation's); `TakenAddress` keeps only the witness;
  `FlowError::NotAwaitingActivation` is removed.

- **An administrator creates an account only through a flow (breaking, #709)** —
  `AccountStore::create` is removed from the public API; `AccountFlows::create_account_in(auth,
  &Actor, NewAccount { username, email, password, must_change_password }, Recency, &context) ->
  Created` is the one way an administrator (`Actor::Session`) or the server's command line
  (`Actor::Offline`) creates an account. It refuses with `FlowError::Disabled` while password
  sign-in is off (as `register_in`), judges the actor's session under its lock with the recency
  the product asks for, as `lock_for_admin` does (`Created::SignInAgain`, new), decides
  `Event::Create` through `lifecycle::next` from `State::Absent` (`Write::Create`,
  `Reason::AccountExists`), and audits `AccountEvent::CreatedByAdministrator` (`admin_created`;
  it has no refusal event, and `AdminAction` is unchanged). `Created::Held` carries the new
  account at the last stage of the lock order (`NewlyCreated` gains a stage parameter, default
  `Account`). Who may create accounts stays the product's route guard; there is no hook. Tests
  without the account flows create accounts through `accounts::test_support::create_account`
  (feature `test-support`). Product adoption: replace `accounts.create(auth, new)` with
  `flows.create_account_in(auth, &actor, new, Recency::Recent, ctx)` (the creation sets a
  password the administrator knows, as a temporary password does) and answer `SignInAgain`.

- **Product code never names a lock stage (breaking, #704)** — every `AccountHooks` hook that
  gets the transaction takes `TransactionRef<'_>` instead of `&AuthTxn<'_, AccountStage>` /
  `Identity` / `Flow` (the hooks run only the product's SQL, under the locks their docs name).
  The entries a product calls take the witness as the product holds it and move the lock order
  on themselves: `NoSecondFactors::sign_in`, `MfaStore::second_factor_in` and
  `AccountFlows::email_codes_in` take the pending sign-in as `lock_first_factor` or
  `continue_sign_in` returns it (the first two are plain `fn`s returning `impl Future`, bounded in
  `tests/flows/stack.rs`); `MfaStore::stage_totp_in`, `confirm_totp_in` and
  `replace_recovery_codes_in` take the account's `Held` (as `lock_session(..).into_held()` gives
  it); `confirm_totp_in` returns the `Held<'_, Mfa>` with its outcome so `replace_recovery_codes_in`
  follows in the same transaction (`Precedes` now holds for each stage itself), the other two
  return only their answer; `ExternalIdentityStore::unlink_in` takes the `Held` by value.
  `PendingSignIn::auth()` is available at every stage. `advance` stays public for Forge's stores
  and their tests; no product calls it. **External identities:** Forge deletes an account's
  identities itself, before `remove_credentials_in`, in the deletion, the unproven reset and an
  administrator's `TemporaryPassword(_, OtherWaysIn::Remove)`
  (feature `external`); `ExternalIdentityStore::delete_account_in` is removed, and with
  `external` `FlowStores::connect` refuses a ready without the identity table. A provider is
  deleted through the new `ExternalFlows::delete_provider_in(auth, provider)`, which calls the
  new hook `ExternalHooks::delete_provider_row_in(txn, provider)` first, then deletes the
  identities (a sign-in through the provider meanwhile can't leave one behind);
  `delete_for_provider_in` is crate-private. Product adoption: drop every `advance::<…>()` and
  `stage::` import, write the hooks with `TransactionRef`, drop the identity deletion from
  `remove_credentials_in`, implement `delete_provider_row_in`, and delete providers through
  `delete_provider_in`.

- **One administrator hook (breaking, #721)** — `AccountHooks::may_delete_in` and
  `may_release_name_in` are removed; `may_administer_in(txn: TransactionRef<'_>, actor:
  AdminActor, request: AdminRequest<'_>)` decides every administrator's request, so a product
  writes its guards (the last administrator, say) once in one `match`. `AdminRequest::{Create {
  new }, Change { target, change }, Delete { target }, ReleaseName { target }}`. It runs under the
  actor's lock and, for `Change`, `Delete` and `ReleaseName`, the target's; the transaction is
  for the product's own SQL only (a creation can't offer an `Account`-stage witness).
  `AdminActor::{Account(AccountId), Offline}` replaces `Option<AccountId>` in the hook;
  `AdminHeld::actor()` is removed and `DeletedAdminHeld::actor()` is crate-private (no product
  read them); `FlowAudit::actor()` stays `Option<AccountId>`. **Creation is now asked** (47): `create_account_in` asks
  `AdminRequest::Create` under the actor's lock, before the name is claimed; a refusal is the new
  `Created::Refused`, audited `AdministrationRefused(AdminAction::Create)`
  (`admin_created_refused`) with `AuditedAccount::NotCreated(&NewAccount)`, nothing else
  written; the audit survives only if the product commits (commit, then answer `403`).
  `AuditedAccount::id()` returns `Option` (`None` for `NotCreated`); `AuditedAccount::public_id()`
  is removed (no product read it).
  The creation is audited `Administered(AdminAction::Create)` (`admin_created`, as before);
  `AccountEvent::CreatedByAdministrator` (#709, unreleased) is removed. `AdminAction::ALL` has
  13. Product adoption: fold the three hooks into one `match`, take `TransactionRef` (read
  account rows with `AccountStore::find_many_in` on it), answer `Created::Refused`, and handle a
  `None` id in `flow_audit`.

- **An administrator can waive a due password change (breaking, #720)** —
  `AdminChange::RequirePasswordChange` becomes `AdminChange::PasswordChange(PasswordChangeDue)`,
  with `PasswordChangeDue::{Required, Waived}`, so a product maps its `must_change_password:
  Option<bool>` field to one change. `Required` is the old change. `Waived` (47, unconditional)
  clears a due change and moves the session version, so every session ends and the next sign-in
  is not restricted to the change (a due access review still restricts it); the password stays.
  With no change due it is `NothingToDo`. Right after `TemporaryPassword`, in the same batch or a
  later one, the temporary password stays valid and signs in without the change restriction; in
  one batch on a due review, the temporary password also ends the review, so the account signs
  in unrestricted. That is intended (47); a product that doesn't want it refuses the waiver in
  `may_administer_in` when `access_review_due()`. The waiver is audited `AdminAction::WaivePasswordChange`
  (`admin_password_change_waived`; `AdminAction::ALL` has 12), and `may_administer_in` decides it
  like any change. `Write::RequirePasswordChange { to }` becomes `Write::PasswordDue { to }`
  (both directions). Product adoption: `RequirePasswordChange` →
  `PasswordChange(PasswordChangeDue::Required)`; Yggdrasil drops its
  `auth.password_change_waiver_unsupported` stopgap.

- **A registry spans modules: `define_config_group!` (breaking, #686)** — a product with many
  settings declares each domain's keys next to the code that reads them instead of in one file.
  `define_config_registry!` declares the marker and lists the groups,
  `pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::Site, auth::Auth, mail::Mail];`,
  and each domain module declares its keys with `define_config_group!` (`use super::Product;`,
  then `pub group Auth: ConfigGroup<Product>;` and the keys, written as before). A group is a
  unit struct the registry lists by path; its keys are constants of the declaring module, at
  the visibility written. The registry holds every group's definitions in the listed order and
  refuses, at compile time, a duplicate key within a group or across groups, a blank key, and a
  group it does not list (whose keys would otherwise read their defaults forever). Keys can no
  longer be written inside `define_config_registry!`: a small registry lists one group declared
  beside it. The macros guard against mistakes, not against the product's own code calling the
  `#[doc(hidden)]` `__` functions on purpose, so the marker-value seal of #613 is gone:
  `ConfigRegistry::__from_macro` and `ConfigKey::__declare` take no marker value, and the
  marker is a plain unit struct declared beside the registry. New public items: the
  `define_config_group!` macro and the trait `ConfigGroup<R>` ("the registry of `R` lists this
  group", implemented only by the registry macro). **Migration:** turn the registry's body into
  one or more groups (`define_config_group! { pub group Name: ConfigGroup<Product>; <keys> }`)
  and list them (`= [Name, ..]`).

- **Product hooks never name a lock-stage generic (#690)** — `ExternalHooks::lock_provider_in`
  takes the transaction (`aster_forge_db::transaction::TransactionRef`) in place of
  `&AuthTxn<'_, Provider, H>` with a generic `H: stage::Holder`: no Forge store takes the
  `Provider` stage, and the generic holder kept a product from writing the hook as an
  `async fn` (the future borrowed a witness not known to be `Sync`). Every async hook of
  `AccountHooks` and `ExternalHooks` can now be written as an `async fn` (`flow_mail`,
  `flow_audit` and `is_retryable` stay synchronous); the external sign-in's test product does so
  for all of them, so a signature that breaks this fails to compile. The hook always locks the
  provider row shared, so its `mode: ProviderLock` parameter and the `ProviderLock` enum are
  removed: no flow asked for `Exclusive` (it was reserved for preparing accounts, K9, which is
  deferred). **Breaking for the unreleased API:** a product's `lock_provider_in` drops its
  `<H: Holder>` and `mode`, and takes `txn: TransactionRef<'_>`.

- **`AuditRecoveryError::InvalidKey` keeps the rule the key broke (breaking, #688)** — the variant
  gains `problem: IdempotencyKeyError`, its `#[source]`, in place of dropping the parse error; a
  pattern that names its fields adds `problem` or `..`.

- **The account lifecycle is one explicit state machine (#676, part 1)** —
  `aster_forge_auth::accounts::lifecycle`: an account's `State` (absent, live or deleted; a live
  account's status, standing with its registration window, password, pending address and due
  review), every `Event`, and the one transition function `next(state, &mut event) -> Decision`
  (`Next(Transition { state, effects })`, `Refused(Refusal { reason, audits })`, or
  `Need(fact)`, asked one at a time in the order the flow learns it; a `Need` lends the event's
  slot for its answer as an `Ask`, and `ask.answer(value)` writes only that slot, of that type,
  so `next` changes nothing else of the event). `Effects` is laid out in
  the lock order, and the account flows' executor is the only writer besides two facts that
  write as they are learned, as before (a rename's name claim, the second factors' removal);
  it checks the account is then in the decided state. This part routes the
  administration (`administer_in`), the deletion, the release of a name, the removal of an
  account that never activated and the end of an access review through it, with behaviour
  unchanged; the documentation's transition table is rendered from `next`.
  **Breaking for the unreleased API:** `AdminChange`, `OtherWaysIn`, `AdminAction`,
  `AccountEvent` and `NameAfterDeletion` move from `flows` to `accounts::lifecycle`;
  `credentials::NewPasswordHash` is compiled with `accounts`; `FlowError::LifecycleMismatch` is
  new (a decision a flow can't carry out: a Forge bug, the transaction rolls back).
- **Finishing the access review issues a normal session (#689)** — after a password reset the
  review session (`Restriction::ReviewAccess`) had no way out:
  `AccountStore::finish_access_review_in` cleared the account's flag, but nothing replaced the
  restricted session and a refresh kept its restriction, so every route answered "access review
  required" until the user signed in again.
  New `AccountFlows::finish_access_review(&Sessions, &AccessReviewProof, lifetimes, ctx) ->
  AccessReviewFinish` (`Finished(IssuedSession)`, `NothingToDo`, `SignInAgain`), the one entry:
  under the session's lock it runs the lifecycle's `Event::FinishAccessReview`, which now also
  carries the session over (the new effect `lifecycle::Sessions::CarryOver`: the session version
  moves, every other session and pending sign-in ends, and this session gets a new pair with the
  restriction the account has now, `MustChangePassword` while a change is due, else none) and
  audits it (`AccountEvent::AccessReviewFinished`, no mail). With no review due nothing is written;
  an account that may not sign in is refused (`lifecycle::Reason::MayNotSignIn`, new). Only the
  session the reset opened may finish (47): `ResetDone::first_factor` marks the session it opens
  (`opened_by_reset` on the session row, and on the pending sign-in while a second factor is
  awaited; `SessionOrigin`, `HeldSession::origin`); a second reset moves the version, so only
  its own session finishes. **While the review is due no other sign-in opens a session** (47,
  2026-12-11): the lifecycle's new `Event::SignIn` refuses a first factor that is not the reset's
  (a password, a passkey, an external provider; email codes are a second factor only) with
  `lifecycle::Reason::AccessReviewInProgress`, answered `SignInLock::AccessReviewInProgress` by
  `lock_first_factor`; the reset's version move ended every earlier session and pending sign-in,
  so the reset's session is the account's only one until the review is finished. A session or a
  pending sign-in the reset did not open meeting a due review (only a hand edit of the database
  makes one) is a Forge bug: `finish_access_review` answers `FlowError::LifecycleMismatch`, and
  `continue_sign_in` answers `AccountStoreError::LifecycleMismatch`, both writing nothing (the
  row expires). **An
  administrator's temporary password also ends a due review** (47): the administrator vouches for
  the account, `AdminChange::TemporaryPassword` clears the flag with the password, and
  `AccountEvent::AccessReviewFinished` is audited beside it with the administrator as the actor;
  every session ends as before, and the account signs in with the temporary password restricted
  to the password change. A product that lets only some administrators vouch so refuses the
  change for the others in `may_administer_in` when `target.access_review_due()`. Any other
  administrative change that ends the sessions leaves the review due, so the reset's session ends
  and the owner resets again.
  **Breaking for the unreleased API:** `AccountStore::finish_access_review_in` is removed;
  `AccountEvent` gains `AccessReviewFinished`, `lifecycle::Sessions` gains `CarryOver`,
  `lifecycle::Reason` gains `MayNotSignIn` and `AccessReviewInProgress`,
  `lifecycle::Event` gains `SignIn`, `SignInLock` gains `AccessReviewInProgress`, and
  `Event::FinishAccessReview` carries the session's `SessionOrigin` (exhaustive
  matches, a product's `flow_audit` among them); `AccountStoreError::LifecycleMismatch` is now
  returned by the sign-in locks (a lifecycle decision a sign-in can't take, a Forge bug).

- **Cloud-files adapters keep the core contract error (breaking, #688)** —
  `LinuxCloudFilesError` and `MacosBridgeError` gain a `Core(CloudFilesCoreError)` variant (as
  `WindowsCloudFilesError` has). A content response for another revision or extent
  (`ContentReadRequest::validate_response`, on reads through `ContentReadError::Contract` and on
  write hydration alike), a chunk range that `ByteRange::new` refuses and a stored mutation intent
  that fails `validate_for_persistence` now return `Core(..)` with the core error that names the
  broken rule, instead of `InvalidBackendResponse` with a fixed reason.
  Both classify as before (`LinuxErrorCode::Io`, `MacosErrorCode::Internal`).

- **One way to configure a lease; the lease and schedule stores are the database stores (breaking,
  #640)** — `RuntimeLeaseConfig`'s fields are private: build it with `new(lease_id, owner_id)`
  and the chained setters; `safety_margin` unset is one fifth of the TTL (no zero sentinel).
  `LeasedScheduledRuntimeConfig::new(namespace, lease, lease_store, schedule_store, state,
  panic_outcome, record_outcome)` takes that `RuntimeLeaseConfig` in place of the lease id and
  owner id, and its `lease_ttl`, `lease_renew_interval`, `lease_standby_retry_interval` and
  `lease_safety_margin` setters are removed. `RuntimeLeaseStore` and `ScheduledTaskStore` are
  crate-private (Forge's own test doubles only): `run_runtime_lease_supervisor` (feature `store`)
  takes a `RuntimeLeaseDbStore` and a `&RuntimeLeaseHealth`, the leased scheduled group (now
  feature `store` of `aster_forge_tasks`) takes `RuntimeLeaseDbStore` and `ScheduledTaskDbStore`,
  and `ScheduledRuntimeTaskGroup` lost its store parameter. Both database stores have the methods
  as their own (`try_acquire`, `renew`, `release`; `ensure_scheduled_task`, `claim_scheduled_task`,
  `renew_scheduled_task_claim`, `release_scheduled_task_claim`, `complete_scheduled_task`): drop
  the `use ..Store as _` imports. New `RuntimeLeaseHealth`: whether the lease store answers, as the
  supervisor last saw it; a leased group's `TaskRuntimeStatus` reads it.
- **Task temp cleanup is best effort (breaking, #640)** — `cleanup_task_temp_dir_for_lease` and
  `cleanup_task_temp_dir_for_task` (were `.._in_root`) return nothing: they never failed (a
  failure is logged at WARN). `prepare_task_temp_dir` (was `prepare_task_temp_dir_in_root`) fails
  only when creating the directory fails.
- **The external sign-in kernel moves into `aster_forge_auth`; `aster_forge_external_auth` is
  protocol only (#230)** — the kernel (`sign_in`) and its tables (`store`) are now
  `aster_forge_auth::external::{sign_in, store}`, feature `external` of `aster_forge_auth`
  (table names, the domain `com.astercosm.forge.external_auth` and its entries unchanged; the
  schema snapshots move to `aster_forge_auth/schema/`). `aster_forge_external_auth` keeps the
  provider drivers, the claims → `ExternalAuthProfile` mapping and the evidence
  (`flow::{Evidence, Authority}`, `ExternalAuthProfile::evidence`), depends on no auth crate, and
  moves to L1 (RFC 0001). `ExternalFlows::new(stores, account_flows)` takes the hooks, the account,
  link and allowance stores, the username policy and the outbox wakeup from the product's one
  `AccountFlows`; `ExternalStores::connect(&ready)` connects only the external tables.
  `FirstFactor::provider`, `AccountFlows::{create_from_provider_in, prove_through_provider_in,
  mail_external_step_in, identity_linked_in}`, `AccountStore::find_by_email_in` and
  `ProviderAccount`/`ProviderCreated`/`ProviderEvidence`/`ExternalStep` are crate-private (they
  were public only while the kernel lived in another crate).
  **Breaking for the unreleased API:** `aster_forge_external_auth::{sign_in, store}` and its
  features `store`, `migrations` and `flows` are gone (use `aster_forge_auth` with `external`);
  `ExternalFlows::new` and `ExternalStores::connect` take fewer arguments.

- **No awaiting-claim standing until prepared accounts exist (#230)** — `EmailStanding` and
  `StandingKind` lose `AwaitingClaim`: nothing produced it (accounts prepared in advance are set
  aside for beta.2, where it returns with its producer). A stored `'awaiting_claim'` is now a
  `CorruptRow`, as any value the store doesn't write; a temporary password no longer changes the
  standing; a reset is mailed to an active account awaiting activation within its window,
  unchecked, assumed or proven (the `flows` module's table).
  **Breaking for the unreleased API:** match arms on `AwaitingClaim` go.

- **`aster_forge_webdav`: a PROPPATCH on a protected property answers 403 with
  `DAV:cannot-modify-protected-property` (breaking, #661)** — RFC 4918 §9.2.1 and §16, applied to
  the quota properties by RFC 4331 §3/§4. The reason travels typed from the plan to the
  `propstat`; a 403 is never read back as "protected".
  - New `DavProppatchOutcome { Protected, Status(StatusCode) }`. `plan_atomic_proppatch` returns
    `DavProppatchAtomicPlan::outcomes` (was `statuses: Vec<StatusCode>`): a protected property is
    `Protected`, the others `Status(424)`, or all `Status(200)`.
  - `build_proppatch_item` takes `(DavProppatchOutcome, DavXmlElement)` (was `(u16, ..)`). Only
    `Protected` writes `<D:error><D:cannot-modify-protected-property/></D:error>`, after the
    `propstat`'s status (§14.22: `propstat (prop, status, error?, responsedescription?)`). A
    product's own 403 (`Status(StatusCode::FORBIDDEN)`) stays bare, in a separate `propstat`.
  - `DavPropStat` gains `error: Option<DavErrorCondition>`, written by the Multi-Status writer and
    by DeltaV's nested responses. New `DavErrorCondition::CannotModifyProtectedProperty`.

  | Before | After |
  | --- | --- |
  | `plan.statuses` | `plan.outcomes` |
  | `build_proppatch_item(href, [(status.as_u16(), element)])` | `build_proppatch_item(href, [(outcome, element)])`; a product's own refusal is `DavProppatchOutcome::Status(status)` |
  | `DavPropStat { status, properties }` | `DavPropStat { status, properties, error: None }` |

- **`aster_forge_webdav`, `aster_forge_xml`: both WebDAV transports take the origin the same way,
  and XML refuses every DTD with no switch (breaking, #619)** — the Actix transport took the
  request's origin from `connection_info()`, which trusts `Forwarded` and `X-Forwarded-*`, while the
  Axum transport read `X-Forwarded-Proto`; the two dropped or refused a response header they could
  not carry differently; the XML DTD switch was never enabled or tested; and three WebDAV-only
  error variants lived in the generic XML crate.
  - `transport::{actix, axum}::{request_head, request_target}` take `origin:
    Option<&DavRequestOrigin>`: the product's configured origin, else the request's own target
    authority or its one `Host` ([RFC 9110 §7.2](https://www.rfc-editor.org/rfc/rfc9110#section-7.2);
    none, two or an invalid one is 400 per [RFC 9112 §3.2](https://www.rfc-editor.org/rfc/rfc9112#section-3.2)).
    `Forwarded` and `X-Forwarded-*` are never read
    ([RFC 7239 §8](https://www.rfc-editor.org/rfc/rfc7239#section-8)). `DavRequestOrigin` is
    parsed once from `"https://dav.example"` (`FromStr`, `DavRequestOriginError`); its fields are
    private, and the absolute URIs of `Destination` (RFC 4918 §10.3) and `If` (§10.4) are compared
    with it (scheme and host without case, default ports). `wire::headers::destination_relative_path`
    takes `&DavRequestOrigin` instead of a scheme and host.
  - Both adapters carry every response header line, repeated ones included, and answer 500 for a
    header the framework cannot carry (Actix dropped it). One suite, `tests/transport.rs`, runs
    each case through both.
  - `aster_forge_xml`: `ParseOptions::allow_dtd`, `XmlSafetyPolicy::reject_doctype` and
    `XmlStreamEvent::DocType` are gone; a document type declaration is always
    `XmlSafetyError::ExternalEntity`, which WebDAV answers with `DAV:no-external-entities`
    ([RFC 4918 §20.6](https://www.rfc-editor.org/rfc/rfc4918#section-20.6)).
    `XmlDataProblem::{ConflictingNamespaceBinding, ConflictingDefaultNamespace, InvalidStatusCode}`
    move into `aster_forge_webdav`, which alone produced them.

  | Before | After |
  | --- | --- |
  | `transport::actix::request_target(&req, prefix)` (origin from `connection_info()`) | `transport::actix::request_target(&req, prefix, Some(&origin))` or `None` for the request's `Host` |
  | `transport::axum::request_head(&req, prefix)` (scheme from `X-Forwarded-Proto`) | `transport::axum::request_head(&req, prefix, Some(&origin))` |
  | `DavRequestOrigin { scheme, host }` | `"https://dav.example".parse::<DavRequestOrigin>()?` |
  | `destination_relative_path(&headers, prefix, "https", "dav.example")` | `destination_relative_path(&headers, prefix, &origin)` |
  | `XmlSafetyPolicy { .., reject_doctype: true }` / `ParseOptions::allow_dtd(..)` | the field and setter are gone |

- **Transaction entry points named for what they do (breaking, #611)** — every write boundary is
  a `with_transaction*` (the read-only `with_read_snapshot` is the one other boundary), `_effects`
  adds work outside the database, `_retrying` reruns the transaction after a known rollback, and
  `begin_write` says it takes the writer lock (`BEGIN IMMEDIATE` on `SQLite`).
  Pure renames in `aster_forge_db::transaction`, no aliases:

  | Before | After |
  | --- | --- |
  | `with_effects` | `with_transaction_effects` |
  | `with_transaction_retry` | `with_transaction_retrying` |
  | `with_effects_retry` | `with_transaction_effects_retrying` |
  | `begin` | `begin_write` |

  `with_transaction`, `with_read_snapshot`, `commit` and `rollback` keep their names.
- **Public API audit, part 4: startup and runtime database errors, and the reader typestate (breaking, #611)** —
  - `DbError` is runtime-only: `Driver`, `CommitOutcomeUnknown`, `PastDeadline`, `Inferred`.
    Opening a database fails with the new `DbOpenError`:
    - `Config(DbConfigProblem)`: every configuration refusal. `UnsupportedUrlScheme`,
      `BackendNotCompiled` and `Tls` (now `TlsNotCompiled`) moved into `DbConfigProblem`.
    - `Connect(DriverError)`.
    - `Server(ServerProblem)`: `TooOld`, `Unsupported`, `VersionUnreadable` (were `DbError::Server*`).

    `DatabaseConfig::validate`, `DatabaseConfigInput::validate` and `resolve` return `DbConfigProblem`.
  - Classification:
    - Branch on `DbError::kind()` (`DbErrorKind::{RolledBack, OutcomeUnknown, Unavailable}`:
      `Unavailable` only when no connection was obtained, so the statement never reached the
      server; a failed statement is `RolledBack` only on evidence: the server answered it with an
      error of its own (a statement timeout included), it affected no row, or sea-orm refused it
      for the backend before sending it; `OutcomeUnknown` otherwise (I/O, TLS or protocol
      failures, a lost session, a disconnect inside a transaction included), since an autocommit
      write may have applied) and
      `DbOpenError::kind()` (`DbOpenErrorKind::{Misconfigured, Unreachable, UnsupportedServer}`),
      as on `ForgeMigrationsError::kind()`. A URL option the driver refuses (sqlx's
      `Error::Configuration`: an unknown `SQLite` option, an invalid `sslmode`) is
      `DbOpenError::Connect` with `kind()` `Misconfigured`, and the connect retry no longer
      repeats it.
    - `DbError::commit_outcome_is_unknown()` is removed; use `kind() == DbErrorKind::OutcomeUnknown`.
  - `DatabaseOpen::open` returns a `DbWriter` (the writer only, for the migrations).
    `DbWriter::attach_reader(self)` returns the `DbHandles`, so the reader attaches exactly once
    by type. `DbError::ReaderAlreadyAttached` is removed, and `DbHandles` has no `attach_reader`.
    `DbWriter::close` closes the pool when startup stops before the reader.
  - `DbHandles::single(db)` is behind the `test-support` feature: it skipped every check of
    `open()`, so production handles come only from `DbWriter::attach_reader`. Enable
    `aster_forge_db/test-support` in `[dev-dependencies]` for tests that wrap a connection.
  - `lock::ensure_locked(txn, placeholder)` takes the placeholder as a whole `Model` and locks by
    its primary key. The `ActiveModel` and the key-column array are gone, so a key column can no
    longer be unset.
    - It returns `DbError`. On `MySQL`, a placeholder that takes another unique key is
      `DbError::Inferred { kind: UniqueConstraint }`, as `PostgreSQL` and `SQLite` report it,
      instead of `DbErr::RecordNotFound`.
- **Public API audit, part 3: helpers, test tools and the transaction docs (breaking, #611)** —
  - Test tools are all under `aster_forge_db::testing`: `clock::LockAwareClock` (was
    `aster_forge_db::clock::LockAwareClock`) and `commit_failure::fail_commit` (was
    `transaction::test_support::fail_commit`), which now takes `&impl InTransaction`, so it can no
    longer end an arbitrary pool session.
  - Removed near-duplicates: `sort::order_by_id` (use `order_by_column`), `ping_database` (use
    `db.ping().await.map_err(DbError::from)`), `DatabaseConfig::new` and
    `DatabaseConfig::with_credentials` (build a `DatabaseConfig` with
    `DatabaseConfigInput::resolve` or a literal, its `url` with `DatabaseUrl::credentials` or
    `.into()`), and the public `aster_forge_db_migration::utc_date_time_column_for_backend` (use
    `utc_date_time_column`).
  - `SQLite` FTS5 search is `create_sqlite_fts(manager, &configs)` / `drop_sqlite_fts`, replacing
    `sqlite_fts_up_statements` / `sqlite_fts_down_statements` + `execute_sqlite_statements(manager,
    statements, context)` (now crate-private). `create_sqlite_fts` first checks with one query that
    the `SQLite` has FTS5 and its `trigram` tokenizer (3.34.0) and refuses with a
    `DbErr::Migration` naming what is missing; a failed statement is the driver's `DbErr`,
    unchanged, instead of a `DbErr::Custom` string with the caller's context.
  - The `Database` unit struct is removed: `DatabaseConfig::opener()` returns the `DatabaseOpen`
    builder, so open with `config.opener().metrics(..).open().await`, not `Database::connect(&config)`,
    which shared its name with `sea_orm::Database::connect` (and `connect` already means
    `ForgeStore::connect`).
  - The transaction boundaries no longer require `E: Display` of the product's error.
  - The `transaction` module documents which boundary to use: writes default to
    `with_transaction_retry(RetryConfig::deadlock(), ..)` (any `PostgreSQL`/`MySQL` write may be a
    deadlock victim); plain `with_transaction` is for work that must not run twice or only reads.
    A table of the six entry points says what each guarantees, and each boundary's
    documentation starts with when to use it.
- **One `ForgeStore::connect` (breaking, #611)** — `connect(&ready, config)` is the one way to
  build a store; `connect_with` is gone, and a store without configuration (`Config = ()`) passes
  `()`: `AuditLogStore::connect(&ready, ())`. Migration, for `ForgeStore` calls only (not sqlx's
  `connect_with` or `NoSecondFactors::connect`): `Store::connect_with(&ready, config)` becomes
  `Store::connect(&ready, config)`, and `Store::connect(&ready)` becomes `Store::connect(&ready, ())`.
- **Every row lock goes through `LockingSelect` (breaking, #622)** —
  - `aster_forge_db::lock::LockingSelect` gains `one_for_update_skip_locked`,
    `all_for_update_skip_locked` (`FOR UPDATE SKIP LOCKED`; a held row is skipped without
    waiting), `one_for_share` and `all_for_share` (a shared lock). Each takes
    `&impl InTransaction` and returns a witness; on `SQLite` each is a plain read under the
    transaction's writer lock. The shared forms return the new `lock::Shared<'t, M>`, which is
    `Held` (the clock reads after it) but not a `Locked`, so a write path cannot take it. A row
    the transaction will write is locked with `one_for_update` from the start, never read
    `for_share` first (an upgrade deadlocks).
  - A read snapshot is no longer an `InTransaction`: `transaction::with_read_snapshot`'s callback
    gets `&transaction::ReadSnapshot` (only `ConnectionTrait`) instead of `&C::Transaction`, so
    locking reads, `ensure_locked`, `_in` writes, savepoints and nested boundaries refuse it at
    compile time. On `SQLite` a snapshot holds no writer lock, so a lock there protected nothing;
    on `PostgreSQL` it failed in the `READ ONLY` transaction. Reads written over
    `C: ConnectionTrait` take the snapshot unchanged; streaming (`StreamTrait`) inside a
    snapshot is no longer available. A raw write through `ConnectionTrait` still compiles there
    and never persists.
  - Clippy refuses the rest of the lock family in Forge: sea-orm `QuerySelect::{lock,
    lock_shared, lock_with_behavior}` and sea-query `SelectStatement::{lock, lock_shared,
    lock_exclusive, lock_with_behavior, lock_with_tables, lock_with_tables_behavior}`
    (aster-automation contract v0.1.6, `since: 0.1.0-beta.1`, so products get them with
    beta.1 too; the managed block in `clippy.toml`, guarded by `lock::lock_family_canary`).
  - Forge's own sites use the new forms: the account store's `lock_unheld` (which now reads the
    whole row) and email/username checks, the username-hold upkeep, the verification cooldowns,
    and the audit and mail stores' idempotency reads. The audit store's `already_present` and
    batch chunks take `&impl InTransaction` instead of any `ConnectionTrait`. The three raw
    statements with no entity (the account import's fix, the name-key fill) keep their lock
    under a statement-level `#[expect]` naming their transaction and lock order.
- **Public API audit, part 1: the db, db_migration and redis surfaces (breaking, #611)** —
  - `lock::LockingSelect::for_update_on` is no longer public (now crate-private): lock through
    `one_for_update` / `all_for_update`, in a transaction (`&impl InTransaction`), which return
    the `Locked` witness. The rest of the sea-orm / sea-query lock family (`lock`,
    `lock_with_behavior`, `lock_shared`, `lock_with_tables*`, `SelectStatement::lock_exclusive`)
    still bypasses the witness; #622 tracks closing it.
  - One path per item: `aster_forge_db::schema` is a public module (no longer `doc(hidden)`) and
    the crate root no longer re-exports its types; use `aster_forge_db::schema::{ForgeReady,
    ForgeStore, TableSpec, Verified, SchemaPreflight, StoreNotReady, …}`.
  - No cross-crate re-exports: `aster_forge_db::schema::ReverseDns` (use
    `aster_forge_utils::reverse_dns::ReverseDns`), `aster_forge_db::sort::SortOrder` (use
    `aster_forge_api::SortOrder`), `aster_forge_db_migration::ForgeReady` (use
    `aster_forge_db::schema::ForgeReady`), `aster_forge_redis::redis` and
    `aster_forge_redis::ConnectionManager` (use the `redis` crate) are removed.
  - `retry::with_retry`, its `attempt_timeout` and `DbError::Timeout` are removed: Forge retries
    whole transactions only. `RetryConfig` is the transaction runners' budget, with
    `base_delay` / `max_delay` as `Duration` (were `base_delay_ms` / `max_delay_ms`);
    `RetryConfig::connection()` and its `Default` are crate-private. The startup connect retry's
    WARN and DEBUG no longer carry an `outcome` field: without the attempt timeout it was always
    `failed`.
  - Removed for having no caller: `transaction::begin_read_snapshot` (use `with_read_snapshot`),
    `aster_forge_db_migration::verify_forge_migrations_applied` with the
    `ForgeMigrationsError::Pending` variant (use `inspect_forge_history`), and
    `sqlite_fts_up_statements_with_rowid`.
- **`aster_forge_webdav`: an exceeded quota answers 507 with `DAV:quota-not-exceeded`; the event
  sink leaves the ports; a sabre PATCH's body policy is `Stream` (breaking, #618)** — the two gaps
  left by #618's acceptance check, and the PATCH body policy.
  - `DavBackendErrorKind::InsufficientStorage` splits into `QuotaExceeded` and `StorageLimit`.
    `StorageLimit` is a server-side storage or resource limit that is neither quota nor disk (a
    walk limit, a memory budget): a plain 507 (RFC 4918 §11.5) with no RFC 4331 precondition,
    also in a COPY/MOVE/DELETE 207 entry. For `QuotaExceeded`, PUT, PATCH and MKCOL
    answer it with 507 and `<D:error><D:quota-not-exceeded/></D:error>`
    ([RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6)). A COPY or MOVE step
    reported through `DavMutationStepError::from_backend` becomes the new
    `DavMutationStepError::QuotaExceeded { role }`, and then `DavMutationFailure::quota_exceeded`,
    which carries the same precondition in its 207 entry or its direct 507; a quota refusal the
    enumerator reports while a COPY/MOVE/DELETE lists a member keeps it too. New
    `DavErrorCondition::QuotaNotExceeded`. A backend failure of a step goes through
    `from_backend`, which keeps the quota precondition and gives `StorageLimit` a plain 507.
    `DavMutationFailure::lock_path` is removed: the response composers read the failure's
    precondition themselves, and nothing else called it. There is no kind for physical storage
    that is full (`DAV:sufficient-disk-space`): no backend reports it to WebDAV yet (Drive's WebDAV
    writes map every I/O error, a full disk included, to one internal failure). Forge's own walk
    limit (more members than `maximum_directory_entries`) is a
    `DavDirectoryReadError::PageLimitExceeded` instead of a backend error kind.
  - The event sink is removed: Forge never published an event, so `DavEventSink`,
    `publish_non_authoritative`, `NoopDavEventSink` and `DavObservationError` described a port
    only the product called. The event values (`DavEvent`, `DavOperation`, `DavEventOutcome`,
    `DavOperationObservations`, `DavStreamOutcome`, `DavProtocolFailureClass`) move from
    `ports::event` to `observe`, as helpers a product uses with a sink of its own.
  - `DavCapabilitySnapshot::body_policy(Patch)` is `Some(DavBodyPolicy::Stream)` when the sabre/dav
    partial update is declared (it was `None`), so a product hands the transport's stream to
    `patch` as it does to `put`.

  | Before | After |
  | --- | --- |
  | `DavBackendErrorKind::InsufficientStorage` for a quota refusal | `DavBackendErrorKind::QuotaExceeded` (507 with `DAV:quota-not-exceeded`) |
  | `DavBackendErrorKind::InsufficientStorage` for a traversal limit or a lock/metadata budget | `DavBackendErrorKind::StorageLimit` (plain 507; from the lock port it converts to `DavLockError::LimitExceeded`, the one representation there) |
  | `DavBackendErrorKind::InsufficientStorage` for any other failure | `DavBackendErrorKind::Internal` (500) |
  | `aster_forge_webdav::ports::event::{DavEvent, ..}` | `aster_forge_webdav::observe::{DavEvent, ..}` |
  | `impl DavEventSink for S`; `publish_non_authoritative(Some(&sink), &event)` | the product's own sink type and call; no Forge trait |
- **No test hook at the logging macros' callsites (`aster_forge_logging`, #490)** — every
  `info!`/`span!`/`enabled!` expansion called `__private::prepare_callsite()`, which with
  `test-support` compiled in registered the capture's peer dispatchers. The call and the
  function are gone: the expansion is the same in every build. `CapturedLogs::new` registers the
  peers, and every `capture` / `capture_future` call rebuilds the interest cache first, so a
  callsite first hit before the capture, on any thread, macro or direct `tracing`, is still
  captured (#375 stays fixed, with one documented residual window: narrower than before for
  direct `tracing` callsites, slightly wider for the macros'; the rebuild per capture call did
  not change the middleware test binary's run time, 0.51–0.53 s on both). The test-only
  `Level::from_tracing` and `RotatedName::stem` /
  `extension` accessors are gone too. No API change.

- **`aster_forge_config`: one read path, one cache (breaking, #613)** — the public API audit of
  2026-12-09.
  - A setting has one read, `ConfigKey::read`. `ConfigValueLookup` is sealed: its method takes a
    crate-private argument, so a product can neither read a raw string through it nor implement it.
    `SyncRuntimeConfig::{get, get_model}` and `SyncConfigSnapshot::{get, get_model, values}` are no
    longer public. Products drop their `impl ConfigValueLookup for RuntimeConfig` and pass the
    `SyncRuntimeConfig` (or a snapshot) to `ConfigKey::read` and to the registry; a cross-field
    validator reads its sibling settings with `ConfigKey::read(lookup)`; "keep the last valid value"
    is a `DerivedConfig`. `SyncRuntimeConfig::snapshot` is `test-support` only (a production build
    cannot enable the feature); Drive's tests that read through `get_model`
    (`tests/storage/azure_cors.rs`, `obs_cors.rs`) read the setting's `ConfigKey`.
  - A setting is declared only in a `define_config_group!` its registry lists (the groups entry
    above), and is bound to its registry:
    `pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [..];` declares the registry and its marker
    type `Product`, and `pub const SITE_NAME: String = ("site_name", default).in_category("site")…;`
    in a group declares `pub const SITE_NAME: ConfigKey<String, Product>`. A key reads only
    `ConfigValueLookup<Product>`: `SyncRuntimeConfig<Product>`, `SyncConfigSnapshot<Product>` and
    `CONFIG_REGISTRY.lookup(test_data)` (the `HashMap` / `BTreeMap` / closure lookups are gone),
    so a key that another registry declares over the same stored key, with another type, does not
    read this cache. `ConfigKey::new` is no longer public; keys are declared only through the
    group macro. Validators and key-taking helpers name the marker; the store,
    the sync runtime and `DerivedConfig<D>` do not. Validators are `ConfigDependencyValidator<R>`; the definition's builder
    methods (`in_category`, `validated_with`, ...) are on `ConfigDeclaration<R>`, and
    `ConfigDefinition` holds the metadata; `ConfigRegistry::definitions()` is an iterator. The list
    form (`static R = [A.definition(), ..];`) and the slice form (`static R = SLICE;`) are
    removed. `ConfigCheck::cache` takes `&*arc` of the cache. **Migration:** declare the registry
    as `ConfigRegistry<Product>`, alias the cache and the snapshot (`type RuntimeConfig =
    SyncRuntimeConfig<Product>;`), move each `const KEY: ConfigKey<T> = ConfigKey::new(key,
    default);` into a group as `const KEY: T = (key, default)` with its builder calls, and wrap
    test data in `CONFIG_REGISTRY.lookup(..)`. AsterDrive's `CONFIG_REGISTRY = ALL_CONFIGS` (its
    `ConfigKey` adoption, AF #523, is still to come) is written in this form when it adopts.
    `DerivedConfig<D>` and `SystemConfigStore` are unchanged.
  - `SyncRuntimeConfig` is the only runtime cache and holds `SystemConfigEntry`: removed
    `AsyncRuntimeConfig`, `AsyncConfigSnapshot`, `RuntimeConfigRecord` and the row-type parameter
    of `SyncRuntimeConfig`, `SyncConfigSnapshot`, `Loaded`, `RuntimeConfigChange` and
    `DerivedConfig` (the cache's parameter is now its registry's marker, above, not
    `SystemConfigEntry`). `AsyncConfigStore` stays, for `ConfigCheck`.
  - `SyncRuntimeConfig::new` and `Default` are removed: the cache is made only by
    `load_at_startup`. A test's empty cache is
    `SyncRuntimeConfig::load_at_startup(Vec::new()).into_config()`.
  - One reload path, `ConfigSyncRuntime::reload_subscription` with its check and reconcile
    (#455): `ConfigReloadWorkerConfig`, `handle_config_reload_notification` and
    `ConfigSyncRuntime::worker_config` are no longer public, and
    `decode_config_reload_transport_payload` is removed (use `ConfigReloadMessage::decode`).
  - `ConfigSyncRuntime` has two constructors, `new(namespace, runtime_id, notifier)` and
    `disabled(namespace, runtime_id)`, and `build_config_sync_runtime(config, namespace,
    runtime_id)` takes the process's runtime id: the runtime id is an
    `aster_forge_utils::id::RuntimeId` everywhere, `ConfigReloadMessage.origin_runtime_id`
    included (decoding validates it). Removed: `ConfigSyncRuntime::{disabled_for_test,
    with_notifier_for_test, disabled_with_runtime_id}` and
    `build_config_sync_runtime_with_runtime_id`. Tests pass `RuntimeId::generate()`.
  - A reload message has no `source`: `ConfigNotificationSource` is removed (no receiver read
    it), `publish_reload(keys)` takes only the keys, and a subscription yields the
    `ConfigReloadMessage` (`ConfigChangeEvent`, an enum of one variant, is removed). Drive's
    `Other("storage_topology")` / `Other("user_policy_group")` and every `Api` / `Cli` argument go.
  - A notification is read only by `reload_subscription`: `ConfigNotification::recv` and
    `ConfigSyncRuntime::notifier()` are no longer public. A test reads what a write published with
    `InMemoryConfigNotifier::published()` (feature `test-support`), a `PublishedReloads` with
    `next().await` and `try_next()`. Drive's CLI tests (`subscribe()` + `recv()` +
    `reload_message()`) and its `SubscriptionProbe` move to `published()`; a test double that
    records published keys (`RecordingNotifier`) still implements `ConfigChangeNotifier`.
  - `[config_sync].backend` is `ConfigSyncBackend { Disabled, Redis }`: exactly `"disabled"` (the
    default) or `"redis"`. Any other value, including `""` and `"none"`, which were read as
    disabled, refuses startup with `config_sync.backend must be "disabled" or "redis"` (the value
    is never quoted). `CONFIG_SYNC_BACKEND_DISABLED`, `CONFIG_SYNC_BACKEND_REDIS` and
    `ConfigSyncConfig::default_backend` are removed.
  - Observations: `ConfigReloadObservation.source` and `.status` are the enums
    `ConfigReloadSource { Notification, PeriodicCheck }` and `ConfigReloadStatus { Ok, Error }`
    (their `as_label()` gives the old `pubsub` / `periodic_check` and `ok` / `error`). The
    connection observer is `aster_forge_events::EventConnectionObserver` with
    `EventConnectionObservation` (`backoff` is a `Duration`); `ConfigSyncConnectionObservation`
    and `ConfigSyncConnectionObserver` are removed.
  - Write entries (#613). `ConfigRegistry::storage_value(lookup, key, &str)` is the write entry
    for a stored string, registered key or custom: the helper both products wrote
    (`contains_key ? normalize_value : custom_value`, AsterDrive and AsterYggdrasil
    `src/config/system_config.rs`), moved into Forge; delete it there.
    `SystemConfigUpsert.value` is an owned `StorageValue` (`SystemConfigUpsert` has no lifetime),
    so a test helper can return an upsert. `rewrite_value_in`'s closure returns the rewritten
    storage string (`Option<String>`), which the store checks with its registry in the
    transaction: a refusal is `SystemConfigStoreError::RefusedValue` instead of a value the
    closure could only drop with `.ok()`. `ensure_system_value_if_missing(key, value)` takes the
    key and the storage string and checks it in its own transaction, reading the stored rows only
    when the setting has a dependency validator, so a product no longer reads the whole table for
    one seed. `ConfigRegistry::custom_value` is no longer public: `storage_value` makes a custom
    key's value. Removed: `ConfigRegistry::validate_value_structure` (only a structure check; use
    `validate_storage_value(value_type, value)`), `ConfigRegistry::value_to_normalized_storage`
    (use `value_to_storage_for_key`), `SystemConfigStoreError::RewriteKeyMismatch`.
  - A registry key that is empty or only whitespace (as `str::trim` sees it) no longer compiles:
    `define_config_registry!`'s check used `is_empty` while the runtime check used
    `trim().is_empty()`, so `" "` compiled and refused startup. The runtime check is gone with
    `ConfigRegistry::validate_unique_keys`, and `ConfigDefinitionProblem::{EmptyKey,
    DuplicateKey}` with it.
  - One way to present a value and one audit string: `SystemConfigEntry::present` and
    `config_value_audit_string`. `present_config_value`, `ConfigValue::from_storage_lossy` and
    `ConfigValue::to_audit_string` are no longer public (AsterYggdrasil's one
    `to_audit_string()` in `services/ops/config/system.rs` becomes `config_value_audit_string`).
  - `GeneratedSecret::generate` is a `fn() -> String` and `SectionTransform::transform` (the
    `TransformFn` type) a `fn(&mut dyn TableLike) -> Result<(), TransformRefusal>`: a declaration
    is a constant whose function captures nothing. Pass the function or a non-capturing closure
    without `&` (AsterYggdrasil `src/config/loader.rs`).
  - No test code in the production paths (#613): the `config.toml` write path takes its test
    hooks through a crate-private trait whose production implementation does nothing (the
    `#[cfg(test)]` directory-sync failure field and branch are gone), and the reload
    subscription's reconnect policy is a constructor argument instead of a `#[cfg(test)]`
    setter. No public API change.
  - Startup notes flow from the loader to `Logging::init`, with no way to start empty next to a
    loader (#613; both products' adoption made the notes reach only stderr by creating their own
    collector in the loader and an empty one at `init`). `migrate_config` returns the
    `StartupNotes`; `migrate_config_read_only` returns `ReadOnlyConfig { content, notes }`;
    `ensure_generated_secrets` takes the notes by value (run it after `migrate_config`) and its
    `GeneratedSecretsReport` hands them back with the content, `into_parts() -> (String,
    StartupNotes)`, the one way to take the report apart (`content()` and `into_notes()` are
    gone), so a loader that loads the content holds the notes. No function takes `&mut
    StartupNotes` any more. `StartupNotes` is `must_use`, and `StartupNotes::new()` / `Default`
    are removed: a product's loader returns the notes with its config, and `main` passes them to
    `Logging::init`. A program that does no configuration file work (an example, a tool) uses
    `StartupNotes::without_config_file()`. The stderr-on-drop backstop is unchanged.
    `GeneratedSecretsReport` is no longer `Clone`.
  - `aster_forge_events::EventConnectionObserver` no longer needs feature `redis`, and
    `aster_forge_utils::id::RuntimeId` has validated serde impls (feature `serde`).
- **One credentialed URL type, `aster_forge_utils::url::CredentialedUrl` (breaking,
  `aster_forge_utils`, `aster_forge_db`, `aster_forge_redis`, `aster_forge_cache`,
  `aster_forge_events`, `aster_forge_config`, #626)** — `aster_forge_db::DatabaseUrl`,
  `aster_forge_redis::RedisEndpoint`, `aster_forge_cache::CacheEndpoint` and
  `aster_forge_config::ConfigSyncEndpoint` were one shape, `Url(String) | Credentials { base_url,
  username, password }`, with four redacting `Debug`s and four resolutions. They are one type,
  with no aliases: serde (utils feature `serde`: a string or a table; the table refuses any key
  but `base_url`, `username` and `password`, naming it, so a misspelled `pasword` no longer
  connects without a password; the `Credentials` form never serializes its username or
  password, the `Url` form serializes as written, so a loaded configuration must never be
  serialized into output), a
  redacting `Debug`, `Default` (an empty `Url`), `From<String>` / `From<&str>`, `as_url()`,
  `is_blank()` and `resolve(field)`. **Configuration files and environment variables are
  unchanged**: the same string or inline table, the same keys.
  - Removed with the types: the `url()` / `credentials()` constructors and `as_url_mut()` (match
    on `CredentialedUrl::Url`). A credentialed database URL is the
    `CredentialedUrl::Credentials { base_url, username, password }` literal in `DatabaseConfig`'s
    `url` (#611 removed `DatabaseConfig::new` and `with_credentials`).
  - `aster_forge_redis::client(&endpoint, field)` takes the configuration key it reports.
    `RedisEventBus::from_url` + `::from_credentials` are one `RedisEventBus::open(&endpoint,
    field, topic)`, and `RedisConfigChangeNotifier::from_url` + `::from_credentials` one
    `RedisConfigChangeNotifier::open(&endpoint, field, topic)`.
  - A blank URL (the `Default`) never starts a component: the database (`EmptyUrl`, now naming
    `database.url`), the cache (`cache.endpoint`; `FallbackToMemory` does not start on the
    fallback for it), config sync (`config_sync.endpoint`), a Redis client and an event bus all
    refuse it with the configuration key.
  - Product adoption (Drive, Ygg, Gate; ACME uses none): rename the types in
    `src/config/schema.rs` / `deployment.rs` / `loader.rs` and the CLI database helpers; replace
    the `cache_endpoint_is_blank` / `config_sync_endpoint_is_blank` helpers with `is_blank()`;
    Gate `src/config/loader.rs:102` `as_url_mut()` becomes `if let CredentialedUrl::Url(url) =
    &mut config.database.url`; Drive `src/services/events/storage_change/transport.rs:29` becomes
    `RedisEventBus::open(&config.endpoint, "config_sync.endpoint", topic)`.
- **`aster_forge_webdav`: one checked capability entry, one metadata model, a lock that stores
  its expiry only, and a directory enumerator that pages resolved targets (breaking, #619)** —
  four port shapes had two ways to say one thing, and one of them bypassed a check.
  - `plan_capabilities::<Provider>(declaration)` is the one entry: it checks the declaration
    against `Provider::Profile` (compliance classes, RFC packages, partial updates and their
    range write), then the protocol rules. The unchecked `plan_capabilities(declaration)` was
    public and was the path a product used for PROPFIND children, so a declaration could
    advertise past the compile-time profile. `DavCapabilityProvider` keeps only `type Profile`:
    `capabilities(target, context)`, `DavCapabilityTarget`, `DavCapabilityContext`,
    `plan_capabilities_with_provider`, `DavCapabilityEvaluationError`,
    `transport::actix::capability_snapshot` and `capability_evaluation_error_response` are
    gone. Fail fast: new `validate_capabilities::<Provider>(declarations)` plans every
    declaration a product can produce; call it at startup and on every configuration reload. A
    refused declaration a request meets anyway answers 500 through
    `capability_plan_error_response`, which logs the first refusal of a run at ERROR with the rule
    it broke.
  - `DavMetaData` is the one metadata model. `DavLivePropertyValueSnapshot` returns
    `metadata() -> Option<&Self::Metadata>` and `display_name()`, and
    `DavLivePropertyMetadata` is gone. `etag()` returns a `DavEntityTag`: the bare opaque value
    of a strong tag ([RFC 9110 §8.8.3](https://www.rfc-editor.org/rfc/rfc9110#section-8.8.3)
    `etagc`, visible ASCII except `"`), so a quoted, weak or `obs-text` tag is refused where the
    backend makes it. Forge renders it the same way for the `ETag` header, `DAV:getetag`
    ([RFC 4918 §15.6](https://www.rfc-editor.org/rfc/rfc4918#section-15.6): "MUST" be the same)
    and the `If-Match`, `If-None-Match` and `If` comparisons; `DavConditionalResource::etag` and
    `DavIfResourceState::etag` carry the same type.
    `len` is `content_length`; `modified()` and `created()` return `Option<SystemTime>` (reading
    fetched metadata does not fail; `created` defaults to `None`); `content_language()` is new;
    `is_empty` and `is_file` are gone. `DavDownloadPlanError::Backend` is gone with the fallible
    read.
  - `DavLock` drops `timeout` and stores `path: DavPath` instead of `Box<DavPath>`.
    `DAV:timeout` is "the number of seconds remaining before a lock expires"
    ([RFC 4918 §14.29](https://www.rfc-editor.org/rfc/rfc4918#section-14.29)): Forge computes it
    from `timeout_at` and the lock port's `now()`, saturating at zero, rounded up so a live lock
    never reads `Second-0`, and at most 2^32-1
    ([§10.7](https://www.rfc-editor.org/rfc/rfc4918#section-10.7)). LOCK reads the clock before
    the lock commits, so nothing fails once it has. There is one way to render an `activelock`:
    `DavLivePropertyValueSnapshot::active_locks` returns `DavActiveLocks::new(&locks, now,
    prefix)` over `DavLock` values, and `DavLockXml` (now crate-private),
    `lock_discovery_element`, `dav_lock_discovery_element` and `dav_lock_response_element` are no
    longer public.
  - `DavDirectoryEnumerator: DavResolve` pages a resolved `Self::Target`. `type Collection` and
    `collection_at(&DavPath)` were a second resolution entry; the recursive executor resolves
    each collection it lists once through `DavResolve::resolve`.

  | Before | After |
  | --- | --- |
  | `plan_capabilities(declaration)` / `plan_capabilities_with_provider(&p, &target, &context)` | `plan_capabilities::<P>(declaration)` |
  | `impl DavCapabilityProvider for P { type Profile = ..; async fn capabilities(..) }` | `impl DavCapabilityProvider for P { type Profile = ..; }`; the declaration is the product's own method |
  | `fn metadata(&self) -> DavLivePropertyMetadata<'_>` with a quoted etag | `type Metadata = M; fn metadata(&self) -> Option<&M>` + `fn display_name(&self)` |
  | `fn len / modified -> Result / created -> Result / is_empty / is_file` | `fn content_length / modified -> Option / created -> Option` |
  | `DavLock { path: Box::new(p), timeout: Some(d), timeout_at, .. }` | `DavLock { path: p, timeout_at, .. }` |
  | `fn active_locks(&self) -> &[DavLockXml]` built by the product | `fn active_locks(&self) -> DavActiveLocks<'_>`: `DavActiveLocks::new(&locks, now, prefix)` |
  | `fn etag(&self) -> Option<String>` (bare, quoted or weak) | `fn etag(&self) -> Option<DavEntityTag>` (`DavEntityTag::new(bare)?`) |
  | runtime-only refusal of a declaration | `validate_capabilities::<P>(every declaration)` at startup and on reload |
  | `type Collection = C; fn collection_at(&path)` | `DavDirectoryEnumerator: DavResolve`; pages take `&Self::Target` |

- **`aster_forge_webdav`: partial updates run in Forge through one range write; `X-Update-Range`
  moves to PATCH as sabre/dav defines it (breaking, #618)** — the random-write port had no caller
  in Forge: a declared partial update was planned and handed to the product, and
  `X-Update-Range` was a PUT header that no specification defines.
  - A `Content-Range` PUT ([RFC 9110 §14.5](https://www.rfc-editor.org/rfc/rfc9110#section-14.5),
    grammar [§14.4](https://www.rfc-editor.org/rfc/rfc9110#section-14.4)) now runs in
    `methods::put::put`: when the product declares `DavPartialPutCapability::ContentRangeBytes`,
    the content replaces the named range of the existing representation and the answer is 204;
    otherwise 400, as §14.5 asks; a missing target is 409. A body that does not fill its range
    exactly is 400 and changes nothing.
  - New `methods::patch::patch(filesystem, lock_system, &request, principal, &snapshot, body,
    prefix) -> DavResponse` runs the sabre/dav partial update: PATCH
    ([RFC 5789](https://www.rfc-editor.org/rfc/rfc5789)) with `Content-Type:
    application/x-sabredav-partialupdate` and `X-Update-Range`. **Not an RFC**: its only
    specification is the sabre/dav documentation, "HTTP PATCH support"
    (<https://sabre.io/dav/http-patch/>), which Forge follows: `bytes=S-E`, `bytes=S-`, `bytes=-N`,
    `append`; 400, 411, 415 (with the snapshot's `Accept-Patch`; a `Content-Type` with
    parameters is another type, as sabre/dav compares it), 416; 404 for a missing target
    ([RFC 5789 §2.2](https://www.rfc-editor.org/rfc/rfc5789#section-2.2), "Resource not found");
    gaps read as zero bytes; 204.
    `DavPrivateUpdateRangeCapability::XUpdateRange` now declares it: it requires PATCH among the
    methods (`DavCapabilityPlanError::PrivateUpdateRangeWithoutPatch` replaces `…WithoutPut`), adds
    the media type to `Accept-Patch` and `sabredav-partialupdate` to `DAV`. A PUT with
    `X-Update-Range` is 400 instead of a planned private update. New constant
    `methods::patch::SABREDAV_PARTIAL_UPDATE`.
  - Both run in the order of RFC 9110 §13.2.1 (405, the request's own 400/411/415/416, 409, 428
    for a required strong `If-Match`, 423, 412) and bind a conditional update to the evaluated
    representation with `DavWriteMode::ReplaceUnchanged`, checked where it commits.
  - `DavRandomWriteSystem` is folded into `DavWriteSystem`: `type RangeHandle:
    DavRandomWriteHandle` and `open_range_write(target, mode, options)`. A backend without
    partial updates writes `type RangeHandle = DavNoRangeWrite;`. `DavRandomWriteHandle` gains
    `current_length()` and `const IMPLEMENTED` (false only for `DavNoRangeWrite`), and
    `write_at` beyond the end leaves a gap of zero bytes.
  - Fail fast: `DavPartialPutSupport` and `DavPrivateUpdateRangeSupport` name the write port
    that runs the update (`type Writes: DavWriteSystem`), and a snapshot that declares a partial
    update whose port has `RangeHandle = DavNoRangeWrite` refuses to build
    (`DavCapabilityPlanError::PartialUpdateWithoutRangeWrite`, naming `open_range_write`), a
    static check instead of a 405 or 500 on every request.
  - PATCH has one entry, `methods::patch::patch`, and product-declared RFC 5789 formats are
    gone until their port: `plan_patch_request`, `DavPatchPlan`, `DavPatchPlanError`,
    `patch_plan_error_response`, `DavPatchCapability`, `DavPatchFormat`, `DavPatchBodyPolicy`,
    `DavWriteCapabilities::patch`, `DavPatchSupport`, `DavWithPatch`,
    `DavCapabilityProfile::PATCH` and the plan errors `PatchFormatsWithoutMethod`,
    `InvalidPatchMediaType`, `DuplicatePatchMediaType` and `PatchExceedsProfile`. No port applies
    a product's patch document yet, and Forge leaves no PATCH for a product to run itself. The
    `DavPatchSystem` port adds the declaration back with a real format (AsterForge #631,
    0.1.0-beta.2).
  - `DavPutWritePlan::PrivateUpdateRange` and the 501 for declared partial updates are gone.

  | Before | After |
  | --- | --- |
  | `impl DavRandomWriteSystem for Fs { type Handle = H; fn open_random_write(&path, options) }` | in `impl DavWriteSystem for Fs`: `type RangeHandle = H; fn open_range_write(&target, mode, options)` |
  | `impl DavWriteSystem for Fs { type Handle = H; .. }` without partial updates | add `type RangeHandle = DavNoRangeWrite;` |
  | `PUT` + `X-Update-Range`, product-interpreted | `PATCH` + `Content-Type: application/x-sabredav-partialupdate` + `X-Update-Range`, run by `methods::patch::patch` |
  | `DavCapabilityPlanError::PrivateUpdateRangeWithoutPut` | `DavCapabilityPlanError::PrivateUpdateRangeWithoutPatch` |
  | `impl DavPartialPutSupport for P {}` / `impl DavPrivateUpdateRangeSupport for P {}` | `impl DavPartialPutSupport for P { type Writes = Fs; }` (same for the other) |
  | `DavPatchCapability::Formats(..)`, `plan_patch_request(..)` + product PATCH, `DavWithPatch` | none in beta.1; `DavPatchSystem` (#631) |

- **`aster_forge_webdav`: PUT and MKCOL run in Forge; one resolution serves the whole request; a
  refused COPY or MOVE step names its side from its lock (breaking, #618)** — a product resolved
  the request's path for its capability snapshot and again for the request resource, and ran the
  PUT and MKCOL sequences (preconditions, parent, `If`, locks, write, status) in its own handlers.
  - New `methods::put::put(filesystem, lock_system, &request, principal, &snapshot, body, prefix)
    -> DavResponse` runs a PUT ([RFC 9110 §9.3.4](https://www.rfc-editor.org/rfc/rfc9110#section-9.3.4),
    [RFC 4918 §9.7](https://www.rfc-editor.org/rfc/rfc4918#section-9.7)) in the order of
    RFC 9110 §13.2.1: 405 for an undeclared PUT before any backend read, 409 without a parent
    collection (§9.7.1), 405 for a collection (§9.7.2), 423 for the resource's or the parent's
    locks, then the preconditions (`If`, `If-Match`, `If-None-Match`, `If-Unmodified-Since`: 412),
    then `open_write`, every chunk of `body`, and `finish`; 201 with `Content-Location` or 204. A body that fails to read aborts the write (400). A declared partial
    update answers 501 until its runner follows. `plan_put_request`, `DavPutPlan`,
    `DavPutWritePlan`, `DavPartialPutPlan`, `DavPutResourceState`, `DavPutPlanError`,
    `put_plan_error_response` and `put_success_response` are crate-private.
  - New `methods::resource::mkcol(filesystem, lock_system, &request, principal, prefix) ->
    DavResponse` runs a MKCOL ([RFC 4918 §9.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.3)):
    405 for a mapped URL or the mount root, 409 without a parent collection, 423 for the parent's
    locks, 412 for `If` and for the RFC 9110 preconditions against the unmapped target (any
    `If-Match` is false, §13.1.1), then `create_dir`; 201 with `Content-Location`, every response
    `no-store`. A LOCK that creates a resource now checks the parent's locks (423) before its `If`
    header (412) too.
    `validate_collection_create_target` and `collection_created_response` are crate-private.
  - `DavWriteSystem: DavFileSystem` and `DavRandomWriteSystem: DavFileSystem`; `open_write`,
    `open_random_write` and `DavFileSystem::create_dir` take the resolved target instead of a path.
    `DavWriteOptions::checksum` (never read) is removed. `DavWriteMode<'a, M>` is the state the
    preconditions were evaluated against: `CreateOrReplace`, `CreateOnly`, `ReplaceOnly` (`If-Match:
    *` alone), or `ReplaceUnchanged(&metadata)`, the metadata Forge read and evaluated `If-Match`,
    `If-None-Match`, `If-Unmodified-Since` or an untagged `If` entity tag against. The backend
    commits only if it still holds, else `DavWriteError::PreconditionFailed` (412, RFC 9110
    §13.1.1), so a write landing between the evaluation and the commit is not lost.
  - `DavRequestResource::resolve(resolver, &head)` is replaced by
    `DavRequestResource::bind(&head, target) -> Result<_, DavTargetMismatch>`: the product resolves
    the request's path once, from `DavRequestTarget::target()`, before the head exists (its
    capability snapshot needs it), and binds that one target to the parsed head.
  - `DavMutationStepError::Locked(DavLockRefusal)` no longer takes a side: Forge reads it from the
    resource whose check the lock refused (RFC 4918 §9.8.5, §9.9.4): a COPY's is the destination's;
    a MOVE's is the source's when it is the source or its parent (§7.4), else the destination's.
    `DavMutationStepError::locked(role, refusal)` is removed. `DavLockRefusal`'s variants carry
    `checked`, the resource whose check the lock refused, which
    `DavBlockingLock::refusal(&lock_root, &checked)` fills in; Forge reads the side from it, so a
    shared lock cleared at the source and refusing at the destination is reported under the
    destination.
  - New `transport::actix::body_stream(&mut payload)` and `transport::axum::body_stream(body)`: the
    request content as the stream `put` writes. `transport::actix::parent_collection_error_response`
    is replaced by `methods::resource::parent_collection_error_response`.

  | Before | After |
  | --- | --- |
  | the product's PUT handler (metadata, `plan_put_request`, `resolve_mutation_credentials`, locks, `open_write_with_precondition`, chunk loop, `put_success_response`) | `methods::put::put(&fs, &locks, &resource, principal, &snapshot, transport::actix::body_stream(&mut payload), prefix)` |
  | the product's MKCOL handler | `methods::resource::mkcol(&fs, &locks, &resource, principal, prefix)` |
  | `open_write(&path, mode, options)` / `create_dir(&path, credentials)` | `open_write(&target, mode, options)` / `create_dir(&target, credentials)` |
  | `DavWriteOptions { checksum: None, .. }` | `DavWriteOptions { expected_length, credentials }` |
  | `DavWriteMode::ReplaceOnly` for any `If-Match` | `DavWriteMode::ReplaceUnchanged(&metadata)` unless `If-Match: *` alone |
  | `DavRequestResource::resolve(&fs, &head)` | `DavRequestResource::bind(&head, target)` with the target resolved before the head |
  | `DavMutationStepError::locked(role, refusal)` | `DavMutationStepError::Locked(refusal)` |
  | `DavLockRefusal::TokenNotSubmitted { lock_root }`, `blocking.refusal(&lock_root)` | `DavLockRefusal::TokenNotSubmitted { lock_root, checked }`, `blocking.refusal(&lock_root, &checked)` |

- **The Actix and Axum middleware adapters behave alike (breaking, `aster_forge_middleware`,
  follow-up of #615)** — the behaviour lives in the framework-neutral core and both adapters only
  translate request parts and responses; a shared test suite (`contract_tests::parity`,
  `tests/cors_rejection_contract.rs`) runs the same requests through both.
  - **Trust is explicit on both.** Actix no longer derives the request origin from
    `connection_info()`, which trusted the request's `Host`, `Forwarded` and `X-Forwarded-*`
    headers. CORS: `cors::actix::RuntimeCorsConfig::request_origin(resolver)` (default `None`,
    no same-origin bypass), as on Axum. CSRF: `csrf::actix::ensure_request_source_allowed(
    &HttpRequest, &RequestSourcePolicy)`, as on Axum (whose function now takes the request, not
    its headers); `RequestSourcePolicy { own_origin, public_site_origins, mode }` moves to `csrf`.
    `OwnOrigin::Configured { scheme, host }` is the product's configured public origin;
    `OwnOrigin::RequestHost` is the `Host` the request arrived with (never `Forwarded` /
    `X-Forwarded-*`), for a product without a configured public origin yet, so a fresh install
    can still log in and save its public URL. AsterDrive `src/api/middleware/auth.rs:80` and
    `src/api/routes/auth/{external_auth,mfa}.rs`, and AsterYggdrasil
    `src/api/middleware/csrf/mod.rs:108-128`, build the policy from their runtime public site URL
    (`Configured`) or, while it is empty (the default), `RequestHost`; their `RuntimeCorsConfig`
    (Drive `src/api/middleware/cors/mod.rs:19`, Ygg `:52`) adds a `.request_origin(..)` that
    returns the configured origin, or the request's `Origin` when its host equals the `Host`.
    Before, any client could claim a same origin by sending `X-Forwarded-Host`.
  - **The IP rate limit's rejection is the same value.** The Actix rejection factory and
    `RateLimitKeyExtractor::exceed_rate_limit_response` receive the `RateLimitRejection` (wait and
    reason: `QuotaExhausted` / `NoDecision`) instead of the seconds, like the Axum mapper; the
    builder already carries `Retry-After`. AsterDrive and AsterYggdrasil
    `build_ip_rate_limit_config_with_rejection_response(.., |retry_after, response| ..)` become
    `|rejection, response| ..` with `rejection.retry_after_seconds()`.
  - **Client IP:** `client_ip::actix::{direct_peer, client_ip}` join `real_ip_from_headers`, as on
    Axum, over one core resolution; a request without a peer (a Unix socket) has no client IP and
    shares the `client_ip::MISSING_PEER_KEY` rate-limit bucket on both.
  - **One `RequestId`:** `request_id::RequestId` (private field, `as_str()`) replaces
    `request_id::actix::RequestId(pub String)` and `request_id::axum::RequestId(pub String)`.
  - Axum resolvers return `Result<_, Response>` (no `Box<Response>`).
  - `TrustedProxyIpKeyExtractor::is_trusted` and `::real_ip` are removed: twins of
    `TrustedProxies::contains` and `client_ip::actix::real_ip_from_headers`, unused by the
    extractor itself and by every product.

- **One audit runtime component (breaking, #606)** — `aster_forge_audit` offered eight ways to put
  audit into the runtime graph (`audit_component`, `audit_component_infallible`,
  `shutdown_audit_component`, `server_start_audit_component`, `server_shutdown_audit_component`,
  `audit_manager_component`, `audit_writer_component`, `audit_component_with_writer`), with
  async closures for the lifecycle records and the flush. `AuditComponent::new(writer, after,
  state, lifecycle_entry)` (feature `store`) replaces all of them: one component,
  `AUDIT_COMPONENT` (`audit`), that starts the writer, records the start entry, and at shutdown,
  after every component in `after`, records the shutdown entry and drains the writer
  (`.drain_timeout(..)`, default `DEFAULT_AUDIT_DRAIN_TIMEOUT` = 5 s). The lifecycle entries are
  values: `lifecycle_entry` is a plain `fn(&S, ServerLifecycle) -> Option<AuditLogCreate>` (`None`
  when the product's audit scope is off). Policy: a start entry the writer refuses fails the
  required phase `server_start_audit` and the runtime does not start; an entry kept for a retry
  (`DirectFailed`, `DirectPending`) does not; a failed shutdown entry is logged at WARN and the
  drain goes on. Removed: the eight functions, `AUDIT_LOGS_COMPONENT`, `AUDIT_MANAGER_COMPONENT`
  and `AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE` (the drain phase is `AUDIT_WRITER_DRAIN_PHASE`).
  Migration: register `AuditComponent`, name `AUDIT_COMPONENT` among the database component's
  dependencies, and turn the start and shutdown hooks into one entry-building function.
- **`finish_audit` keeps the service's error typed (breaking, #606)** — it took and returned
  `io::Error` and rendered the service error, the count and the recovery path into one string.
  It is now generic over the service's error `E` and returns `AuditFinishError<E>`: `Service(E)`,
  `Preserved { path, remaining, service: Option<E> }`, `PreserveFailed { remaining, source,
  service }` and `DrainTimeoutOutOfRange`, with fixed `Display` text and the errors as sources.
- **The account flows take the process's audit store (breaking, #606)** —
  `FlowStores::connect(&ready, window, token_keys, cooldown_key, instance, &audit_store,
  second_factors)`: `audit_store` is the store the product's `AuditWriter` was built on. The
  flows connect its handles (`AuditLogStore::handles()`) over `ready`, so a `ready` without the
  audit tables is refused at startup and the flows' audit rows land in the database of their
  transactions.
- **`AuditWriter` takes everything from its store (breaking)** — `AuditWriter::new(store)` and
  `with_config(store, config, overflow, events)` no longer take `&DbHandles`. The store holds
  them: `AuditLogStore`'s configuration is the `DbHandles` the product migrated over, so connect
  it with `AuditLogStore::connect(&ready, db_handles.clone())`.
- **`AuditWriterSnapshot` moved the writer's fields under `.writer` (breaking, #457 note)** — the
  #457 entry gave `.writer.persisted` as the example; every buffered-writer field moved, including
  the overflow record's last failure: `snapshot.direct_failure` is now
  `snapshot.writer.direct_failure` (set while the writer retries that record).
- **One way to build each runtime component (breaking, #608, API audit #6–#8)** — removed the
  `_after` twins and their plain forms: `database_component`, `database_component_after`,
  `database_health_component`, `shutdown_resource_component`, `shutdown_resource_component_after`,
  and in `aster_forge_cache` `cache_health_component`. Use the types:
  `DatabaseRuntimeComponent::new(handles, after)` and `ShutdownResourceComponent::new(name, kind,
  phase, after, resource, shutdown)` (the dependency list is always explicit, `&[]` for none; both
  can be passed to `.component(..)` as they are), `DatabaseHealthComponent::new(db)` and
  `CacheHealthComponent::new(cache)` (register with `register_bundle`).
  `RuntimeComponentRegistry` lost its forwarders and second registration forms
  (`component_startup`, `component_health_with_options`, `component_task`, `component_shutdown`,
  `component_shutdown_once`, `configured`, `configure`, `health_registry`, `health_registry_mut`):
  register through `registry.component(name).kind(..).startup / health / task / shutdown /
  shutdown_once(..)` and `register_bundle`. `RuntimeComponentBuilder::health_with_options` is now
  `health(check_name, options, check)`, the one health registration. Removed or made private,
  none with a caller outside the crate: `HealthCheckRegistry` and `HealthCheckRegistryBuilder`
  (with `register_required`, `register_optional`, `register_with_options`), `StartupCoordinator`,
  `ShutdownCoordinator`, `run_required_startup_phase`, `run_optional_startup_phase`,
  `StartupPhaseOutcome`, `ServiceLifecycle`, `wait_for_termination_signal`,
  `spawn_termination_signal_handler`, `TerminationSignal`, `RuntimeSignalError` and
  `log_shutdown_report`. `AsterRuntime::builder().component(..)` is the one way to run phases.
- **One way to add a component (breaking, #608 review)** — `runtime_component(..)` and
  `RuntimeComponentBundleRegistration` are removed: wrapping a component that needs the runtime's
  shutdown token in them compiled and silently gave it a token nothing cancels. Every component is
  a `RuntimeComponentBundle` (Forge's component types and closures
  `|registry: &mut RuntimeComponentRegistry| { .. }`) and goes to `.component(x)` as it is, through
  one blanket `AsterRuntimeComponent` impl; do not implement `AsterRuntimeComponent` for a bundle.
  A component that runs work takes the runtime's token from
  `RuntimeComponentRegistry::shutdown_token()`. `RuntimeComponentBundle::register` takes a
  `Registration` only `aster_forge_runtime` builds: implement it, register with
  `registry.register_bundle(x)`. `RuntimeComponentRegistry::startup()` and `shutdown()` are
  crate-private; graph tests run `AsterRuntime::builder()` with a service that returns, and record
  events in their phases (`run_health` stays public). `BackgroundTaskComponent` and
  `AuditComponent` are bundles only. `runtime_component_with_shutdown` is removed: the registry's
  `shutdown_token()` is the one way to get the token. `try_runtime_component_with_shutdown` now
  takes only a `RuntimeServiceComponent` factory (a service whose construction can fail); an
  infallible service is `RuntimeServiceComponent::new(.., CancellationToken::new(), ..)`.
- **No shutdown audit entry without a start entry (#606 review)** — `AuditComponent` writes the
  shutdown entry only once a start entry was produced and recorded (accepted or kept for a
  retry): neither a startup that aborted before it nor a declined start entry (`None`) leaves a
  shutdown entry without a start.
- **The mail outbox is its own runtime component (breaking, #605)** — products wired the
  dispatcher in five steps: a `TaskWakeup` of their own, `MailOutboxConsumer::new(store, config,
  handler, wakeup)`, a runner in a background-task group, and `mail_outbox_component(resources,
  drain)` with a closure calling `consumer.drain()`. Now it is three: implement
  `MailOutboxHandler`, register `consumer.component(config, after)` (feature `runtime-component`,
  which now implies `store`), and notify `consumer.wakeup()` after an enqueue commits.
  `MailOutboxConsumer::new(store, config, handler)` owns its wakeup (`wakeup()` returns the same
  `TaskWakeup` type the account flows take). The component, `MAIL_OUTBOX_COMPONENT`, runs the
  runner, stops its claiming when the service stops, and at shutdown, after every component in
  `after`, joins the runner and drains (`MAIL_OUTBOX_DRAIN_SHUTDOWN_PHASE`); `status()` is the
  runner's status. Removed: `mail_outbox_component`; `MailOutboxConsumer::drain` is
  crate-private, and so is its `TaskConsumer` implementation: `component` is the only way to run
  the dispatcher (a `BackgroundTaskComponent` group would run it without the drain). Tests step
  it through `task_consumer()` (feature `test-support`). The dispatcher (`MailOutboxConsumer`, `MailOutboxHandler`,
  `MailOutboxDelivery`, the store's claims and marks) now exists with `runtime-component`; `store`
  alone is the enqueue and read side.
- **`aster_forge_webdav`: LOCK and UNLOCK run in Forge; the ports have one error type and one future
  style (breaking, #618)** — a product implemented the lock port and then wrote the whole LOCK
  sequence again in its handler (parse, `If`, the parent's locks of a lock that creates a resource,
  the acquisition, the error responses), and Forge's own tests wrote it a third time. Now Forge runs
  the method and the product implements only the port.
  - New `methods::lock::lock(filesystem, lock_system, &request, principal, body, maximum_timeout,
    prefix) -> DavResponse` runs a LOCK as [RFC 4918 §9.10](https://www.rfc-editor.org/rfc/rfc4918#section-9.10)
    describes it: 403 for an anonymous principal (§6.4), the `Timeout` negotiation (§10.7), a
    refresh without a body naming one token in `If` (§9.10.2, `Depth` ignored as it MUST be), a
    new lock from `DAV:lockinfo` with `Depth` 0 or infinity (§9.10.3), the `If` header (412), the
    parent's locks of a lock on an unmapped URL (§7.3, §7.4), then the port, and every status of
    §9.10.6: 200/201 with `Lock-Token`, 423 `no-conflicting-lock`, 412
    `lock-token-matches-request-uri`, 409, and 507 for a full lock store (§11.5). Every response is
    `no-store` (§9.10).
  - New `methods::lock::unlock(filesystem, lock_system, &request, principal, prefix) ->
    DavResponse` runs an UNLOCK (§9.11): 400 without a Coded-URL `Lock-Token`, the `If` header,
    403 for a principal that neither created the lock nor passes `may_remove_lock`, 409
    `lock-token-matches-request-uri`, 204.
  - Removed: `plan_lock_request`, `DavLockPlan`, `DavLockPlanError`, `refresh_lock`, the typed
    `unlock`, and the response builders `lock_acquire_success_response`,
    `lock_refresh_success_response`, `lock_acquire_conflict_response`,
    `refresh_token_mismatch_response`, `unlock_token_mismatch_response`, `lock_forbidden_response`,
    `unlock_success_response`, `lock_limit_response`, `lock_xml_error_response`; and from
    `wire::headers`, `parse_lock_depth`, `parse_lock_timeout` and `parse_lock_token_header`. A
    product that refused lock management before calling Forge answers with its own 403.
  - `DavRequestHead` keeps privately the few headers the method runners read later (`Depth`,
    `Timeout`, `Lock-Token`, and a write's representation and conditional headers), never
    `Authorization` or `Cookie`, so logging a head prints no credentials. It no longer parses a
    LOCK's `Depth` (`depth` is `None` for a LOCK): a refresh must ignore it, and only the body says
    whether a LOCK is one.
  - A depth-infinity LOCK refused by a lock on a member answers 207 with 423 for the member and 424
    for the Request-URI (RFC 4918 §9.10.3); a lock on the Request-URI or above stays a 423. A
    refresh whose token names no covering active lock answers 412 with
    `lock-token-matches-request-uri` also for an untagged `If` (§9.10.6). `Timeout: second-60` is
    accepted: the literal is case-insensitive.
  - `DavLockError::Forbidden` is the one 403: `From<DavBackendError>` turns a `Forbidden` kind into
    it, and `Backend` never carries one.
  - `DavLockAcquireRequest<'a, T>` is built only by Forge (`testing::lock_acquire_request` for a
    product's port tests): its fields are private (`target()`, `owner()`, `timeout()`, `scope()`,
    `depth()`, `creator()`, `credentials()`), it holds the target, not a `DavRequestResource`, and
    `timeout` is a `Duration`. `DavLockRenewal` carries the negotiated `timeout()`, so
    `DavLockSystem::refresh(renewal)` lost its second argument.
  - `DavLockSystem::prepare_lock` and `DavLockPreflightError` are removed: the port enforces its
    lock limit in `lock`'s transaction and returns `DavLockError::LimitExceeded`.
  - `DavLockError` is a thiserror enum: `Conflict { lock_root: DavPath }` (was
    `Conflict(Box<DavLock>)`), `ParentLocked`, `ParentMissing`, `TokenMismatch`, `Forbidden`,
    `LimitExceeded`, and `Backend(DavBackendError)` (was a unit `Backend`; `NotFound` became
    `Backend` with `DavBackendErrorKind::NotFound`).
  - One backend error: `FsError`, `FsResult` and their conversion are removed. `DavMetaData::
    modified`/`created` and `DavFileSystem::metadata` return `DavBackendError`; an unmapped target
    is `DavBackendErrorKind::NotFound`.
  - One future style: every port method returns `impl Future<Output = ...> + Send` (an
    implementation may write `async fn`). `FsFuture`, `LsFuture`, `DavResolveFuture` and the
    `async-trait` dependency are removed; `DavIfStateResolver`, `DavVersionControlPort`,
    `DavExpandPropertyProvider`, `DavLivePropertyProvider` and `DavCapabilityProvider` follow.
    The engine functions are generic over the ports (`F: DavFileSystem`,
    `L: DavLockSystem<Target = F::Target>`) instead of taking `&dyn`.
  - `DavFileSystem` gains `type Metadata: DavMetaData`, and `metadata` returns it instead of
    `Box<dyn DavMetaData>`. `DavFileSystem::get_quota` is removed: quota is a live property
    ([RFC 4331 §3](https://www.rfc-editor.org/rfc/rfc4331#section-3)) that
    `DavLivePropertyValueSnapshot::quota` supplies, and its default reported 0 bytes used.
  - New `wire::response::if_evaluation_error_response`.
  - New feature `test-support` with module `testing`: `lock_acquire_request`, `lock_renewal`,
    `lock_removal` and `mutation_credentials`, so a product tests its lock port without a request
    head.

  | Before | After |
  | --- | --- |
  | the product's LOCK handler (`plan_lock_request`, `resolve_mutation_credentials`, `refresh_lock` or `prepare_lock` + `enforce_parent_unlocked` + `DavLockAcquireRequest::new` + `lock`, error `match`) | `methods::lock::lock(&fs, &locks, &resource, principal, body, maximum_timeout, prefix)` |
  | the product's UNLOCK handler | `methods::lock::unlock(&fs, &locks, &resource, principal, prefix)` |
  | `FsError::NotFound` / `FsResult<T>` | `DavBackendError::new(DavBackendErrorKind::NotFound)` / `Result<T, DavBackendError>` |
  | `fn resolve<'a>(..) -> DavResolveFuture<'a, T>` / `-> LsFuture<'a, R>` / `-> FsFuture<'a, R>` / `#[async_trait]` | `async fn resolve(&self, path: &DavPath) -> Result<T, DavResolveError>` (any port method) |
  | `fn metadata(..) -> FsFuture<Box<dyn DavMetaData>>` | `type Metadata = ..; async fn metadata(..) -> Result<Self::Metadata, DavBackendError>` |
  | `fn prepare_lock` | the limit check inside `lock`, `DavLockError::LimitExceeded` |
  | `request.owner`, `request.timeout` (`Option<Duration>`), `request.scope`, `request.depth` | `request.owner()`, `request.timeout()` (`Duration`), `request.scope()`, `request.depth()` |
  | `fn refresh(&self, renewal, timeout: Option<Duration>)` | `fn refresh(&self, renewal)`, `renewal.timeout()` |
  | `DavLockError::Conflict(Box::new(lock))` / `DavLockError::Backend` / `DavLockError::NotFound` | `DavLockError::Conflict { lock_root }` / `DavLockError::Backend(error)` / `DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::NotFound))` |
  | `fs.get_quota()` | the product's `DavLivePropertyValueSnapshot::quota` |
  | `&dyn DavLockSystem<Target = T>` | `&L` where `L: DavLockSystem` |

- **One background-task component, and Forge runs the consumers (breaking, #604, #607)** —
  `aster_forge_tasks` built its runtime component four ways (`background_task_component`,
  `_from_shutdown`, `_with_definitions`, `_with_definitions_from_shutdown`, with four types), and
  every product ran each `TaskConsumer` by hand: a spawn closure calling `run_task_consumer` with
  its own cancellation token and `TaskRuntimeStatus`. `BackgroundTaskComponent::new(name)` (feature
  `runtime-component`) replaces all of it, with chained options: `.spawn(|stop| tasks)` for product
  workers, `.consumer(consumer, config)` for a consumer Forge runs, `.definitions(iter)` for the
  task descriptors (filter the iterator for a group that mounts part of a catalog) and
  `.after_service()`. `consumer_statuses()` returns one status per consumer for the product's role
  health. Registered on a runtime, the group stops with the runtime's shutdown token; its
  `background_tasks` shutdown phase joins every worker, so the components that depend on it shut
  down only after claiming stopped and running tasks ended. A consumer whose shutdown budget is
  refused does not run and fails the required startup phase `task_consumer_config`. The same
  component registers into a bare `RuntimeComponentRegistry` for graph tests. Migration: build the
  group with `BackgroundTaskComponent::new` and take the statuses from it; delete the spawn
  closures and tokens. Removed with no replacement: the four constructors and their types,
  `run_task_consumer` and `TaskConsumerReport` (the runner logs its report at INFO when it stops).
- **`TaskConsumer` takes `impl Future` methods, a required name and a real error (breaking, #604)**
  — the trait no longer uses `async_trait` (write `async fn` in the impl, drop the attribute);
  `name()` has no default (it was `type_name`, not stable); `Error` is `std::error::Error + Send +
  Sync + 'static`, logged at DEBUG with its chain escaped, while WARN carries only `error_kind()`.
- **`TaskRuntimeStatus` is made only by Forge (breaking, #604)** — one status per runner is now
  enforced by type: no `Default`. A consumer's comes from
  `BackgroundTaskComponent::consumer_statuses()`, a scheduled group's from
  `LeasedScheduledRuntimeConfig::status()` (which replaces the `.status(status)` setter: build the
  config before the spawn closure and read its status). Product tests of role health use
  `TaskRuntimeStatus::unstarted()` (feature `test-support`).
- **Zero-caller task runtime pieces removed or made private (breaking, API audit)** — removed:
  `run_dispatch_worker` (a second consumer loop), `run_leased_background_tasks` (use
  `LeasedScheduledRuntimeConfig::run`), `dispatch_lanes`, `boxed_task_future`. Now crate-private:
  `run_with_concurrency_limit`, `run_claimed_task_batch`, `run_task_heartbeat_loop`,
  `evaluate_heartbeat_result`, `stop_task_heartbeat`, `run_recorded_task_iteration`,
  `run_scheduled_periodic_task`, `ScheduledPeriodicTask`, `run_scheduled_claim_renewal_loop`,
  `scheduled_claim_renew_interval`, `periodic_sleep_duration`, `effective_jitter_cap`,
  `effective_dispatch_base_interval`, `effective_dispatch_max_interval`,
  `BackgroundTaskDispatch{Backoff,Trigger,Iteration}` and
  `BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP`. None had a caller outside the crate in Forge,
  AsterDrive or AsterYggdrasil.
- **The pass-by-pass dispatch engine is test support only (breaking, #604 review)** —
  `drain_dispatcher` and `run_claimed_task_batch_with_store` claimed new work at every pass, so a
  shutdown drain built on them kept claiming while the process stopped. Production now stops
  through the consumer's runner (stop claiming, finish running tasks, join, in the
  `background_tasks` phase). Both remain, behind feature `test-support` (`[dev-dependencies]`
  only), for product tests that step a queue deterministically. Inside `TaskConsumer::execute`, use
  `process_claimed_task`.
- **Worker panics and execution failures log less (#604 review)** — a background worker's panic
  is logged at ERROR with its `task_id` and `error_kind = "panic"` only; its payload, which may be
  a product's text, is logged at DEBUG, escaped. A consumer's execution failures are
  edge-triggered like its claim failures: the first of a run at WARN, repeats at DEBUG, and
  `task consumer executions recovered` at INFO.
- **No test code in the middleware's rate limiter (`aster_forge_middleware`, #615)** — the
  in-process limiter had a `#[cfg(test)]` sweep counter incremented in its production sweep, and
  the tier had `#[cfg(test)]` accessors. Both are gone; every sweep (on the interval, or by
  `retain_recent`) now logs one TRACE event `rate limit buckets swept` with `trigger`
  (`interval`/`explicit`) and `tracked_keys`, the limiter's memory, which tests and operators read
  alike. No key is ever in the event.
- **`GcraLimitConfig` is imported from `aster_forge_cache` only (breaking,
  `aster_forge_middleware`, #615)** — `aster_forge_middleware::rate_limit::GcraLimitConfig` was a
  re-export of another Forge crate's item (RFC 0004). AsterYggdrasil already imports
  `aster_forge_cache::GcraLimitConfig`; AsterDrive (`src/api/middleware/rate_limit.rs:8`) already
  does too.
- **One CSRF check per operation (breaking, `aster_forge_middleware`, #615)** —
  `csrf::actix::ensure_double_submit_token(&HttpRequest, &CsrfTokenNames)` and
  `csrf::actix::ensure_request_source_allowed(&HttpRequest, origins, mode)` are the Actix entry
  points; a `ServiceRequest` caller passes `req.request()`, a caller of the default names passes
  `&CsrfTokenNames::default()`. Removed: `ensure_double_submit_token_with_names`, the
  `ensure_service_*` forwarders, `csrf::actix::CsrfTokenNames` (use `csrf::CsrfTokenNames`, which
  has `header_name_str()`), `csrf::actix::default_csrf_token_names` and
  `csrf::default_csrf_token_names`, and `csrf::actix::is_unsafe_method`:
  `csrf::is_unsafe_method` takes any `AsRef<str>` method, Actix's and Axum's alike. Axum's
  `csrf::axum::ensure_double_submit_token(&HeaderMap, &CsrfTokenNames)` replaces the two Axum
  forms. AsterDrive `src/api/middleware/auth.rs:79-86`
  `csrf::ensure_service_request_source_allowed(&req, …)` /
  `csrf::ensure_service_double_submit_token(&req)` become
  `csrf::actix::ensure_request_source_allowed(req.request(), …)` /
  `csrf::actix::ensure_double_submit_token(req.request(), &CsrfTokenNames::default())`;
  AsterYggdrasil `src/api/middleware/csrf/mod.rs:91-98` passes `req.request()` with its stored
  names.
- **Test mail sender behind `test-support` (breaking, `aster_forge_mail`, #615)** —
  `MailSender::as_any`, a test hook every implementor had to provide, is removed, and so are
  `memory_sender()`, `memory_sender_ref()` and the root `MemoryMailSender`, which production
  builds exposed. `aster_forge_mail::testing::MemoryMailSender` (feature `test-support`, in
  `[dev-dependencies]`) is a cheap clonable handle: keep one clone to read `messages()` /
  `last_message()`, give `mailbox.sender()` (an `Arc<dyn MailSender>`) to the code under test.
  Product tests: `let mailbox = MemoryMailSender::default();`, put `mailbox.sender()` in the
  state, and read `mailbox.last_message()` where they called
  `memory_sender_ref(&state.mail_sender).unwrap().last_message()` (AsterDrive about 100 sites,
  AsterYggdrasil about 47, all in tests). A product's own sender drops its `as_any`.
- **One mail template registry (breaking, `aster_forge_mail`, #615)** — `MailTemplateCatalog`,
  built only by `MailTemplateCatalog::from_registrars(&[registrar])` and validated then, is the
  registry. `MailTemplateRegistry` (a static slice validated only when the product remembered to
  call `validate()`), `MailTemplateCatalog::builder()`, `MailTemplateCatalogBuilder::new`,
  `register` and `build` are removed; a registrar calls `builder.register_all(DEFINITIONS)` (one
  template: a one-element `static` array). `MailTemplateRegistryError` is
  `MailTemplateCatalogError` (thiserror). AsterYggdrasil already uses `from_registrars`. AsterDrive
  `src/services/mail/template.rs:480` `const MAIL_TEMPLATE_REGISTRY: MailTemplateRegistry` and
  `validate_template_registry()` become a registrar plus one `from_registrars` at startup, stored
  in its state.
- **The external auth provider registry keeps one way in (breaking,
  `aster_forge_external_auth`, #615)** — `ExternalAuthProviderRegistry::new()` (the built-in
  drivers compiled in) and `default_registry()`, the lookups, and `register(driver)`, which
  replaces the driver of a kind (how a product's tests substitute a fake one). The provider kinds
  are a closed set, so the extension point the other entries promised did not exist: `empty()`,
  `with_external_registrations`, `add`, `add_arc`, `register_arc`, `ensure_provider_supported`,
  `oidc()` and `ExternalAuthError::DriverAlreadyRegistered` are removed. AsterDrive
  `tests/auth/provider_boundary.rs:50` (`default()` + `register`) and AsterYggdrasil
  (`default_registry().get_driver(..)`) need no change.
- **The `HttpClient` builder is the only construction point (breaking, `aster_forge_http`,
  #615)** — `impl From<reqwest::Client> for HttpClient` and `HttpClient::observed(reqwest::Client,
  observer)` let any reqwest client, which may follow redirects or retry, become an
  `HttpClient`. Both are removed (no caller outside the builder); `HttpClientBuilder::build` is the
  only way.

- **An unreachable Redis at startup no longer means memory until a restart (breaking,
  `aster_forge_cache`, `aster_forge_redis`, #614)** — under
  `CacheBackendFailurePolicy::FallbackToMemory`, a Redis that did not answer at startup used to
  get a permanent `MemoryCache` in its place: the process never reconnected, health stayed
  degraded until a restart, and rate limits silently became per process. `create_cache` now
  builds the `RedisCache` anyway, with its fallback circuit open: it serves from its local
  fallback and reconnects when the circuit lets a probe through, exactly as after a runtime
  outage.
  - `aster_forge_redis::connection_manager(client, policy)` is synchronous and lazy: it connects
    on the first command and reconnects by itself (redis-rs `new_lazy_with_config`). The cache sends a first
    `PING`, whose error is the first connection's; a configuration error (authentication, a
    refused TLS handshake) still refuses startup under either policy (#388), classified by the
    driver's typed error kind (a real `requirepass` server proves it for both policies).
  - `create_cache` is the one constructor: `RedisCache` (with `RedisCache::new`,
    `RedisCache::from_credentials` and `RedisCache::with_gcra_capacity`) is no longer public. No
    product, ACME or AsterGate builds it; Forge's own tests go through `create_cache`.
  - GCRA's checks wait for Redis. When `GcraLimiter::new` finds Redis unavailable on a cache
    built under `FallbackToMemory`, it starts (WARN, `GcraEvent::ChecksDeferred`) instead of
    refusing; until the checks pass, every acquisition takes its `GcraFallback`, as during an
    outage. They rerun when the circuit lets a probe through (an acquisition or the health
    check). A Redis that answers but fails them keeps GCRA on the fallback: ERROR once per
    failing run, `GcraEvent::LateChecksFailed` for every failed check, and the health check
    reports `CacheError::GcraChecksFailed` (new) as degraded with the reason; it is checked again
    at most once per cooldown and taken over when fixed. A Redis that answers at startup keeps the
    fail-fast checks. The state machine is in the cache docs.
  - The eviction policy is each limiter's own: the deferred state is kept per
    `RedisEvictionPolicy` and `GcraReady` carries its limiter's, so on one evicting Redis a
    `RequireNoEviction` limiter stays on its fallback while an `AcceptEvictionRisk` limiter uses
    Redis.
  - Each GCRA event has its own `event` label on `aster.cache.gcra.events`: `checks_deferred`,
    `late_checks_failed`, and the new `GcraEvent::RedisUnfit` (`redis_unfit`) for an acquisition
    that took its fallback because a Redis that answers failed the checks;
    `redis_unavailable` now counts only a Redis that did not answer.
  - The middleware's rate-limit tiers on such a cache are shared from the start: a `Refuse` tier
    answers 429 until Redis is back, a `Local` tier limits per instance, as during any outage
    (before, a startup without Redis ran every tier on the in-process limiter).
  - `CacheEvent::StartupFellBackToMemory` is `CacheEvent::StartedOnLocalFallback` (same metric,
    `aster.cache.startup.fallbacks`). The cache's scope stays `Shared` (it was `Process`).
  - Health: `cache_health_component(cache)`, `CacheHealthComponent::new(cache)` and
    `check_cache_component(cache)` no longer take the `CacheConfig`; the configured-vs-active
    comparison is gone (the active backend is always the configured one). **An unavailable Redis
    (`CacheError::is_unavailable`) is degraded under either failure policy**, detail
    `fallback = "local"`: requests are still served from the local fallback. Under `ReturnError`
    a Redis that drops while the process runs was unhealthy and is now degraded, so a readiness
    probe that should react to it must look at degraded (47's decision). The policy still decides
    startup only: an unreachable or unfit Redis at startup refuses where it did. Failed deferred
    GCRA checks are degraded with the reason, detail `gcra = "fallback"`. AsterDrive
    `src/api/routes/health.rs:167`
    `check_cache_component(&state.config().cache, state.cache().as_ref())` and
    `src/services/ops/health.rs:137`
    `cache_health_component(state.config().cache.clone(), state.cache().clone())`, and the same
    two calls in AsterYggdrasil `src/services/ops/health/mod.rs:31` and `:92`, drop the
    configuration argument.
- **`aster_forge_alloc::stats()` returns `AllocStats` (breaking, #614)** — the second value of
  the old `(f64, f64)` was the peak on the system allocator, the resident size with
  `jemalloc-stats` and `0` with `jemalloc` alone, so AsterDrive's health route reported RSS as
  `heap_peak_mb` under jemalloc. `AllocStats { allocated_bytes, peak_bytes, resident_bytes }` has
  one `Option<u64>` per quantity, in bytes, present only where the build reads it (system:
  allocated and peak; `jemalloc-stats`: allocated and resident; `jemalloc` alone: none). The
  `ALLOCATED` and `PEAK` statics are private. AsterDrive `src/api/routes/health.rs:215`
  `let (allocated, peak) = aster_forge_alloc::stats();` becomes
  `let stats = aster_forge_alloc::stats();` with `stats.allocated_bytes` and `stats.peak_bytes`.
  The unit changes: the old values were MiB as `f64`, the fields are bytes as `Option<u64>`, so
  a MiB display divides by `1024 * 1024` (Drive's `memory()` route formats `heap_allocated_mb`
  and `heap_peak_mb` as `{:.2}`), and `None` means the build does not read that quantity (omit
  the field rather than report `0`).
  `aster_forge_metrics` (`allocator-metrics`) records `aster.process.heap` with `kind` =
  `allocated`, `peak` or `resident`, one series per present field (the `peak_or_resident` label is
  gone).
- **One metrics provider constructor (breaking, `aster_forge_metrics`, #614)** —
  `ObservabilityConfig::create_provider(&identity, otlp_outbound_http)` is the one way to build a
  provider from configuration. Its new second argument, `Option<OtlpOutboundHttp>`, is the
  product's outbound HTTP builder for the OTLP exporter (proxy, trust roots, user agent), which
  the old constructor could not take: with the `otlp` feature `OtlpOutboundHttp` is
  `aster_forge_http::HttpClientBuilder`; without it the type has no values, so `None` compiles
  in every build. `MetricsProvider::create_from_source`, `MetricsProvider::create_recorder`, the
  `ObservabilityConfigSource` trait and `MetricConfigProblem::Missing` are removed (no caller);
  wrap the provider in `InfrastructureMetricsRecorder::new` as before. AsterDrive
  `src/config/metrics.rs:40` and AsterYggdrasil `src/config/metrics.rs` pass the identity by reference
  and add `, None` (or their outbound builder): `.create_provider(&identity, None)`.
- **One password hash/verify pair, always with a policy (breaking, `aster_forge_crypto`, #614)**
  — `verify_password(password, hash)` returned only `bool`, so its callers never saw
  `needs_rehash` and never upgraded old hashes. The pair is now
  `hash_password(password, &policy)` and
  `verify_password(password, hash, &policy) -> PasswordHashVerification` (the old `_with_policy`
  forms, renamed); the policy-less forms are removed. Use `&PasswordHashPolicy::default()` for the
  RFC 9106 profile and store a new hash when `needs_rehash()`. `PasswordHashVerification` is an
  enum, `Mismatch`, `Match` or `MatchNeedsRehash`, read with `is_valid()` and `needs_rehash()`
  (it was two `bool` fields, which could say a mismatch needs a rehash). AsterDrive
  (`tests/webdav/*`, `tests/auth/auth.rs`, `src/config/loader.rs`) and AsterYggdrasil
  (`src/config/metrics.rs`, `src/runtime/metrics.rs`, `tests/test_cli.rs`): add the policy
  argument, rename `hash_password_with_policy` to `hash_password`, and read `.is_valid()` where a
  `bool` was used. AsterGate `src/services/account/security.rs:52` and
  `tests/accounts/lifecycle.rs:180` call `verify_password(password, hash)` and become
  `verify_password(password, hash, &PasswordHashPolicy::default())?.is_valid()`.
- **`char_count` and `truncate_utf8_to_max_bytes` are removed (breaking,
  `aster_forge_utils`, `aster_forge_validation`, #614)** — both crates had identical copies
  (Drive used `aster_forge_validation::filename`, Ygg `aster_forge_utils::text`). Both are std
  one-liners: `value.chars().count()` and `value[..value.floor_char_boundary(max)].to_owned()`
  (`str::floor_char_boundary`, stable since Rust 1.91). The `aster_forge_utils::text` module is
  gone.
- **The cache's `bloom` feature is removed (breaking, `aster_forge_cache`, #614)** — `bloom`
  (`BloomFilter`, `BloomConfig`, `BloomRebuild`, `BloomError`) had no caller in Forge or any
  product; only a bench used it. The `bloomfilter` dependency goes with it.
- **The axum Prometheus route matches the actix one (breaking, `aster_forge_observability`,
  #614)** — `axum::prometheus_router(path)` takes the product's path (it was fixed at `/metrics`)
  and reads the provider from an `Extension<MetricsProvider>` the product layers on, answering
  503 `metrics provider is unavailable` without one, like actix's `prometheus_resource(path)`
  with `app_data`. AsterGate `src/api/routes/health.rs:15`
  `prometheus_router(provider).with_state(())` becomes
  `prometheus_router("/metrics").layer(axum::Extension(provider))`.

- **`aster_forge_auth` public API audit, first part (#612)** — **Breaking.**
  - `SessionTokens::new(verifier)` signs with the verifier's key and domain; `JwtSigner`,
    `IdSource` and `RandomIdSource` are no longer public (a signer that couldn't sign, and an id
    source a product could make predictable). `SessionTokensError` is now only "the key is too
    short for the domain's algorithm"; `DomainMismatch` and `KeyMismatch` are gone, as the two can
    no longer disagree. **Migration:** `SessionTokens::new(JwtVerifier::new(key, domain, leeway,
    clock))?`, and drop the `JwtSigner::new(..)`.
  - `LoginBackoff::new` takes its namespace as a `ReverseDns` (`com.example.product.login`), as
    the crate's other namespaces do. Backoff counters are volatile: a changed prefix starts empty.
  - The token keys are only derived from the master key, `TokenKeys::derive`: `CodeHashKey`,
    `LinkKey` and their `derive` are no longer public, and `CodeHashKey::new`, `LinkKey::new`,
    `TokenKeys::new`, `MIN_TOKEN_KEY_BYTES`, `MAX_TOKEN_KEY_BYTES` and
    `VerificationField::{CodeHashKey, LinkKey}` are removed.
  - `MfaStore::verify_totp_in` and `use_recovery_code_in` are crate-private: a code is checked
    in the sign-in's (or reverify's) second-factor step, `MfaStore::second_factor_in`, the one
    path that marks the sign-in. `confirm_totp_in` (enrolment) stays.
  - `AccountStore::hold_in` is crate-private: `AccountFlows::hold_taken_address_in` (feature
    `flows`) is the one way to hold a registration's name, with its password-sign-in check.
  - `PasswordHashRuntime` has no test-only counter: the tests prove how often a path queues for
    the hash budget from outside.

- **`aster_forge_cloud_files_{core,linux,macos_bridge,windows}` stay on the alpha line** — their
  version is `0.1.0-alpha.4` (crates.io has `0.1.0-alpha.3`), not `0.1.0-beta.1`: no product syncs
  files through them yet, so their API is not part of the beta. The release tooling versions each
  crate on its own (`forge-release prepare --auto` publishes every version crates.io lacks), so
  the beta.1 batch publishes them as `0.1.0-alpha.4`. Depend on them with
  `version = "=0.1.0-alpha.4"`.
- **The mail outbox is dispatched by `MailOutboxConsumer` (breaking, #452, #100)** — products
  ran mail dispatch as a fixed-interval scheduled task calling `MailOutboxStore::dispatch_due`:
  about five round trips per mail, one mail at a time, up to an interval's delay after an enqueue,
  and a poll every few seconds when idle. `MailOutboxConsumer` (feature `store`) is an
  `aster_forge_tasks::TaskConsumer`: run it with `run_task_consumer` like a background task lane.
  It sends up to `MailOutboxHandler::concurrency()` mails at once (default 4), wakes when the
  product notifies its `TaskWakeup` after an enqueue commits, and otherwise polls with idle backoff
  (`poll_interval()` up to `idle_max_interval()`, default 30 s and 5 min; cross-instance wakeups
  stay #99). The product implements `MailOutboxHandler`: `sender()`, `deliver`, `on_sent`,
  `on_failed` and optionally the pace. A claim is now one fenced `UPDATE`, dated by a clock reading
  just before it. The claim carries its deadline, and right before the send the window left is
  recomputed: a claim whose rest cannot cover the send timeout, the `mark_sent` retries and half
  the takeover margin (now `MailOutboxDispatchConfig`'s budget, it was the send timeout alone) is
  released unsent, so no delay between claim and send lets a takeover race it. A mail costs a claim
  and a mark besides its share of one listing. A claim the runner never started, and a batch
  whose claiming failed half way, are released at once, attempt count and last error unchanged.
  `consumer.drain()` sends what is due at shutdown; `consumer.dispatch_pass()` (feature
  `test-support`) is one deterministic pass for product tests.
  - Removed: `MailOutboxStore::dispatch_due` (use the consumer), and the public generic engine
    `dispatch_mail_outbox`, `drain_mail_outbox`, `retry_mark_sent`, `MailOutboxClaim` and
    `MailOutboxMark`, which only a product without the shared table would use; none does; and
    `MailOutboxDeliveryFailureDecision` with `MailOutboxRetryPolicy::delivery_failure_decision`.
    `MailOutboxDelivery` now needs feature `store`. `store` now enables `aster_forge_tasks/runtime`.
  - Logging (#100): no per-row "claimed" or "delivery succeeded" DEBUG lines; one DEBUG summary
    `mail outbox rows processed` per pass or processed row with activity; idle polls stay TRACE;
    WARN and ERROR lines per failure are unchanged.
  - **Migration (products):** implement `MailOutboxHandler` on the type that held the
    `dispatch_due` closures, build `MailOutboxConsumer::new(store, config, handler, wakeup)` once,
    replace the `MailOutboxDispatch` scheduled task with `run_task_consumer`, call
    `wakeup.notify()` after a transaction that enqueued mail commits, drain with
    `consumer.drain()`, and step tests with `consumer.dispatch_pass()` (enable
    `aster_forge_mail/test-support` in dev-dependencies).

- **A deferred constraint that fails at `COMMIT` is a known rollback; `fail_commit` is PostgreSQL
  only (breaking, #575)** — `commit` (and every boundary built on it) now reports an integrity
  constraint at `COMMIT` (`DatabaseErrorKind::is_integrity_constraint`: a `DEFERRABLE INITIALLY
  DEFERRED` key or unique constraint) as a plain `DbError::Driver` with its kind and
  `TransactionOutcome::RolledBack` on `PostgreSQL` (the server rolls back a failed `COMMIT`) and
  `SQLite` (the transaction stays open and its drop queues the `ROLLBACK` ahead of any later
  statement), instead of `CommitOutcomeUnknown`. `MySQL` has no deferred constraints and keeps
  "unknown" for any such failure. `testing::commit_failure::fail_commit` no longer uses a
  deferred key, which is now a known rollback: it adds a deferred constraint trigger that ends the
  session (`pg_terminate_backend(pg_backend_pid())`) during `COMMIT`, a real unknown outcome
  (`kind()` `ConnectionLost`), and it refuses `SQLite` as well as `MySQL`. Tests of an unknown
  outcome move to PostgreSQL containers; at the Forge adoption that is
  AsterDrive `src/services/commit_effects/tests.rs` (`UnknownCommitOutcome` on SQLite lib tests)
  and AsterYggdrasil `src/services/texture/asset/lifecycle_tests.rs:821`.
- **MySQL test leftovers are dropped off the test's path (#484)** — `MysqlTestContainer::start`
  no longer drops the databases and users of exited processes one by one before returning (in
  AsterYggdrasil one MySQL test once waited 712 s for 224 of them). One query reads which still
  exist; the absent ones are forgotten, and the rest go to the server as one-shot events
  (`aster_forge_test_reclaim` schema, 256 `DROP … IF EXISTS` each, continuing past a failure)
  that run while the test goes on; a later `start` forgets them once they are gone. MySQL now
  reclaims the current nextest run's exited processes too, as PostgreSQL does, instead of leaving
  them all to the next run: measured on 200 schemas of 20 tables, creating them while an event
  drops 200 others took 26.7 s against 32.1 s with no drops. The container setup turns the event
  scheduler on (part of the endpoint identity). If the server takes no event, `start` drops them
  itself as before and reports it on stderr.
- **One Unicode normalizer in `aster_forge_validation` (#513)** — file names and email addresses
  were composed with the `unicode-normalization` crate while the name key (#474) folds with ICU4X
  `icu_normalizer`, so the paths could disagree on the Unicode version. Every NFC, NFD and NFKC
  step now goes through one private module on the pinned `icu_normalizer` 2.4.0 and its data
  (Unicode 18.0.0); `unicode-normalization` is no longer a dependency. `icu_normalizer` and
  `icu_normalizer_data` are now regular dependencies, not part of feature `name-key` (`idna`
  already pulled `icu_normalizer` into every build). No API change; pinned vectors hold file-name
  NFC and the name key together. Stored names and addresses keep their form: Unicode's
  normalization stability fixes the result for every character both versions assign.
- **One identifier check and one refusal report in `aster_forge_db_migration` (breaking, #514)** —
  the index and search helpers had their own name checks, looser than the plain-identifier rule
  the byte-exact and name-key helpers share, and the name-key helper built its refusal report by
  hand. Now:
  - `is_plain_identifier` (new, public) is the one rule: ASCII letters, digits and underscores,
    not starting with a digit, 1 to 63 bytes. `rename_mysql_index_if_exists`,
    `mysql_fulltext_index_sql` and the `SQLite` FTS builders use it, so they now refuse a name
    with a leading digit (`MySQL` took one before) or over 63 bytes; their errors are unchanged.
    A rule of its own (lowercase only) is checked next to it, never as a second implementation.
  - `RefusalReport` and `REFUSAL_REPORT_LINES` (new, public) write a refusal into
    `DbErr::Migration`: the summary, one line per refused item (control characters escaped, so
    a stored value cannot forge a line), at most 100, then how many more. `NameKeyColumnsError`
    reports through it; its text is unchanged. `aster_forge_auth`'s account import checks its
    configured names with `is_plain_identifier` (lowercase on top), and the account and TOTP
    imports write their refusal reports through `RefusalReport`. No visible change: their values
    were already written escaped, so the report's escaping is defense in depth.
- **Log targets follow the new module paths (breaking for operators, epic #558)** — tracing
  targets are module paths, and the domain layout of epic #558 renamed modules in crypto, webdav,
  db, config, middleware, tasks, external_auth, cloud_files, auth, runtime, mail, audit,
  db_migration, cache, metrics, http and validation. Filters on the old targets (`RUST_LOG`, log
  queries) need the new paths, for example:
  - `aster_forge_cache::redis_cache` → `aster_forge_cache::backend::redis`;
  - `aster_forge_runtime::lease` → `aster_forge_runtime::lease::supervisor`;
  - `aster_forge_tasks::consumer` → `aster_forge_tasks::queue::consumer`;
  - `aster_forge_tasks::schedule` → `aster_forge_tasks::scheduled::schedule::run`.

  A filter on a crate (`aster_forge_tasks=debug`) is unchanged.
- **`aster_forge_validation` identity and `aster_forge_db_migration` test support moved (breaking,
  #557)** — `aster_forge_validation::login` → `aster_forge_validation::identity::login` and
  `aster_forge_validation::username` → `aster_forge_validation::identity::username`;
  `aster_forge_db_migration::test_support` → `aster_forge_db_migration::testing` (RFC 0004: test
  support lives under `testing`). The items keep their names. Pure move: no behaviour change.
- **`aster_forge_auth` laid out by domain, one path per item, its features named after the domains
  (breaking for every import and every feature list, #548)** — `src/` is grouped into
  `credentials`, `tokens`, `accounts`, `sessions`, `sign_in`, `mfa`, `verification` and `flows`,
  and the crate root no longer re-exports their items: import each item from its domain module.
  What every domain shares stays at the root (`AccountId`, `AccountPublicId`, `SessionVersion`,
  `SessionId`, `RefreshJti`, `AuthError`, `AuthTxn`, `AuthConnection`, `stage`, the table names),
  from a private `shared` module.
  `accounts/` no longer holds the sessions, pending sign-ins and sign-in, and `account/` is gone.
  Pure move: no behaviour change.

  | Old path | New path |
  |---|---|
  | `aster_forge_auth::ACCOUNTS_DOMAIN` | `aster_forge_auth::accounts::ACCOUNTS_DOMAIN` |
  | `aster_forge_auth::MFA_DOMAIN` | `aster_forge_auth::mfa::MFA_DOMAIN` |
  | `aster_forge_auth::DOMAIN`, `aster_forge_auth::verification::DOMAIN` | `aster_forge_auth::verification::VERIFICATION_DOMAIN` |
  | `aster_forge_auth::{JwtVerifier, JwtSigner, JwtDomain, JwtKey, JwtAlgorithm, TokenClaims, VerifiedToken, AuthTokenPair, AuthTokenType, Restriction, TokenLifetimes, IdSource, RandomIdSource}` | `aster_forge_auth::tokens::{…}` |
  | `aster_forge_auth::{TokenLifetime, JwtLeeway, TokenBytes}` (and their `…Bounds`) | `aster_forge_auth::tokens::{…}` |
  | `aster_forge_auth::{PasswordHashRuntime, PasswordHash, PasswordWorkError, DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY, PasswordHashConcurrency}` | `aster_forge_auth::credentials::{…}` |
  | `aster_forge_auth::{CredentialVerifier, CredentialAccount, CredentialAttempt, CredentialError, CredentialLimits, CredentialOutcome, CredentialRejection, CredentialRejectionReason, IdentifierParser, VerifiedCredential, DEFAULT_MAX_IDENTIFIER_BYTES, DEFAULT_MAX_PASSWORD_BYTES, InputBytes}` | `aster_forge_auth::credentials::{…}` |
  | `aster_forge_auth::{LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy, MAX_LOGIN_BACKOFF_DOUBLINGS, login_backoff_source, CredentialIdentifier, ExactIdentifier, MAX_EXACT_IDENTIFIER_BYTES, BackoffThreshold, BackoffSeconds}` | `aster_forge_auth::credentials::{…}` |
  | `aster_forge_auth::{BearerSessions, BearerSessionsBounds}` | `aster_forge_auth::sessions::{…}` |
  | `aster_forge_auth::accounts::{Sessions, SessionTokens, SessionTokensError, SessionsConnectError, IssuedSession, LiveRequest, SessionCredential, SessionInfo, CatalogName, ForeignKeyAction, Refresh, RefreshRefusal, REFRESH_REUSE_GRACE, BearerIssue, BearerRequest, BearerToken, IssuedBearer}` | `aster_forge_auth::sessions::{…}` |
  | `aster_forge_auth::accounts::{SessionProof, PasswordChangeProof, AccessReviewProof, SessionKind, SessionProofError, Recency, RECENT_SIGN_IN, SessionLock, HeldSession, SignedIn, Actor, AdminLock}` | `aster_forge_auth::sessions::{…}` |
  | `aster_forge_auth::accounts::{PendingLookup, PendingToken, PENDING_SIGN_IN_LIFETIME, PENDING_SIGN_INS_KEPT}` | `aster_forge_auth::sessions::{…}` |
  | `aster_forge_auth::accounts::{FirstFactor, PasskeyVerification, PendingSignIn, SignInPurpose, NewSession, Continued, InPlace, Reverified, ReverifyInput, SecondFactorInput, NoSecondFactors, NoSecondFactorsError, SignInLock, ContinuedLock, ReverifyLock}` | `aster_forge_auth::sign_in::{…}` |
  | `aster_forge_auth::mfa::SignInDecision` | `aster_forge_auth::sign_in::SignInDecision` |

  The sign-in locks of `AccountStore` (`lock_first_factor`, `continue_sign_in`, `reverify`), its
  session locks (`lock_session`, `lock_for_admin`) and `bump_session_version` are defined in
  `sign_in` and `sessions` now; they are still `AccountStore` methods, so the call sites stay.
  The features follow the domains: `jwt` is `tokens`, `account-flows` is `flows`, `store` is part
  of `accounts` and `login-backoff` is part of `credentials`. **No feature is on by default**:
  name what you use (`features = ["tokens"]` for what `jwt` gave by default; `password` alone
  stays for a consumer that only hashes). The test targets `account` and the sessions part of
  `accounts` are now `txn` and `sessions`.
- **`aster_forge_cache`, `aster_forge_metrics`, `aster_forge_http`, `aster_forge_validation`,
  `aster_forge_observability`, `aster_forge_process` and `aster_forge_storage_core` laid out
  (breaking for two module paths, #557)**:
  - `aster_forge_validation::email_policy` → `aster_forge_validation::email::policy`. The crate's
    `src/tests.rs` is split into each module's `tests.rs`.
  - `aster_forge_storage_core`'s modules `object_key` and `s3_config` become private; their items
    keep their root paths (`aster_forge_storage_core::object_key::normalize_object_key` →
    `aster_forge_storage_core::normalize_object_key`).
  - Private modules only, no public path changes:
    - `aster_forge_cache`: `backend/{memory, redis, reservation}` and `rate/{gcra, limiter}`.
      The `CacheBackend` trait, `CacheExt` and `create_cache` move out of `lib.rs` into
      `backend.rs`.
    - `aster_forge_metrics`: `shared.rs` → `infrastructure.rs`, and the inline tests of `lib.rs`
      and `otlp.rs` move to files.
    - `aster_forge_http`: `reqwest_client.rs` → `buffered.rs`.
    - `aster_forge_observability` and `aster_forge_process`: no `mod.rs`.
  - Pure move: no behaviour change.
- **`aster_forge_cloud_files_*` same-named modules untangled; core items have one path (breaking
  for core module paths, #556)** — `aster_forge_cloud_files_core` has one domain, so its items
  are public at the root only: its 17 modules are now private, and module paths such as
  `aster_forge_cloud_files_core::backend::CloudBackend` or
  `aster_forge_cloud_files_core::backend_error::CloudBackendError` are gone; import
  `aster_forge_cloud_files_core::CloudBackend` and the rest from the root, which re-exports every
  item as before. Inside the crates (no other public path changes):
  - core: `backend_error` becomes `backend/error`, apart from the crate's own `error`; the upload
    runner tests move from `#[path = "upload_runner_tests.rs"]` to `upload/runner_tests.rs`.
  - windows: the CFAPI FFI is grouped under `native/`: `native.rs` becomes `native/calls.rs` and
    `native_connection` becomes `native/connection`, so its `snapshot.rs` no longer sits beside
    the portable `connection/snapshot.rs` under the same parent name. The inline tests of
    `waiter_registry` move to `waiter_registry/tests.rs`.
  - linux: the root `namespace` and `remote` (acceptance of namespace changes) move to
    `acceptance/{namespace, remote}`, apart from `writeback/{namespace, remote}` (applying them).

  Pure move: no behaviour change.

- **`aster_forge_runtime`, `aster_forge_mail`, `aster_forge_audit` and `aster_forge_db_migration`
  laid out by domain (breaking, #557)** — every public item has one path, at the crate root:
  - `aster_forge_runtime`: the public modules `buffered`, `component`, `health`, `lease`,
    `lifecycle`, `phase`, `shutdown` and `startup` become private, so
    `aster_forge_runtime::health::HealthStatus` → `aster_forge_runtime::HealthStatus`,
    `aster_forge_runtime::startup::StartupCoordinator` → `aster_forge_runtime::StartupCoordinator`
    and so on (every item was already re-exported at the root). The lease table's store and
    migrations move under `lease/` (`lease/{supervisor, store, migrations}`), and `health.rs` is
    split into `health/{report, registry}`.
  - `aster_forge_mail`: the public modules `config`, `message`, `outbox`, `sender` and `template`
    become private; their items keep their root paths (`aster_forge_mail::outbox::MailOutboxStatus`
    → `aster_forge_mail::MailOutboxStatus`). `aster_forge_mail::outbox::retry_delay_secs`, the one
    item that had no root path, becomes `aster_forge_mail::retry_delay_secs`. The outbox table's
    store and migrations move under `outbox/`, and `template.rs` is split into
    `template/{catalog, render, text}`.
  - `aster_forge_audit` (`recovery_file` becomes `recovery/publish`) and `aster_forge_db_migration`
    (the product migration helpers move under `product/`, `schema.rs` is renamed `columns.rs`,
    and `legacy/import.rs` is split by phase into `check`, `copy`, `derive` and `sql`) keep their
    public paths.
  - No `mod.rs` is left in these crates, and inline test modules of 200 lines or more moved to
    `x/tests.rs`. Pure move: no behaviour change.
- **`aster_forge_middleware` laid out by concern, one path per item (breaking for every import,
  #554)** — each concern is one module: its framework-neutral core at the module root and its
  adapters in `actix` and `axum` submodules behind the features of the same names. The
  framework-first `actix`, `axum` and `shared` modules are gone, and an adapter module no longer
  re-exports its concern's core items, so each item has one path. Pure move: no behaviour change.

  | Old path | New path |
  |---|---|
  | `aster_forge_middleware::shared::{cors, csrf, rate_limit, security_headers}::<item>` | `aster_forge_middleware::{cors, csrf, rate_limit, security_headers}::<item>` |
  | `aster_forge_middleware::actix::<concern>::<item>` | `aster_forge_middleware::<concern>::actix::<item>` (`client_ip`, `cors`, `csrf`, `metrics`, `rate_limit`, `request_id`, `security_headers`) |
  | `aster_forge_middleware::axum::<concern>::<item>` | `aster_forge_middleware::<concern>::axum::<item>` |
  | `aster_forge_middleware::actix::metrics_auth::<item>` | `aster_forge_middleware::metrics_auth::actix::<item>` |
  | `aster_forge_middleware::axum::{request_id, security_headers, metrics}` (functions) | `aster_forge_middleware::{request_id, security_headers, metrics}::axum::{request_id, security_headers, metrics}` |
  | core items re-exported by an adapter (`actix::cors::CorsAllowedOrigins`, `axum::rate_limit::RateLimitTier`, `actix::csrf::CSRF_COOKIE`, `actix::security_headers::X_FRAME_OPTIONS_VALUE`, …) | the concern root only: `cors::CorsAllowedOrigins`, `rate_limit::RateLimitTier`, `csrf::CSRF_COOKIE`, `security_headers::X_FRAME_OPTIONS_VALUE` |

  There are still two `CsrfTokenNames` types: the core `csrf::CsrfTokenNames` (HTTP 1 headers,
  which the Axum adapter uses; it was `axum::csrf::CsrfTokenNames` too) and the Actix
  `csrf::actix::CsrfTokenNames` (HTTP 0.2 headers).

- **`aster_forge_config` laid out by its two domains (breaking, #550)** — the root's 17 flat
  modules are split into two public domain modules, and every item has one path:
  - `aster_forge_config::file` is the product's `config.toml`: `config_file` becomes
    `file::write`, `config_migrations` becomes `file::migrations` (no longer sharing a name with
    the system-config table's migrations), and `environment` and `generated_secrets` become
    `file::environment` and `file::generated_secrets`. The `ValidatableConfig` implementations of
    the `database` and `logging` sections live in `file/sections/`.
  - `aster_forge_config::system` is the runtime system configuration in the database (registry,
    settings, values, the record, runtime snapshots, the table, its Forge migrations and reload
    notifications). Its items are no longer re-exported from the root: `ConfigKey`,
    `ConfigRegistry`, `SystemConfigStore`, `SystemConfigEntry`, `migrations()`, `legacy`,
    `build_config_sync_runtime` and the rest become `aster_forge_config::system::<item>`.
  - The root keeps what both domains share: `ValidatableConfig`, `ValidateConfig`,
    `load_config`, `define_config_registry!`, the error types and `Result`. The test helpers
    module `test_support` is renamed `testing` (`testing::assert_setting_round_trips`, RFC 0004).
  - The `config-migrations` test set filters on `file::migrations`. Pure move: no behaviour
    change.
- **`aster_forge_tasks` laid out by domain (#551)** — the 21 private root modules are grouped by
  domain: `queue` (the durable task queue: `consumer`, `dispatch`, `ensure`, `execution`,
  `heartbeat`, `lease`, `registry`, `retry`, `spec`, `steps`), `scheduled` (scheduled runtime
  tasks: `dedupe`, `key`, `metadata`, `schedule`, `store`, `migrations`) and `runtime` (`loops`,
  `component`, `wakeup`, `temp`); `schedule.rs` is split into its types, the leased group and
  the runner. The modules stay private and every item keeps its one path at the crate root, so no
  public path changes. Pure move: no behaviour change.
- **`aster_forge_external_auth` laid out by domain, one path per item (breaking, #552)** — the
  public paths are the domain modules `provider`, `flow` and `store`, and the root re-exports
  only the crate-wide error types (`ExternalAuthError`, `ExternalAuthFieldProblem`,
  `OAuth2ErrorCode`, `ProviderFailure`, `ProviderFailureClass`, `ProviderProblem`,
  `ProviderReply`, `ProviderStep`, `Result`). The built-in drivers are the feature-gated
  submodules of `provider` (RFC 0004 rules 3 and 4: no `provider`/`providers` siblings).

  | Before | After |
  | --- | --- |
  | `ExternalAuthProviderKind`, `ExternalAuthProtocol`, `ExternalAuthProviderOptions`, `MicrosoftExternalAuthProviderOptions`, `EXTERNAL_AUTH_TYPE_STORAGE_LEN`, `parse_external_auth_provider_options`, `serialize_external_auth_provider_options` (root or `types::`) | `provider::<item>` |
  | `ExternalAuthProviderDriver`, `ExternalAuthProviderDescriptor`, `ExternalAuthProviderConfig`, `ExternalAuthProviderTestCheck`, `ExternalAuthProviderTestResult` (root or `driver::`) | `provider::<item>` |
  | `ExternalAuthProviderRegistry`, `default_registry` (root or `registry::`) | `provider::<item>` |
  | `normalize::<item>` | `provider::normalize::<item>` |
  | `providers::{oidc, oauth2, github, google, microsoft, qq}::<item>` | `provider::{oidc, oauth2, github, google, microsoft, qq}::<item>` (same features) |
  | `ExternalAuthAuthorizationStart`, `ExternalAuthCallback`, `ExternalAuthProfile` (root or `driver::`) | `flow::<item>` |
  | `ExternalIdentityStore`, `ExternalIdentity`, `ExternalAuthField`, `ExternalAuthStoreError`, `IdentityCursor`, `IdentityPage`, `IdentityId`, `IdentityNamespace`, `IdentitySubject`, `ProviderId`, `MAX_IDENTITY_PAGE`, `DOMAIN` | `store::<item>` |
  | `migrations()`, `legacy::<item>` | `store::migrations()`, `store::legacy::<item>` |

  In the source, `types.rs` is `provider/kind.rs`, the flow values left `driver.rs` for `flow.rs`,
  `store/types.rs` is `store/identifiers.rs`, the migrations moved under `store/`, `mod.rs` files
  and `#[path]` are gone, the test support module is `testing`, and the long inline tests
  (`provider/microsoft.rs`, `provider/registry.rs`) and test files (`store/migrations/tests.rs`,
  `store/tests/identities.rs`) are split by group. Pure move: no behaviour change.
- **`aster_forge_webdav` laid out by domain, one path per item (breaking for every import,
  #553)** — the 24 flat modules now live in five groups, and the crate root no longer re-exports
  their items: `aster_forge_webdav::DavPath` is now `aster_forge_webdav::path::DavPath`,
  `aster_forge_webdav::plan_put_request` is `aster_forge_webdav::methods::put::plan_put_request`,
  and so on for every item. Import each item from its module below. The macro
  `aster_forge_webdav::dav_capability_profile!` stays at the root. Pure move: no behaviour change.

  | Old path | New path |
  |---|---|
  | `aster_forge_webdav::<item>` (all root re-exports) | `aster_forge_webdav::<module>::<item>`, the module it lives in |
  | `aster_forge_webdav::{actix, axum}` | `aster_forge_webdav::transport::{actix, axum}` |
  | `aster_forge_webdav::{request, response, xml, multistatus}` | `aster_forge_webdav::wire::{request, response, xml, multistatus}` |
  | `aster_forge_webdav::protocol` | `aster_forge_webdav::wire::headers` |
  | `aster_forge_webdav::xml_response` | `aster_forge_webdav::wire::xml::response` |
  | `aster_forge_webdav::{put, patch, lock, mutation, property, deltav, traversal, conditional, resource}` | `aster_forge_webdav::methods::{…}` |
  | `aster_forge_webdav::{capability, extension, preference}` | `aster_forge_webdav::discovery::{…}` |
  | `aster_forge_webdav::{backend, credential, event}` | `aster_forge_webdav::ports::{…}` |

  `aster_forge_webdav::path` stays a root module: every group uses it.

- **`aster_forge_webdav` read ports take the backend's resolved target (breaking, #533)** — a
  backend that stores resources by id resolved the same path several times per request (the
  engine's `If` evaluation, every lock check of a MOVE). Now a request resolves each resource once,
  and the read ports take the result, so a second resolution has no input to start from.
  - New trait `ports::backend::DavTarget` (`fn path(&self) -> &DavPath`), implemented by the
    product's resolved type.
  - New trait `ports::backend::DavResolve` (`type Target: DavTarget`,
    `resolve(&DavPath)`), the one resolution port: `DavFileSystem` and
    `DavIfStateResolver` extend it, and `DavFileSystem::metadata` takes `&Self::Target`. Every
    path in the mount resolves: an unmapped one, also below a missing collection, gives a target
    whose `metadata` is not found. Its error, `DavResolveError` (`Forbidden`,
    `InvalidInput`, `Internal`), has no "not found", so an id-keyed adapter returns an unmapped
    target at the first missing segment, and the engine answers 412 and 409 as before.
  - New `ports::backend::DavRequestResource<'h, T>`: the request's own resource, built only by
    `DavRequestResource::resolve(resolver, &DavRequestHead)`, and holding that head. The paths of
    `DavRequestHead` and `DavRequestTarget` become private (read them with `target()`), so a head
    comes only from parsing a request. `enforce_if_header`, `enforce_if_header_with_backends`,
    `plan_conditionals`, `plan_conditionals_with_backends` and `resolve_mutation_credentials` take
    the resource and read the `If` header, the origin and the method from its head, so the header
    and the resource cannot come from different requests, and a destination, a parent or a tagged
    resource cannot stand in for it. Untagged lists and lists tagged with the request's resource
    (either spelling of a collection) read it without resolving; every other tagged resource is
    resolved and read once per evaluation.
  - `DavLockSystem` gains `type Target: DavTarget`, the same type as the file system's.
    `discover`, `discover_members` and `conflicting_locks` take `&Self::Target`;
    `DavLockRemoval<'a, T>` and `DavLockRenewal<'a, T>` carry it, and `target()` replaces `path()`.
  - `DavIfStateResolver::resolve_if_state` takes `&Self::Target`.
  - `DavDirectoryEnumerator` gains `type Collection: Send + Sync` and
    `collection_at(&DavPath) -> Collection`; `DavDirectoryPageRequest<'a, K, C>` carries
    `collection: &K` instead of `path`, and `read_next_directory_page` takes `&E::Collection`. The
    recursive executor names each collection it lists once through `collection_at`, so one
    enumerator serves a listing and the executor. `DavDirectoryPageRequest`'s `Debug` no longer
    shows the collection or the cursor, and needs neither to be `Debug`.
  - `methods::lock::{enforce_unlocked, unlock, refresh_lock, member_locks}` take `&T`.
  - New `methods::resource::{DavParent, resolve_parent}`: `resolve_parent` resolves a target's
    parent once, and `enforce_parent_collection` and `methods::lock::enforce_parent_unlocked` take
    only that `DavParent`.
  - Writes that commit (`create_dir`, `open_write`, `open_random_write`) still take a path and
    re-check in their transaction.
  - LOCK acquisition takes the request's resource (#579): `DavLockAcquireRequest<'a, T>::new`
    takes `&DavRequestResource<T>` instead of `&DavPath`, the public field `path` is replaced by
    `target()`, and `DavLockSystem::lock` takes `DavLockAcquireRequest<'a, Self::Target>`. A
    backend reads before its transaction whether the resource exists, and where a lock-null
    resource goes, from that target instead of resolving the path again; its transaction still
    checks both.

  Migration:

  | Before | After |
  |---|---|
  | `fs.metadata(&path)` | `let resource = DavRequestResource::resolve(fs, &request_head).await?;` once per request, then `fs.metadata(resource.target())`; other paths through `fs.resolve(&path)` |
  | `request_head.target`, `request_target.target` | `request_head.target()`, `request_target.target()` |
  | `enforce_if_header(if_header, resolver, &path, prefix, scheme, host)` | `enforce_if_header(resolver, &resource, prefix)` |
  | `plan_conditionals(if_header, resolver, &path, prefix, scheme, host, method, headers, meta)` | `plan_conditionals(resolver, &resource, prefix, headers, meta)`; the `_with_backends` form likewise |
  | `enforce_if_header_with_backends(if_header, fs, locks, &path, prefix, scheme, host)` | `enforce_if_header_with_backends(fs, locks, &resource, prefix)` |
  | `enforce_parent_unlocked(locks, &path, &credentials)` | `let parent = resolve_parent(fs, &target).await?;` then `enforce_parent_unlocked(locks, &parent, &credentials)` |
  | `enforce_parent_collection(fs, &path)` | `enforce_parent_collection(fs, &parent)`, with the same `parent` |
  | `transport::actix::enforce_if_header_with_backends` (removed, a forwarder) | `wire::headers::enforce_if_header_with_backends` |
  | `resolve_mutation_credentials(head, principal, fs, locks, prefix)` | `resolve_mutation_credentials(principal, fs, locks, &resource, prefix)` |
  | `read_next_directory_page(&enumerator, &path, …)` | `read_next_directory_page(&enumerator, &collection, …)`, `collection: &E::Collection` |
  | `DavLockAcquireRequest::new(&path, …)`, `request.path` | `DavLockAcquireRequest::new(&resource, …)`, `request.target()` |
  | in `DavLockSystem::lock`: re-resolving `request.path` in the transaction | re-resolve `request.target().path()` in the transaction; the target read before it only saves work |

- **`aster_forge_crypto` laid out by domain (breaking, #555)** — the source is grouped by domain:
  `password`, `digest` (`hex`, `sha256`, `token_hash`), `hmac` (with `key`) and `envelope`
  (`master_key`, `sealer`, `secret_envelope`); the `#[path]` module is gone. The public modules
  `aster_forge_crypto::hash` and `aster_forge_crypto::secret_envelope` are removed, so every item
  has one path, from the crate root: `hash::{sha256_hex, bytes_to_hex, hash_password, …}` and
  `secret_envelope::{encrypt_secret, decrypt_secret}` become `aster_forge_crypto::sha256_hex` and
  so on. Pure move: no behaviour change.
- **`aster_forge_db`'s test support moves under `testing` (breaking, #549)** — the three
  `test-support` modules leave the crate root, where `lock_wait` sat beside the production `lock`:
  `aster_forge_db::interleave` → `aster_forge_db::testing::interleave`, `aster_forge_db::lock_wait`
  → `aster_forge_db::testing::lock_wait` and `aster_forge_db::statement_log` →
  `aster_forge_db::testing::statement_log`. The items in them keep their names; the old paths are
  gone. `pause_point!`, `transaction::test_support` and `clock::LockAwareClock` stay where they are
  (#611 later moves the last two under `testing`).
  The modules `connection`, `metrics` and `sql` become private, so their items have one path, the
  crate root they were already re-exported at (`aster_forge_db::connection::Database` →
  `aster_forge_db::Database`, `aster_forge_db::metrics::DbMetricsRecorder` →
  `aster_forge_db::DbMetricsRecorder`, `aster_forge_db::sql::ExecuteSql` →
  `aster_forge_db::ExecuteSql`, and so on). Pure move: no behaviour change.
- **A live verification link is mailed again, not replaced (breaking, #230)** — asking for a
  link again used to issue a new one, so anyone who knew an address could end the link already
  in its owner's mailbox, and slow mail arrived dead. `VerificationTokenStore::issue_link_in`
  is replaced by `plan_link_in` (read under the account lock, before the product's mail
  allowance; `LinkPlan::is_repeat` tells the allowance which it is) and `mail_link_in` (the
  `Token` stage), which decides on the row it locked, whatever the plan read: the live link is
  mailed again while more than half its lifetime is left and its target, binding and key are
  unchanged, its expiry only ever moving earlier (`min(stored, now + lifetime, not_after)`,
  written under the lock); otherwise a new link is issued. `IssuedLink::is_repeat` says
  which it was. Two concurrent requests therefore share one link instead of one ending the
  other's; the allowance counts every mail once (a plan and its mail differ only when another
  request wrote the row in between, or the link crossed half its lifetime), so the links mailed
  stay within the new-link and repeat limits together. A link's secret is now HMAC-SHA-256 under a
  `LinkKey` over the purpose, subject and the issue's random id, so the store can derive it again;
  the table still holds only its SHA-256, and without the key nothing in it gives a link.
  - **Migration (products):** `connect_with` takes `TokenKeys` (`TokenKeys::derive(&master_key)`
    gives both the `CodeHashKey` and the `LinkKey`). Call `plan_link_in` where `issue_link_in`
    was, before the cooldown, and `mail_link_in(token, plan, lifetime)` at the `Token` stage. A
    repeat has the same `IssueId`, so give every link mail an idempotency key of its own.
    `MIN_CODE_HASH_KEY_BYTES` and `MAX_CODE_HASH_KEY_BYTES` are renamed `MIN_TOKEN_KEY_BYTES` and
    `MAX_TOKEN_KEY_BYTES` (both keys share them). Links issued before the update still verify;
    they are not mailed again.
  - `aster_forge_crypto::HmacSha256Key::mac` gives the raw 32-byte tag (zeroed on drop) beside
    `mac_hex`.
- **TOTP import judged before writing (breaking, #230)** — `mfa::TotpImport` (features `mfa` and
  `migrations`) is the one way a product imports its own TOTP factors, in its adoption migration
  after the account import. The product decrypts its rows with its own key and hands over
  `ImportedTotp` records (account, `TotpImportSecret`, `enabled_at`, the latest step it
  accepted); `TotpImportSecret` has no `Debug` or `Display` of its value and is zeroed on drop.
  Every record is judged before anything is written (`TotpImportProblem::{Duplicate,
  UnknownAccount, FactorExists, SecretSize, EnabledAt, StepAfterTheWindow}`, refusals carry the
  account and the problem, never a secret), then all are written in one transaction; a rerun after
  they were written is `AlreadyImported`. The import deletes nothing of the product's. It imports
  no recovery codes: a product's are stored with another hash (`AsterDrive`: Argon2) and can't
  become Forge's.
  `MfaStore::adopt_totp_secret_in` is removed, with `MfaField::{AdoptedSecret,
  AdoptedEnabledAt}`, `MfaFieldProblem::{Timestamp, OutOfRange}` and
  `MfaStoreError::AdoptedStepAfterTheWindow`.

- **Mail allowances of several windows (breaking, #230)** — a cooldown allowed one send per
  period; the design's limits are several at once (one a minute and four new links an hour;
  three a day to the same address). `CooldownStore::try_start_in` and `CooldownDecision` are
  replaced by `try_take_in(txn, purpose, subjects, &Allowance) -> AllowanceDecision { Taken,
  UsedUp { retry_after } }`. An `Allowance` is one to four `AllowanceWindow`s (`count` 1 to 16
  per `CooldownPeriod`, distinct periods), built from configuration; a plain cooldown is
  `Allowance::one_per(period)`. Each take is a stored slot: a take needs a free slot in every
  window of every subject, takes the earliest of each, and otherwise moves nothing. Windows are
  named by their period, so windows of one purpose with the same period share their slots
  across allowances (the minute shared by a new link and the same link again).
  `CooldownSubject::Pair(subject, address)` limits one requester's mail to one address, and
  `clear_in(txn, purpose, subjects)` frees a purpose's slots (a used link, a changed address).
  `delete_expired` deletes slot rows that are free again, the placeholders a take leaves
  included; it and `clear_in` lock rows one primary key at a time in key order, as a take does
  (the upkeep skipping rows a take holds), and delete by primary key, so neither deadlocks with
  a take. `VerificationFieldProblem::Duplicate` and `CooldownField::Windows` are new.
  - **Migration (products):** build an `Allowance` where a `CooldownPeriod` was passed, call
    `try_take_in` where `try_start_in` was, and match `AllowanceDecision`. The test-support read
    `find` is replaced by `slots` (`AllowanceSlotSnapshot` per taken slot). The log event is
    `verification allowance decided` (`decision` `taken` or `used_up`).
  - **Schema:** the unreleased entry `com.astercosm.forge.auth/m20261203_000002_verification_cooldowns`
    changes in place: one row per slot, primary key `(subject_digest, purpose, period_secs,
    slot)`. It is in no published version; databases migrated from master before this change
    must be recreated.

- **Mail allowances of several windows (breaking, #230)** — a cooldown allowed one send per
  period; the design's limits are several at once (one a minute and four new links an hour;
  three a day to the same address). `CooldownStore::try_start_in` and `CooldownDecision` are
  replaced by `try_take_in(txn, purpose, subjects, &Allowance) -> AllowanceDecision { Taken,
  UsedUp { retry_after } }`. An `Allowance` is one to four `AllowanceWindow`s (`count` 1 to 16
  per `CooldownPeriod`, distinct periods), built from configuration; a plain cooldown is
  `Allowance::one_per(period)`. Each take is a stored slot: a take needs a free slot in every
  window of every subject, takes the earliest of each, and otherwise moves nothing. Windows are
  named by their period, so windows of one purpose with the same period share their slots
  across allowances (the minute shared by a new link and the same link again).
  `CooldownSubject::Pair(subject, address)` limits one requester's mail to one address, and
  `clear_in(txn, purpose, subjects)` frees a purpose's slots (a used link, a changed address).
  `delete_expired` deletes slot rows that are free again, the placeholders a take leaves
  included; it and `clear_in` lock rows one primary key at a time in key order, as a take does
  (the upkeep skipping rows a take holds), and delete by primary key, so neither deadlocks with
  a take. `VerificationFieldProblem::Duplicate` and `CooldownField::Windows` are new.
  - **Migration (products):** build an `Allowance` where a `CooldownPeriod` was passed, call
    `try_take_in` where `try_start_in` was, and match `AllowanceDecision`. The test-support read
    `find` is replaced by `slots` (`AllowanceSlotSnapshot` per taken slot). The log event is
    `verification allowance decided` (`decision` `taken` or `used_up`).
  - **Schema:** the unreleased entry `com.astercosm.forge.auth/m20261203_000002_verification_cooldowns`
    changes in place: one row per slot, primary key `(subject_digest, purpose, period_secs,
    slot)`. It is in no published version; databases migrated from master before this change
    must be recreated.
- **A pool leaves a server that turned read-only (#467)** — `aster_forge_db`'s `PostgreSQL` and
  `MySQL` pools check, before handing out an idle connection, that the server accepts writes
  (`current_setting('transaction_read_only')`; `@@global.read_only OR @@global.innodb_read_only`),
  instead of pinging it, at the same cost of one round trip. While the server refuses writes, the
  pool closes one connection per 2 seconds (the first at once) and opens a new one, which resolves
  the host name again: after a failover that leaves the old primary running read-only, the pool
  has moved to the new primary within about its size times 2 seconds, without a restart or sqlx's
  30-minute `max_lifetime`. Between replacements a refused connection is still handed out (reads
  work, a write fails as `ReadOnly`), so a read-only window never costs a new connection per
  request. The first refusal logs a WARN (at most one a minute when the pool reaches writable and
  read-only servers at once), its recovery an INFO. Every Forge pool is a writer pool: pointed at a
  read replica, a pool replaces a connection every 2 seconds (no replica access type yet; one comes
  with a product that needs a replica pool). Not covered: a proxy that keeps routing new
  connections to the old primary. A `MySQL` account with `SUPER` or `CONNECTION_ADMIN` writes under
  `read_only` alone, but its pool still treats the server as read-only.

- **`ddl::binary_key` sorts by bytes on PostgreSQL too (#503):** the column gets `COLLATE "C"`
  there (`utf8mb4_0900_bin` on MySQL and `BINARY` on SQLite as before), so `ORDER BY` and keyset
  comparisons on these columns give the same order on all three backends (prefix queries use the
  range form, `k >= 'ab' AND k < 'ac'`). The unreleased Forge entries that use it change in
  place, and the PostgreSQL schema snapshots are regenerated; `EntityTable::binary_key` expects
  the collation on PostgreSQL.
  Comparing such a column with a default-collation column needs nothing (the non-default
  implicit collation wins); only a column declared with another non-default collation needs
  `COLLATE "C"` on one side. On PostgreSQL, `LOWER`, `ILIKE` and `~*` fold ASCII only on these
  columns. `binary_key` is a frozen `ddl` helper changed in place: allowed because no entry using
  it has been released; after the first release a new shape is a new helper. PostgreSQL databases
  migrated from master before this change keep the default collation (entries do not rerun, and
  the runtime schema check does not read collations): recreate them.

- **Forge-owned sessions (breaking, #230)** — sessions move from product tables into
  `aster_forge_auth_sessions` (accounts domain, a new migration entry), written only by the kernel
  (47, 2026-12-09):
  - `accounts::Sessions`, built with `Sessions::connect(&ready, tokens).await`. It refuses to
    start when a foreign key into the sessions table (a product's per-session extras) is not
    `ON DELETE CASCADE` (`SessionsConnectError::ExtrasNotCascading`, naming the table and the
    constraint as `CatalogName`s and the action as a `ForeignKeyAction`). `SessionTokens::new(signer, verifier)` signs and verifies a probe pair and
    refuses a signer and verifier that disagree (`SessionTokensError::{DomainMismatch, Signing,
    KeyMismatch}`):
    - `issue_in(SignedIn, lifetimes)` inserts the session row and signs its first pair; the
      restriction comes from the account.
    - `live(access_token) -> Option<LiveRequest>` reads the session row and its account per
      request. `SessionProof`, `PasswordChangeProof` and `AccessReviewProof` are built only from
      a `LiveRequest` (`::new(&live)`), so a session signed out on its own stops at its next
      request. `SessionProofError` keeps only `Restricted`.
    - `refresh(refresh_token, lifetimes)` rotates on the row under the account lock. Within
      `REFRESH_REUSE_GRACE` (10 s) the replaced token gets the same pair again; after it, reuse
      revokes this session only (`RefreshRefusal::Reused`). A refresh read on a clock behind the
      rotation's counts as inside the window, which grows by that skew.
    - `revoke_in`, `revoke_others_in(&HeldSession)`, `sign_out_in(&HeldSession)`, `list_in`
      (device list) and `delete_expired`: candidates read without a lock, their accounts locked
      `SKIP LOCKED` one primary key at a time, the candidates still present deleted by key with
      the ended condition checked again, so it waits for no one and locks no live row, no other
      account and no range (MySQL).
  - `lock_session`, `lock_for_admin` (the actor) and `reverify` lock the session row under the
    account lock and judge recency on its sign-in time. `SessionLock::Held(HeldSession)` is the
    lock and its live session as one value, the witness products' inserts of anything that gives
    access take.
  - `reverify` writes the session's sign-in time itself: `Reverified` has `held()`, `session()`,
    `signed_in_at()` and `into_held()`, no `into_parts`. `NoSecondFactors::sign_in` is async.
  - `bump_session_version` revokes every live session row of the account.
  - Pending sign-ins in `aster_forge_auth_pending_sign_ins` (a new migration entry,
    `m20261209_000002_pending_sign_ins`): `MfaStore::second_factor_in` answers
    `SignInDecision::SecondFactorNeeded(PendingToken)` after starting one, and
    `Sessions::find_pending(&token)` looks it up before the transaction and
    `AccountStore::continue_sign_in(auth, &lookup)` locks the account first, then the row, at the
    `Flow` stage (`ContinuedLock`). A code of the account's active TOTP completes it and deletes
    the row; without TOTP by then the step answers `SignInDecision::SignInAgain`, spending
    nothing. It ends with the account's sessions or its disabling, at
    `PENDING_SIGN_IN_LIFETIME` (5 minutes), and beyond `PENDING_SIGN_INS_KEPT` (5) per account. `FirstFactor::from_mfa_flow` is removed. The startup
    cascade check and `delete_expired` cover the table.
  - Bearer sessions for launchers (`SessionCredential::Bearer`, in the same table):
    `issue_bearer_in(signed_in, lifetime, keep)` stores only the token's SHA-256 and revokes the
    account's oldest live bearer sessions beyond `keep` (`BearerSessions`, 1 to 100), and refuses
    an account that must change its password (`BearerIssue::Restricted`); `bearer(&token)` checks
    one on every request and makes no session proof; `rotate_bearer_in(&held, &token, lifetime)`
    replaces the token on the same `sid`, once, locking only the held account's row;
    `revoke_bearer_in(&held, &token)` invalidates one, fenced on the token; `revoke_bearers_in(&held)`
    signs the launchers out and leaves browser sessions and the version alone. A check constraint
    keeps the two kinds' columns apart, so MySQL 8.0.19 or later is required (check constraints
    are enforced from 8.0.16; the documented minimum, not yet checked at startup, #536). `revoke_others_in` ends other browser sessions only; `list_in` lists both kinds.
  - The account import moves every `session_version` on by one, so every token issued before
    the upgrade ends (also those checking only the version); the largest version is refused
    (`ImportProblem::AtTheLargest`, fix `ResetSessionVersion`).
  - Removed: `RefreshTokenService`, `RefreshSessionStore`, `RefreshCoordinator`,
    `classify_refresh`, `RefreshPolicy`, `RefreshRotationRequest`, `RefreshSession`,
    `RefreshDecision`, `RefreshRejection`, `RefreshStoreOutcome`, `RefreshError`,
    `RefreshOutcome`, `ClientContext`, `ReuseWindow`, `RefreshConcurrency`,
    `AuthError::{ResourceLimit, Cancelled}`, and `JwtSigner::issue`. `JwtSigner::new(key, domain, ids)` takes no clock, and signing is
    crate-private: only `Sessions` signs, from a row it wrote.
  - `jwt` is verification only (`JwtVerifier`, claims); `JwtSigner`, `IdSource` and
    `RandomIdSource` need `accounts`. The JWT contract tests moved in-crate, and the
    `session_flow` example runs the whole path on SQLite.

- **The config store takes only values the registry made (breaking, #522)** — a registered
  setting could still be saved without its write check (`upsert` took a string), so a value its
  type refuses could reach the table and refuse the next start. Every store write now takes a
  value only `ConfigRegistry` makes, so an unchecked save of a registered key does not compile.
  - New in `aster_forge_config::system`: `CheckedValue` (a registered setting's value that passed
    `normalize_value`), `CustomValue` (a custom key's value) and
    `StorageValue::{Registered, Custom}`. Their fields are private and only the registry builds
    them. `normalize_value` and `value_to_normalized_storage` return `CheckedValue`,
    `value_to_storage_for_key` returns `StorageValue` (still the one entry for a request), and
    the new `ConfigRegistry::custom_value(key, value)` builds a `CustomValue` from a stored form,
    refusing a registered key with the new `ConfigCoreError::RegisteredKeyAsCustom`.
  - `SystemConfigUpsert` drops `key` (the value carries it) and its `value` is a
    `&StorageValue`. `ensure_system_value_if_missing` takes a `&CheckedValue`, and the
    `rewrite_value_in` closure returns `Option<CheckedValue>`; a rewrite returning another key's
    value is refused with the new `SystemConfigStoreError::RewriteKeyMismatch` and writes
    nothing. The store writes only what its own registry made: a `CheckedValue` carries the
    `RegistryId` of the registry that checked it, and one from any other registry (even for the
    same key) is the new `SystemConfigStoreError::ForeignCheckedValue`; a custom value of a key
    the registry declares is the new `SystemConfigStoreError::RegisteredKeyAsCustom`.
    `rewrite_value_in` now refuses a key the registry does not declare with
    `UnregisteredSystemKey`, before any statement (it used to rewrite a custom row too).
  - `ConfigRegistry::new` is gone: a registry is built only by `define_config_registry!`, which
    gives it its new `RegistryId` (`ConfigRegistry::id`): the `TypeId` of the marker type that
    invocation declares, so two registries never share one. The macro also
    takes a definitions slice: `define_config_registry! { pub static CONFIG_REGISTRY =
    ALL_CONFIGS; }`, with the same compile-time key checks.
  - Secrets: the new `SealedSecret` setting type (not set, or a well-formed secret envelope)
    and `SettingValue::SEALED`. A sealed setting is sensitive, its check accepts only an
    envelope (plaintext is `InvalidTypedValue`), and `value_to_storage_for_key` /
    `value_to_normalized_storage` refuse it with the new `ConfigCoreError::SealedSetting`: the
    product checks the plaintext, seals it and passes the envelope to `normalize_value`. The
    check is `aster_forge_crypto::SecretEnvelope` (feature `secret-envelope-format`, under Added).
  - Check against a lookup read in the writing transaction. Startup seeding and legacy repair
    check against the stored rows (repair a setting others depend on first):
    `SyncConfigSnapshot::from_configs(store.list_all_in(&txn).await?)` is the lookup.
  - There is no bypass, not even behind `test-support`: a test that needs a stored value the
    check refuses seeds the row with plain SQL.
  - **Migration (products):** build the value with the registry before the store call:
    `upsert_in(txn, SystemConfigUpsert { value: &registry.value_to_storage_for_key(&lookup, key,
    &value)?, .. })`, `ensure_system_value_if_missing(&registry.normalize_value(&lookup, key,
    value)?)`, and end a legacy repair with `normalize_value` on the repaired text.
- **Chunked reads with read-ahead on read-only Linux mounts (breaking, #453)** — every read of
  the read-only FUSE mount was one backend request (128 KiB kernel reads under
  `FOPEN_DIRECT_IO`), so a sequential read was bound by request latency.
  `aster_forge_cloud_files_core` adds `ContentReader` (one revision of one file, read in whole
  chunks; from the second sequential read on, the next 1, 2, 4 chunks kept in flight),
  `ReadAhead` (policy, one chunk cache for all readers whose bytes never exceed the budget,
  least recently used chunks evicted first, a spawner), `ReadAheadPolicy` (default 1 MiB chunks,
  up to 4 ahead per reader, 16 read-ahead requests in all; `within(&limits)`), `ContentReadError`
  and `CloudFilesCoreError::InvalidReadAheadPolicy`. Read-ahead no read asked for is cancelled on
  seek, eviction and close, and a failed read-ahead is fetched again by the read that needs it.
  In a model of a 64 MiB read with 20 ms per request and a 100 MiB/s link, `read_file` is at
  least ten times faster (benchmark in the Linux contract tests).
  The Linux read-only engine reads through it. `FOPEN_DIRECT_IO` stays: the kernel page cache and
  its file size belong to the inode, and a remote size change would cut or zero-fill an older
  handle's reads. Writable opens still read the whole file (#509).
  - **Migration (products):** `LinuxReadOnlyEngine::new` takes a `ReadAhead` as its fourth
    argument (`ReadAhead::new(ReadAheadPolicy::DEFAULT, budget_bytes, spawn_read_ahead)`; a
    budget of 0 for the engine inside a writable mount), and `open_file` returns
    `LinuxOpenedFile` (`.handle()` for the old value).
- **One typed declaration per runtime setting: `aster_forge_config::ConfigKey<T>` (breaking,
  #512, #510)** — a runtime setting is declared once, as
  `const KEY: ConfigKey<T> = ConfigKey::new("key", default)`, and its key, type, default, write
  check and read all come from that constant. `KEY.read(lookup)` reads it (the default when
  nothing is stored, a `ConfigReadError` naming the key when the stored value does not parse);
  `KEY.definition()` is its registry definition: value type `T::VALUE_TYPE`, default stored as
  `T`'s `Display`, and a write check that parses the value as `T` and stores `T`'s `Display`. So
  every definition has a write check, the write check and the read cannot disagree, and what is
  saved reads back.
  - `SettingValue` (new) is what a setting holds: `FromStr` (its error never contains the input),
    `Display` (the stored form, which `FromStr` reads back) and `VALUE_TYPE`. Forge implements it
    for `Bounded<B>`, `FiniteF32`, `Switch`, `bool`, `String` and the new `MultilineText` and
    `StringList` (a JSON array of strings). A setting with rules of its own is a product type
    that implements it.
  - `ConfigDefinition`'s fields are private. `ConfigKey::definition()` is a `const fn` on
    `&'static self`, so a definition list stays a `static`; the metadata is set with `const`
    builders (`i18n`, `in_category`, `described`, `restart_required`, `sensitive`,
    `visible_to`, `validated_with`) and read with getters named like the old fields (`key()`,
    `value_type()`, `default_storage()`, `category()`, ...). Unset metadata keeps
    `private_system()`'s defaults.
  - A value that does not parse as its setting's type is refused with the new
    `ConfigCoreError::InvalidTypedValue { key, source }`: a validation error like `InvalidValue`,
    its source the type's parse error, which names the rule and never the value. #478's
    `normalize_parsed` refused with `RejectedValue`, whose source products classify by their own
    error types, so a mistyped value was a server error in one product (#510). `RejectedValue`
    is now only a dependency validator's refusal.
  - `parse_single_string_enum_selection` and `parse_string_enum_set_selection` take no key and
    return a `ConfigValueProblem`, for a product type's `FromStr` (the key comes from the
    `ConfigKey`). `parse_string_enum_set_selection` takes the authoritative order and returns the
    items in it; an item `parse` knows but the order leaves out is refused as unknown.
  - Forge's own text settings are types too, so no product wraps Forge's normalizers:
    `aster_forge_mail::{SmtpHost, MailFromAddress, MailFromName, MailTemplateSubject,
    MailTemplateBody}` (`aster_forge_mail` now depends on `aster_forge_config`, default features
    off) and `aster_forge_utils::avatar::GravatarBaseUrl` and `aster_forge_utils::url::PublicSiteOrigins`
    (their `SettingValue` impls live in `aster_forge_config`, as `Bounded`'s do). Each stores
    exactly the text the normalizer it replaces stored, so existing rows parse as they are and
    nothing is rewritten on upgrade. Removed with them: the six
    `aster_forge_mail::normalize_*_config_value` functions (the mail security setting is a
    `ConfigKey<Switch>`), `MailConfigResult`, `MailConfigField::Security`,
    `MailConfigProblem::NotABoolean`, `normalize_gravatar_base_url_config_value`,
    `gravatar_base_url_or_default`, `parse_public_site_origins`,
    `normalize_public_site_origins_config_value` and `runtime_public_site_origins_with` (the last
    two readers skipped an invalid stored value or entry; a stored value that does not parse now
    follows #478's rule: refused at startup, the last good value kept while running).
    `parse_public_site_origin_entries` is private.
  - `aster_forge_validation`'s text settings, the same way (#501): `display::DisplayText<B>` and
    `display::PublicAssetUrl<B>`, bounded by a `TextBounds` marker (`MAX_BYTES`, `NAME`, as
    `Bounds` does for `Bounded`), and `email_policy::EmailPolicyList` as a JSON-array setting
    (compact JSON of its sorted entries). Their `SettingValue` impls live in `aster_forge_config`,
    which now depends on `aster_forge_validation`; the stored forms are the ones products' normalizers
    wrote. Removed: `normalize_bounded_display_text`, `normalize_public_asset_url`,
    `normalize_email_policy_items` and the lenient readers `display_text_or_default`,
    `public_asset_url_or_default`, `strip_control_chars` and `EmailPolicyList::from_items_lossy`,
    which replaced or skipped an invalid stored value at startup too.
  - `aster_forge_config::test_support::assert_setting_round_trips(&KEY, samples)` (feature
    `test-support`) checks that a setting type stores what it reads: each sample parses, its
    `Display` fits the type's `VALUE_TYPE` and parses back to an equal value that prints the
    same text, and so does the key's default. Every Forge setting type is tested with it; call it once per product type.
  - Removed: `ConfigDefinition`'s public fields, `ConfigDefinition::private_system()`,
    `ConfigNormalizer` and the `normalize_fn` field, `read_parsed`, `normalize_parsed`,
    `normalize_string_enum_set_selection` (use `parse_string_enum_set_selection`, whose result is
    in authoritative order) and `parse_string_array_config_value` (use `StringList`).
  - **Migration (products):** per setting, one `ConfigKey<T>` constant replaces the key constant,
    the default function, the `ConfigDefinition` literal and the normalizer: list
    `KEY.definition()` with its builders in `define_config_registry!`, turn each hand normalizer
    into the `FromStr` of a type (the shared `value_normalizer!`-style macros go), and read with
    `KEY.read(values)?` in `DerivedConfig` build functions. Map `InvalidTypedValue` to the
    validation error. A number or boolean definition that had no normalizer now refuses a value
    its type refuses, where it used to store any finite number or any boolean.
  - **A plain `String` (and `MultilineText`) setting is stored as given:** no trimming, no case
    folding. A definition whose normalizer trimmed or canonicalized its text (a site URL, CORS
    origins, an email domain list, a mail subject) needs a type of its own that does it, or the
    rule is silently lost. A `StringList` is stored as compact JSON (`[ "a" ]` becomes `["a"]`).
- **Cache groups replace `invalidate_prefix` (breaking, #451)** — `CacheBackend::invalidate_prefix`
  scanned the whole keyspace (Redis `SCAN`, every memory entry), seconds on a large Redis.
  Entries that are invalidated together now belong to a `CacheGroup` (a static root, then any
  number of child segments, so groups nest), and `invalidate_group` drops the group's generation:
  one `DEL`, one memory operation, whatever the group holds. A read is one script call.
  - **New trait methods** (no defaults; wrappers forward them): `lookup_in_group(&group, leaf)`
    returns a `GroupLookup { value, fill }`; `fill_in_group(fill, value, ttl)` stores a fresh
    value as a compare-and-set that refuses when the entry's groups were invalidated or the entry
    deleted since the lookup, so a value loaded before a change is never cached after the
    change's invalidation; `delete_in_group(&group, &leaves)`; `invalidate_group(&group)`.
    `CacheExt` adds the JSON forms `lookup::<T>` and `fill`. A backend that keeps nothing answers
    `GroupLookup::uncached()`.
  - **Guarantees:** a lookup that starts after `invalidate_group` returns never sees an entry
    filled before it, on both backends. Generations never repeat (Redis: 128 random bits; memory:
    a counter), so an expired or evicted generation only costs misses. A fill keeps every
    generation of its group live as long as the entry. On Redis outages groups use the local
    fallback, which is voided when Redis recovers; deletes Redis did not confirm are kept and
    repeated before this instance reads groups from Redis again, collapsing into their root
    groups past 1,024 keys (`CacheEvent::GroupDeletesCollapsed`,
    `aster.cache.group.delete.collapses`).
  - **Migration (products):** give each prefix a group (`"team_access:{id}:"` becomes
    `CacheGroup::new("team_access").child(id)`), read with `lookup` and store with its `fill`
    instead of `get`/`set`, delete single entries with `delete_in_group`, and call
    `invalidate_group` where `invalidate_prefix` was called. Coalescing around prefix
    invalidation (AsterDrive#851) is no longer needed. The Redis operation labels
    `invalidate_prefix_scan` and `invalidate_prefix_delete` are replaced by `group_lookup`,
    `group_fill` and `group_delete`.
- **`mfa`, `verification` and `external` imply `accounts` (#230)** —
  their writes for an account take a witness only the account store's locks give.
- **Only `AccountStore` locks an account into an auth transaction (breaking, #230)** —
  `AuthTxn::account_locked` is no longer public: the witness's `stage::Account` is entered only
  through `accounts::AccountStore`'s locks, so the account it names is always the row Forge locked.
  - **Migration (products):** replace the product's own account lock and `account_locked(id)` with
    `accounts.lock(auth, id)` (or `lock_session`, `lock_first_factor`, `lock_for_admin`), and use
    the returned `Held`: `held.advance::<Stage>()` and `held.auth()` where a store takes the
    witness. This needs the account table (feature `accounts`), which products adopt with their
    account migration.
- **`UsernamePolicy::new` refuses `~` and more than 64 characters (breaking, #230)** — every
  `Username` fits the 64-character `username` column of `aster_forge_auth_accounts`
  (`MAX_USERNAME_LEN`), and `~` is kept for the names of deleted accounts. Both are compile errors
  in a `const` policy. `ASCII_4_TO_16` is unchanged.
- **`Restriction::ReviewAccess` (breaking for exhaustive matches, #230)** — a session restricted
  to reviewing what keeps access to the account, and signing out. Serialized as
  `"review_access"`.
- **Breaking: an audit request waits at most five seconds for its direct write (#457)** —
  `AuditWriter::record` (and `ManagedBatchWriter::record`) could hold a request for about two
  minutes when its record took the overflow slot: up to a minute for the write in flight, then up
  to a minute for its own attempt. Now the caller waits at most `aster_forge_runtime::DIRECT_WAIT`
  (5 s) and then gets the new `AuditRecordError::DirectPending` (`RecordError::DirectPending`):
  accepted, not confirmed, still owned and written by the writer, as after `DirectFailed`.
  Nothing failed yet, so it carries no `WriteFailure`. An exhaustive `match` adds the arm.
- **`aster_forge_xml`: `XmlFragment` replaces `ValidatedXml`; character data follows XML 1.0
  (breaking)**
  - `XmlFragment` is one validated, self-contained element kept as text, for elements that a
    product stores and writes back (dead property values, LOCK owners, unknown extensions).
    `from_element`, `from_stored` (one streaming pass, no arena) and
    `XmlStreamReader::capture_current` give the same form: all character data is kept, CDATA byte
    for byte; comments and processing instructions are dropped; the root declares the outer
    namespaces the element uses, and only those, and carries the inherited `xml:lang`. A prefix
    that begins a word of content, as in `xsi:type="xs:boolean"`, counts as used.
    `ValidatedXml`, which kept the document's arena, is removed. Keep an `OwnedDocument` to query a
    document.
  - `capture_current` also takes an empty element.
  - `XmlStreamWriter::write_fragment` replaces `validated_subtree`. A fragment no longer depends on
    the writer's default namespace, so `XmlDataProblem::SubtreeInheritsDefaultNamespace` is
    removed, and `SubtreeWithoutParent` is `FragmentWithoutParent`.
  - Text and the references in it are one text node. `ParseOptions::trim_whitespace` trims that run
    once, and only XML white space (§2.3), so `Tom &amp; Jerry` no longer becomes `Tom&Jerry`. The
    new `is_xml_whitespace` is the same test.
  - Line ends are normalized as §2.11 requires: a literal CRLF or CR in text or CDATA is read as
    one line feed.
  - Every reader refuses `]]>` in text (§2.4, the new `XmlSyntaxProblem::CdataEndInText`), and an
    attribute without white space before it or with `<` in its value (§3.1,
    `XmlSyntaxProblem::Attribute`). The scanner refuses invalid references in attribute values, as
    the other readers did.
  - Checking prefixes and attribute names takes linear time: a namespace name is compared where it
    is declared and by number after that. `xmlns:xml` counts toward `max_namespace_bindings` in the
    stream reader too.
  - `ElementRef::raw_xml` is exact in a document that starts with a byte order mark. It was three
    bytes off.

- **`aster_forge_webdav`: a failed COPY or MOVE step names its side, not a URL (breaking for
  backend implementers, #458)**
  - **A locked source member of a MOVE appears under its source URL (RFC 4918 §9.9.4).** The 207
    used to name its destination, because a step reported every failure under
    `DavMutationCommand::affected_path`, which preferred the destination. `DavMutationStepError`
    now carries a `DavMutationTargetRole`, and the executor reports the failure under the URL of
    that side. A parent counts as the side of its member; a deletion has one resource, which either
    side names; for `transfer_tree` the sides are its two roots. `affected_path` is removed.
  - A single failure of the source of a COPY or MOVE, its Request-URI, with nothing committed, is
    the status of the request, as a failure of the destination already was. It used to be a 207.
    `DavMutationOutcome::source` is new.
  - `PrepareCollection` on an existing collection leaves it with the source's dead properties only
    (RFC 4918 §9.8.4, §9.9.3, RFC 3253 §1.7): a backend removes the destination's own first. This
    is a contract statement; Forge stores no dead properties.
  - GET keeps `Content-Encoding: identity`, and the code says why: RFC 9110 §8.4 advises against
    it, but with their default settings it is the only thing that stops actix-web's `Compress`
    and tower-http's `CompressionLayer` from compressing a response with a strong `ETag` and
    `Accept-Ranges`.

  | Product code | Change |
  |---|---|
  | `DavMutationStepError::locked(path, refusal)`, `status(path, status)`, `backend(path)`, `from_backend(path, &error)` | the same with a `DavMutationTargetRole`: `Source` for the source or its parent, `Destination` for the destination or its parent, either for a deletion |
  | `command.affected_path()` | the side of the check that failed |
  | `DavMutationStepError::{Locked, Status} { affected_path, .. }` | `{ role, .. }` |

- **`aster_forge_webdav`: LOCK owners and dead property values are `DavXmlFragment`s, not trees
  (breaking)**
  - **A property value keeps every character (RFC 4918 §4.3).** PROPPATCH trimmed the text of
    values and owners. White space between the protocol elements around them is still formatting.
    Comments and processing instructions are dropped. Values stored before are already trimmed.
  - `DavXmlFragment` is validated, self-contained text: store `as_str()`, read it with
    `from_stored(bytes)`. `DavPropertyElement::{Element, Fragment}` is a property in a response.
    `DavXmlElement` is only for XML the server composes: `parse` and `parse_reader` are removed, and
    `DavXmlNode` is `Element`, `Text` or `Fragment`.
  - `DavPropertyElement::from_stored(&prop)` says how a stored value appears in a response: XML with
    the property's own name is written as stored, with its own prefixes; any other value is text,
    written escaped below the property's name. A character XML cannot express becomes U+FFFD. It
    replaces `dav_dead_property_element`, which also renamed a `lang` attribute of the root to
    `xml:lang`. That repaired values stored with `xmltree`, which lost the prefix, but changed a
    client's own `lang`; such old values now lose their language tag.
  - A dead property whose name or namespace is not valid XML, such as `my prop` stored through a
    product's own API, is left out of `allprop` and `propname` with a warning. It used to make the
    whole response fail. An invalid stored prefix is replaced, and an empty stored namespace means
    none.
  - Request bodies have at most 10,000 elements (more is `DavXmlError::TooLarge`) and 32 levels
    (`DavReportLimits::maximum_xml_depth` defaults to 32). Stored values keep the earlier limits,
    and a response has room for any of them.
  - `expand-property` replaces the hrefs of a value in document order, reading it as a stream. The
    properties that one report reads, hrefs included, are at most
    `DavMultiStatusLimits::maximum_output_bytes` long together; a larger report stops
    with 507. Values that nest too deeply in each other are a 507 too, no longer a 500.
  - A property in the namespace of the `xml` prefix, such as `<xml:note/>`, can be set, listed and
    reported as missing. Its name used to make the response fail.
  - Serializing composed XML keeps one table of namespace bindings instead of a copy for each level.
    `DavPropertyMaterializationLimits::maximum_bytes` counts names, attribute values, text and stored
    XML, no longer an estimate of memory.
  - `DavRequestedProperty::from(&prop)` is the name of a stored property.
    `aster_forge_xml::{is_xml_char, XML_NAMESPACE_URI}` and `XmlStreamReader::position` are new.

  | Product code | Change |
  |---|---|
  | `DavLock::owner: Option<Box<DavXmlElement>>`; `owner` of `DavLockAcquireRequest`, `DavLockPlan::Acquire`, `DavLockRequestBody` and `DavLockXml` | `DavXmlFragment`; store `owner.as_str()`, and leave out (and log) an owner that `from_stored` refuses |
  | `patch.property.{name, namespace, prefix}`, `patch.property.element.to_bytes()?` | `patch.property.name()`, `namespace()`, `prefix()`, `as_str()` |
  | `dav_dead_property_element(..)` | `DavPropertyElement::from_stored(&prop)`; `dav_property_name_element` in a PROPPATCH response |
  | `DavPropStat { properties: vec![element] }`, `DavExpandPropertyValue::Element(element)` | `element.into()` |
  | `DavXmlElement::parse` on a response in a test | `aster_forge_xml::BorrowedDocument` |

- **`aster_forge_webdav`: one backend contract change for GET, PROPFIND and collection COPY/MOVE
  (breaking for backend implementers, #447, #448, #450)**
  - **GET and HEAD send validators and bytes of one version (#447).** The path used to be resolved
    once for the headers and again for each opened stream. A write in between could produce a 200
    or 206 with the old `ETag` and the new bytes, or a multi-range response whose parts came from
    different versions. `DavRepresentation` (`DavMetaData` plus `open(range)`) replaces
    `DavDownloadSource`. A download plan owns the representation it was made from, takes the
    `Content-Type` from it and opens its bytes. `DavDownloadOpenError::RepresentationGone` is new.
  - **A PROPFIND can read its locks with one query (#450).** `member_locks(locks, collection)`
    replaces `discover_many`, and `DavLock::covers(path)` selects each member's locks.
    `DavFileSystem::get_props_many` is removed: it was keyed by path, so a backend had to resolve
    every child of a listing again.
  - **Collection COPY and MOVE can be one commit (#448).** `DavMutationPort::transfer_tree` is
    called before any per-node step. `Declined` (nothing written) continues node by node with the
    same responses as before; an error is final. `DavMutationRequest` and
    `DavMutationCommand` have a new field, `overwrite`: with `Overwrite: F`, a destination that
    appears during the request is a 412 and its members are not deleted (RFC 4918 §9.8.4).
  - **COPY and MOVE refuse a destination that contains the source (RFC 4918 §9.8.4, §9.9.3).**
    `MOVE /a/x` to `/a/` with `Overwrite: T` deleted `/a/` first, and the source with it. It is now
    403 in `plan_copy_move_request` and in `execute_recursive_mutation`, before anything is written.
  - **A collection that is no longer empty is not removed.** `DavMutationStepKind::DeleteCollection`
    fails with 409 if another request added a member meanwhile, and the ancestors stay (§9.6.1).
  - **Locks check the lock creator (RFC 4918 §6.4).** A lock used to be satisfied by its token
    alone. Now the authenticated principal must also have created it. `DavLock::creator` replaces
    `principal`; a lock without one was not created by a `WebDAV` principal, and no `WebDAV`
    request can use, refresh or remove it. `unlock` and `refresh_lock` are new. UNLOCK by anyone
    but the creator is 403, unless `DavLockSystem::may_remove_lock` allows it. Anonymous requests
    get no locks.
  - **Shared locks of other principals (RFC 4918 §6.2).** They no longer block a request whose own
    shared lock protects the same resources, also from another lock root. A depth-0 shared lock no
    longer gets a request past a depth-infinity one. `DavMutationCredentials::blocking_lock`
    decides, before execution and in the writing transaction. Forge drops expired locks from
    every list it reads.
  - A refused LOCK can name the conflicting lock: `lock_acquire_conflict_response` (423 with
    `DAV:no-conflicting-lock`, §7.4). A 423 no longer asks for a token the request submitted.
  - **A lock token counts as submitted wherever it appears in `If` (RFC 4918 §7.5.2, §10.4.1).** A
    token tagged with a member of the locked collection used to be refused. The header must still
    evaluate to true. `resolve_mutation_credentials` checks that and returns the
    `DavMutationCredentials` every lock check now takes. A refresh with two different tokens in
    `If` is 400 (§9.10.2).
  - `DavFileSystem` loses `remove_dir`, `remove_file`, `rename`, `copy`, `have_props`, `get_props`
    and `patch_props`, and `DavLockSystem` loses `delete`. The protocol layer never called them.

  | Product code | Change |
  |---|---|
  | `impl DavDownloadSource` | Resolve the path once into a type that implements `DavRepresentation`; `open(None)` was `open_full`, `open(Some(range))` was `open_range` |
  | `plan_download_response*(.., length, content_type, etag, modified)`, then `open_download(source, &path, body)` | `plan_download_response*(.., representation)`, whose `content_type()` is sent, then `plan.download.open()`; `plan.download.body()` shows the selected read |
  | Matching on `DavDownloadOpenError` | On `RepresentationGone`, resolve and plan again once, then answer 500. Return `NotFound` from `open` only when that version's bytes no longer exist |
  | `get_props_many(&paths, ..)`, `get_props`, `have_props` | Query by the resource ids the directory page already holds |
  | `discover_many(&paths)` per page | `member_locks(locks, &collection)` once per request, then `lock.covers(&child)` |
  | `impl DavMutationPort` | Add `transfer_tree`; `Ok(DavTreeTransferOutcome::Declined)` keeps today's per-node behavior. Before that, rename in place if a MOVE's destination resolves to the source itself, return 403 if the destination contains the source or is the source of a COPY, and 412 if `overwrite` is `DavOverwrite::Forbidden` and the destination exists. Check `command.overwrite` in transfer steps. `DeleteCollection` removes only an empty collection, decided under the lock that creating a member takes |
  | `DavMutationStepError::locked(path, lock_root)` | `locked(path, blocking.refusal(&lock_root))`; see the #471 entry |
  | `DavMutationRequest { .. }` | Set `overwrite` from the request head |
  | `enforce_unlocked(.., prefix, if_header, scheme, host)`, also under `actix` | `resolve_mutation_credentials(&request_head, principal, ..)` once, then `enforce_unlocked(locks, path, depth, &credentials)`; the same for `enforce_parent_unlocked` |
  | `credentials.submitted_lock_tokens`, `submitted_lock_tokens*`, `DavLockSystem::check` | `credentials.blocking_lock(target, depth, &facts, now)` in the writing transaction, once for each target and parent with that target's locks; its documentation lists them |
  | `DavMutationCredentials::{default, merge}`, `DavWriteOptions::default` | One value for the whole request; `without_tokens(principal)` when there is no request |
  | `lock_system.unlock(..)`, `lock_system.refresh(..)` | `aster_forge_webdav::methods::lock::{unlock, refresh_lock}`; map `DavLockError::Forbidden` to `lock_forbidden_response()` |
  | `impl DavLockSystem` | Add `now`; fill `creator`; store `request.creator()` with a new lock; check expiry in the `lock` and `refresh` transactions; refuse a new lock that overlaps one without a creator; `unlock` and `refresh` take a `DavLockRemoval` or `DavLockRenewal` |
  | `plan_lock_request(.., prefix, ..)` | Pass `&principal` instead; handle `AnonymousPrincipal` |
  | `DavFileSystem::{remove_dir, remove_file, rename, copy, patch_props}`, `DavLockSystem::delete` | Remove the implementations; use `DavMutationPort` and the product's PROPPATCH transaction |

- **`aster_forge_webdav`: a lock first seen in the writing transaction answers 423 like the check
  before it (breaking for backend implementers, #471)**
  - **One value for a refused lock: `DavLockRefusal::{TokenNotSubmitted, NotUsable}`, each with
    its `lock_root`.** `DavBlockingLock::refusal(&lock_root)` makes it from the lock decision, and
    every lock failure holds it unchanged: `DavWriteError::Locked(refusal)`,
    `DavMutationStepError::Locked { affected_path, refusal }` and
    `DavLockError::ParentLocked(refusal)`. `NotUsable` (the token was submitted, but the principal
    may not use the lock) replaces the `token_submitted: bool` these used to carry, and
    `DavBlockingLock`'s fields are private: `index()` and `refusal(..)` read it.
  - `DavWriteError::{Locked, PreconditionFailed, Backend}` replaces `DavLockEnforcementError`. `enforce_unlocked` and
    `enforce_parent_unlocked` return it, and so do the backend methods that open or commit a change
    of one resource: `DavFileSystem::create_dir`, `open_write`, `open_random_write`, both `finish`
    methods and `DavVersionControlPort::version_control`. `create_dir` could not report a lock at
    all, and the others could not say which one, so their 423 had no `DAV:lock-token-submitted`.
  - `write_error_response(prefix, &error)` answers all of them. It replaces
    `actix::lock_enforcement_error_response`, `lock_conflict_response` and
    `lock_unusable_response`.
  - `DavBackendErrorKind::Locked` is removed: it named no lock.
  - `DavLockError::ParentLocked(DavLockRefusal)` is new, for a LOCK that would create a resource in a collection
    whose lock the request does not satisfy (RFC 4918 §7.4). `Conflict` would answer it with
    `DAV:no-conflicting-lock`.
  - **No `bool` in the public API selects a mode.** Each became an enum named after the protocol
    value it carries:
    - `DavOverwrite::{Allowed, Forbidden}` (RFC 4918 §10.6, `T` and `F`) in `DavRequestHead`,
      `DavMutationRequest`, `DavMutationCommand`, `DavTreeTransfer`, `plan_copy_move_request` and
      `parse_overwrite`, which still defaults to `Allowed` when the header is absent.
      `DavRequestHead::overwrite` is no longer an `Option`: the default is already applied.
    - `DavLockScope::{Exclusive, Shared}` (§14.13) replaces `shared` and `DavTreeDepth::{Zero,
      Infinity}` (§9.10.3) replaces `deep` in `DavLock`, `DavLockAcquireRequest` (and `new`),
      `DavLockFacts`, `DavLockPlan::Acquire`, `DavLockXml` and `DavLockRequestBody`. The depth of an
      operation in a lock check is a `DavTreeDepth` too: `enforce_unlocked`,
      `DavMutationCredentials::blocking_lock` and `DavLockSystem::conflicting_locks`.
    - `DavWriteMode::{CreateOrReplace, CreateOnly, ReplaceOnly}` replaces `truncate`, `create` and
      `create_new`. Three bools allowed combinations that mean nothing, such as `create_new`
      without `create`. The mode is in `DavPutWritePlan::Replace { mode }` and an argument of
      `DavWriteSystem::open_write`; `DavWriteOptions` has none. A partial write therefore cannot
      create its target, and `X-Update-Range` on a missing target is now `PartialTargetMissing`
      (409), like `Content-Range`. Every `If-Match` plans `ReplaceOnly`, entity tags included, so
      a file deleted after the plan is not created again. A write that the mode does not allow is
      `DavWriteError::PreconditionFailed`, which `write_error_response` answers with 412 (RFC 9110
      §9.3.4, §13.1.1, §13.1.2).
    - `DavDownloadMethod::{Get, Head}` replaces `head_only` in `plan_download_response` and
      `plan_download_response_with_multi_range`.
    - `DavTreeDepth::{Zero, Infinity}` replaces `DavMutationRequest::recurse_collections`
      (now `depth`) and `DavCopyMovePlan::recursive_collection` (now `depth`).
      `DavCopyMovePlan::destination_deep` is removed. Before execution, a COPY or MOVE checks the
      locks of both roots and their parents at `DavTreeDepth::Zero`; a locked member is found in
      the transactions and named in the 207 (RFC 4918 §9.8.3, §9.9.2).
    - `DavPropertyPatchAction::{Set, Remove}` replaces `DavPropertyPatchRequest::set` (now
      `action`).
    - `DavReturnPreference::{Minimal, Representation}` replaces `DavPreferencePlan::return_minimal`
      and `return_representation` with `return_preference: Option<DavReturnPreference>`. RFC 7240
      §4.2 makes the two values exclude each other, so a request with both gets neither.
    - The bools that remain state facts, such as `resource_existed`, or a planner's conclusion,
      such as `DavProppatchAtomicPlan::apply`.
  - `lockdiscovery` writes the depth `infinity` in lowercase (RFC 4918 §14.4).
  - **A destination inside the source is 403 by identity too.** `plan_copy_move_request` compares
    text, so `MOVE /a/` to `/A/x/` passes it on a backend that ignores case. The contract of
    `DavMutationPort` now requires the backend to refuse it.

  | Product code | Change |
  |---|---|
  | `impl DavFileSystem`: `create_dir` | Return `DavWriteError`: `blocking.refusal(&lock_root).into()` for a lock; other failures are `DavBackendError::from(fs_error).into()`. The MKCOL handler answers `AlreadyExists` with 405, `NotFound` with 409 and the rest with `write_error_response` |
  | `open_write`, `finish`, `version_control` and their handlers | The same error; `write_error_response(prefix, &error)` instead of `backend_error_response(&error)`. `write_bytes` and `abort` keep `DavBackendError` |
  | `DavLockEnforcementError::Conflict { path, token_submitted }` | `DavWriteError::Locked(refusal)`; `refusal.lock_root()`, and `NotUsable` for `token_submitted: true` |
  | `blocking.index`, `blocking.token_submitted` | `blocking.index()`, `blocking.refusal(&lock_root)` |
  | `DavMutationStepError::locked(path, lock_root, token_submitted)` | `locked(path, blocking.refusal(&lock_root))` |
  | `actix::lock_enforcement_error_response(error, prefix)` | `actix::into_response(write_error_response(prefix, &error))` |
  | `DavLockSystem::lock` that creates a resource | Return `ParentLocked(blocking.refusal(&lock_root))` for a lock on the parent; the LOCK handler answers `write_error_response(prefix, &refusal.into())` |
  | `shared: bool`, `deep: bool` on locks; `deep` arguments | `scope: DavLockScope::{Exclusive, Shared}`, `depth: DavTreeDepth::{Zero, Infinity}`; `conflicting_locks(path, depth)`, `enforce_unlocked(locks, path, depth, ..)`, `blocking_lock(target, depth, ..)` |
  | `DavWriteOptions { truncate, create, create_new, .. }`; `plan.create`, `plan.create_new` | `open_write(path, mode, options)` with the `mode` of `DavPutWritePlan::Replace { mode }`. In `open_write`: `CreateOnly` and the target exists, or `ReplaceOnly` and it is missing, is `DavWriteError::PreconditionFailed`, and so is an entity tag that changed since the plan |
  | `plan_download_response*(headers, head_only, ..)` | `plan_download_response*(headers, DavDownloadMethod::Get` or `Head`, ..)` |
  | `recurse_collections: plan.recursive_collection`, `plan.destination_deep` | `depth: plan.depth`; `enforce_unlocked(locks, &destination, DavTreeDepth::Zero, ..)`, and the same for the source of a MOVE |
  | `patch.set` from `parse_proppatch_request` | `patch.action == DavPropertyPatchAction::Set` |
  | `plan.return_minimal`, `plan.return_representation` | `plan.return_preference == Some(DavReturnPreference::Minimal)` or `Representation` |
  | `overwrite: true` / `false`, `if overwrite`, `!overwrite` | `DavOverwrite::Allowed` / `Forbidden`, `== DavOverwrite::Allowed`, `== DavOverwrite::Forbidden`; `request_head.overwrite` is a plain `DavOverwrite` |
  | `DavMutationPort::transfer_tree` | Return 403 if the destination's parent resolves to the source collection or anything below it, before any `Declined`. `PrepareCollection` of a MOVE checks the same, but not that of a COPY, which may have `Depth: 0` |

- **`ForgeReady` takes the process's `Clock` where it is made; no `SystemClock` default
  (breaking, #445, the last part of #443)** — `schema::verify(db, tables, clock)`,
  `SchemaPreflight::new(db, clock)`, `run_product_migrations::<M>(db, forge, options, clock)` and
  `test_support::run_product_migrations_until::<M>(db, forge, options, stop, clock)` take the
  `aster_forge_db::clock::Clock` every store built from the returned `ForgeReady` reads.
  `ForgeReady::with_clock` and the internal `SystemClock` default are removed: a `ForgeReady`
  without the process's clock cannot exist, so a product that forgot `with_clock` no longer
  compiles and runs with a second time source (its tests' `ManualClock` drove the product but not
  the Forge stores).
  - **Migration (products):** build the clock once at startup over the process's one time
    source (`let time_source: Arc<dyn TimeSource> = Arc::new(SystemClock); let clock =
    Clock::new(time_source.clone());`), pass `clock.clone()` as the new last argument of
    `run_product_migrations` / `SchemaPreflight::new` / `verify`, and delete the
    `.with_clock(clock)` after it. AsterDrive's `ForgeStores::connect` (which built its own
    `Clock::new(Arc::new(SystemClock))`, `src/db/forge_stores.rs:46`) takes the clock from its
    caller instead, so its tests can pass a `ManualClock`. Test helpers that set a clock with
    `with_clock` after migrating pass it to the migration instead.
  - The Actix service template's `{crate}_migration::run(db, clock)` and `prepare_state(config,
    clock)` take the clock; its entrypoint builds the one `Clock`.
- **One way to validate a configuration: `ValidateConfig` derives `validate()` (breaking,
  #102)** — `#[derive(aster_forge_config::ValidateConfig)]` now implements
  `ValidatableConfig::validate` itself: every field's `validate()` in declaration order, then
  the struct's cross-section rules, the function named by
  `#[validate_config(cross_section = path::to::rules)]` (`fn(&Self) -> Result<()>`); without the
  attribute there are none. Nested derived structs recurse. The `ConfigSections` trait and its
  `validate_sections()` are removed: calling the root's `validate()` alone used to skip every
  section's rules without a compile error (AsterDrive's CLI overrides `database.url` after
  loading, then validated the root only). `load_config` calls `config.validate()`; any value
  that was not loaded (changed after loading, built in memory, injected by a test) is validated
  the same way. A hand-written `impl ValidatableConfig` next to the derive no longer compiles
  (E0119). Leaf sections keep their hand-written implementations. Same work as before: the same
  calls in the same order, no new allocation or clone, at startup and config reload only.
  - **Migration (products):** move the body of the root's `impl ValidatableConfig` into a
    function (`fn cross_section(&self) -> aster_forge_config::Result<()>`), name it in
    `#[validate_config(cross_section = Config::cross_section)]`, and delete the impl (an empty
    body: delete it and add no attribute). Drop any call of a section's `validate()` from that
    body, since the derive already ran it. Replace `validate_sections()` and the
    `validate_sections()` then `validate()` pairs (AsterDrive `prepare_common`, AsterYggdrasil
    `prepare_common_state`, AsterDrive's CLI after its `database.url` override) with
    `config.validate()?`.
- **`aster_forge_mail`: the SMTP port is a typed setting (breaking, #505)** — `SmtpPort`
  (`aster_forge_utils::setting::Bounded<SmtpPortBounds>`, 1 to 65535) replaces the `u16` of
  `MailRuntimeSettings::smtp_port` and of `DEFAULT_MAIL_SMTP_PORT`; read it as a number with
  `get::<u16>()`. `parse_smtp_port` and `normalize_smtp_port_config_value` are removed with
  `MailConfigField::SmtpPort` and `MailConfigProblem::NotAPort`: the port was read leniently,
  each product deciding what a value that does not parse meant.
  - **Migration (products):** declare the port as an `aster_forge_config::ConfigKey<SmtpPort>`
    with `DEFAULT_MAIL_SMTP_PORT` as its default (#512), read it with `KEY.read(values)?` in the
    mail settings' `DerivedConfig`, and register `KEY.definition()`; build
    `MailRuntimeSettings { smtp_port, .. }` with the `SmtpPort` itself. A stored port that does
    not parse now refuses startup, naming the key, instead of falling back. A dependency
    validator that builds the settings from a `&dyn ConfigValueLookup` (AsterDrive's
    `validate_email_code_mail_settings`) maps the read error into its result with
    `.map_err(|error| ConfigCoreError::rejected_value(error.key(), error))`. Delete the product's
    own port wrapper and its normalizer (AsterYggdrasil's `config/mail.rs` and
    `definitions.rs`). A saved port that does not parse is refused with
    `ConfigCoreError::InvalidTypedValue` (#512), which products map to their validation error.
- **Typed runtime settings: refused at startup, last good value kept while running (breaking,
  #478)** — every runtime setting is read into a type, and a stored value that does not parse is
  never replaced by a default.
  - `aster_forge_utils::setting` (new) holds the types: `Bounded<B>` (a whole number in the range
    a marker type gives with `impl Bounds { MIN, MAX, NAME }`, plus `DurationBounds` or
    `CountBounds`; constants built with `secs::<N>()` or `new::<N>()` do not compile out of range;
    `get::<T>()` reads it as any integer type that holds the whole range, a narrower one does not
    compile: a constant checked when the code is built, in every profile, but not by `cargo check`
    or clippy; `get::<usize>()` of a range above `u32::MAX` builds on 64-bit targets only), the ranges `Positive` and `NonNegative`, `FiniteF32`, and `Switch` (`true`/`1`/`yes`/
    `on`, `false`/`0`/`no`/`off`, stored as `true` or `false`). A refusal is one `SettingError`:
    `Display` names the setting and the rule, never the input; `setting()` is the name and
    `is_for::<S>()` tells which setting refused, by type (`S` is the setting type itself, such as
    `TokenLifetime` or `Switch`, bounded by the sealed `Setting` trait). `aster_forge_auth`'s settings are this
    type with auth's markers: `AuthSetting`, auth's `SettingError`, `SettingProblem`,
    `BoundedSetting`, `DurationSetting` and `CountSetting` are removed, and `as_secs()` returns
    `u64` (was `u32`). The constant constructor's parameter is `u64` too:
    `secs::<N>()` takes `const N: u64` (auth's was `const N: u32`), so a literal still compiles
    and a `const` of type `u32` passed as `N` needs `as u64` or a `u64` const.
    `aster_forge_utils::bool_like::parse_bool_like` is removed: use `Switch`.
  - A setting is read and checked through its `aster_forge_config::ConfigKey<T>` (#512): the
    default when nothing is stored, a `ConfigReadError` (`Display` names the key; the type's
    parse error is the source) when it does not parse. Reading logs nothing.
  - `DerivedConfig`'s build returns `Result<D, ConfigReadError>`, and its only constructor is
    `DerivedConfig::new(&Loaded, build)`: `SyncRuntimeConfig::load_at_startup(rows)` returns
    `Loaded`, the proof that the startup rows are loaded (it cannot be made outside the crate), so
    every derived value is first built from them and a value that does not parse refuses startup;
    there is no separate check to forget. Later loads `replace` the cache
    (`Loaded::into_config`) and need no proof. `get()` keeps the last good value on a refused
    build, with one WARN per refused stored value (the key, never the value; the escaped chain at
    DEBUG), one INFO per other change while the refused value keeps the last good one in use, and one INFO
    `runtime config accepted again` when a build succeeds again. A registry definition of type
    boolean now trims its value before parsing it and stores it trimmed, so the strict reader
    takes what the write path accepted. A boolean row that already holds surrounding whitespace
    (only a raw edit of the table can do that) is refused at the next start by a strict `bool`
    reader.
  - Removed, with no replacement under the old names: `read_bool`, `read_positive_u64`,
    `read_positive_u32`, `read_positive_i32`, `read_positive_usize`, `read_non_negative_u64`,
    `read_bounded_u64`, `read_bounded_u8`, `read_finite_f32` (they used the default for an invalid
    value, also at startup); `parse_bool_like_value`, `parse_strict_bool_value`, the seven numeric
    `parse_*` functions and the eight `normalize_*_config_value` functions for booleans and
    numbers; `ConfigValueLookup::first_refusal`; the snapshots' and `SyncRuntimeConfig`'s
    `get_bool`, `get_i64`, `get_u64`, `get_string_or`, `get_bool_or`, `get_i64_or` and
    `get_u64_or`; `ConfigValueProblem::{NotPositiveInteger, NotNonNegativeInteger, OutOfRange}`.
    Replacements: `get_bool`/`get_bool_or` → a `ConfigKey<Switch>` (or `bool`), `get_u64`/
    `get_u64_or`/`get_i64`/`get_i64_or` → a `ConfigKey<Bounded<…>>` read as `get::<u64>()` or
    `get::<i64>()`, `get_string_or` → a `ConfigKey<String>`, each read in a `DerivedConfig`; the
    three `ConfigValueProblem` variants → `SettingProblem::{OutOfRange, NotANumber}` as the source
    of `ConfigCoreError::InvalidTypedValue`.
  - **Migration (products):** declare a range marker per bounded setting (or use `Positive`,
    `NonNegative`, `Switch`, `FiniteF32`, `bool`, `String`), declare each setting as a
    `ConfigKey<T>` (#512) and read it with `KEY.read(values)?` inside `DerivedConfig` build
    functions, and build the runtime configuration from the startup load
    (`SyncRuntimeConfig::load_at_startup` then `DerivedConfig::new(&loaded, …)?` for each value,
    instead of creating it empty and loading later). A per-request reader of the raw value becomes a field of a `DerivedConfig`.
- **`aster_forge_auth`: bounded settings are checked types, and lifetimes come with each issuance
  (breaking, #475)** — every duration and count the crate takes from product configuration is a
  `aster_forge_utils::setting::Bounded<B>` with its range in its type (#478: the same type as a
  product's bounded settings). A constant out of range does not compile
  (`TokenLifetime::secs::<900>()`, `PasswordHashConcurrency::new::<2>()`); a configured value is
  refused where it is parsed (`TryFrom<u64>`, `FromStr`, deserialization) with one `SettingError`
  that names the setting and its range, never the input. `as_secs()` is `u64`; `get::<T>()` reads
  a value as any integer type its range fits.
  - `JwtDomain::new(issuer, audience)` replaces `JwtPolicy`: the algorithm and size budget stay on
    it, the lifetimes and the leeway do not. `JwtVerifier::new(key, domain, leeway, clock)` takes a
    `JwtLeeway`; `JwtSigner::issue`, `RefreshTokenService::refresh` and
    `refresh_with_cancellation` take `TokenLifetimes { access, refresh }`. A verifier no longer
    needs placeholder lifetimes, and one signer serves live configuration.
  - New ranges: `TokenLifetime` 1 second to 365 days (any lifetime up to `i64::MAX` used to pass
    the policy check, and the sum with the clock could then overflow and fail every issuance),
    `JwtLeeway` 0 to 300 seconds, `TokenBytes` 1 to 64 KiB, `ReuseWindow` 1 to 300 seconds,
    `RefreshConcurrency` 1 to 65536, `PasswordHashConcurrency` 1 to 64, `InputBytes` 1 byte to
    64 KiB. Unchanged ranges: `BackoffThreshold`, `BackoffSeconds`, `verification::TokenTtl` (30
    days), `CooldownPeriod` (1 day), `CodeDigits`, `CodeAttempts` and `mfa::RecoveryCodeCount`.
  - Taking these types: `RefreshPolicy::SameClientWithin { window }` (was `seconds`),
    `RefreshCoordinator::new`, `PasswordHashRuntime::new` and `with_policy`,
    `CredentialLimits::new` and `CodePolicy::new` (none of these constructors fails any more),
    `LoginBackoffPolicy::new` (still checks the cap against the initial delay),
    `Lifetime::new(TokenTtl)` (was `Lifetime::from_secs`) and
    `MfaStore::replace_recovery_codes_in`. The getters and `DEFAULT_*` constants return them too.
  - Removed: `CooldownPeriod::from_secs`, `MAX_COOLDOWN_SECS`, `MAX_LIFETIME_SECS`,
    `MIN_CODE_DIGITS`, `MAX_CODE_DIGITS`, `MAX_CODE_ATTEMPTS`, `MAX_RECOVERY_CODES`,
    `MAX_LOGIN_BACKOFF_SECONDS`, `MAX_LOGIN_BACKOFF_THRESHOLD` (each range is the marker type's
    `Bounds::MIN` and `MAX`, for example `TokenTtlBounds::MAX`),
    `PasswordWorkError::InvalidConcurrency`, and the error fields `CooldownField::Period`,
    `VerificationField::{Lifetime, CodeDigits, CodeAttempts}` and `MfaField::RecoveryCodeCount`.
  - **Migration (products):** give static configuration fields these types. For runtime settings,
    declare them as `aster_forge_config::ConfigKey`s and read them in a `DerivedConfig` (#478,
    #512): a stored value that does not parse is refused at startup with an
    error that names the key, and a running instance keeps the last good value. Tokens, stored
    rows and the JWT wire format are unchanged.
- **Auth writes and commit effects in one transaction (breaking, #477, #476)** —
  `with_transaction`, `with_effects` and their retry forms take a `TransactionSource`, which decides what the callback receives. A connection gives
  `&DatabaseTransaction`, as before; `aster_forge_auth::AuthConnection` gives the lock-order
  witness `AuthTxn`, opened only from the `Fresh` transaction a boundary began on a connection.
  - `with_auth_transaction(&db, ..)` is removed: use
    `with_transaction(&AuthConnection::new(&db), ..)`, or `with_effects` when the operation has
    commit effects.
  - `with_transaction_retry` and `with_effects_retry` take the same kind of callback (#483): a
    closure that receives an `Attempt { txn, effects, .. }` and returns a boxed `Send` future. Both
    are `Send` whatever the callback borrows, so they run in `tokio::spawn` and axum handlers.
    Migration: `|txn| Box::pin(async move { .. })` becomes
    `|Attempt { txn, .. }| Box::pin(async move { .. })`, and `async |txn, effects| { .. }` becomes
    `|Attempt { txn, effects, .. }| Box::pin(async move { .. })`. State can be borrowed instead of
    cloned for every attempt: bind a reference first (`let store = &store;`).
    `with_transaction_retry` runs only on a connection, as `with_effects_retry` already did: a
    nested retry no longer compiles.
  - Beginning a transaction on a connection is cancellation-safe. `transaction::BeginTransaction` is what a
    transaction begins on (`DatabaseConnection`, `DatabaseTransaction`, `DatabaseExecutor`).
  - `CooldownStore::delete_account_in` is new, and `VerificationTokenStore::delete_account_in`
    replaces `revoke_subject_in`. An account's deletion calls `delete_account_in` of every auth
    store in the deleting transaction: a later account with the same id would inherit what is
    left.
  - The primary key of `aster_forge_auth_verification_cooldowns` is now
    `(subject_digest, purpose)`. The entry was in no published version and is edited in place:
    recreate a development database that already ran it.
  - **Migration (products):** `async |txn|` call sites stay as they are. A function generic over
    the connection that calls `with_transaction` or `transaction::begin` inside asks for
    `BeginTransaction` instead of `TransactionTrait`. Move the revocation of a deleted account's
    links into the deleting transaction.
- **`PasswordHashRuntime::hash_password` returns a `PasswordHash` (breaking, #230)** — only the
  hasher makes one, so an API that takes it can't be given a password or arbitrary text. `Debug`
  hides it. `SessionVersion` is available without the `jwt` feature, at the same path and with the
  same behavior and JWT format.
  - **Migration (products):** add `.into_string()` where the hash is stored and `.as_str()` where
    it is compared or verified.
- **One time source per process: no constructor builds its own `SystemClock` (breaking,
  #443)** — the types that read an `aster_forge_utils::time::TimeSource` directly (#426's
  exemptions) take the process's one source in their one constructor, the same
  `Arc<dyn TimeSource>` its `aster_forge_db::clock::Clock::new` wraps, so a test's `ManualClock`
  drives them with everything else. `Clock` still has no accessor for its source: the product
  builds the source once at startup and hands it to both.
  - `aster_forge_auth::LoginBackoff::new(cache, namespace, policy, clock)` replaces the
    system-clock `new(cache, namespace, policy)` and `with_clock(..)`; `disabled()` holds no
    clock.
  - `JwtSigner::with_system_clock` and `JwtVerifier::with_system_clock` are removed; use
    `JwtSigner::new(key, policy, clock, Arc::new(RandomIdSource))` and
    `JwtVerifier::new(key, policy, clock)`.
  - `aster_forge_cache::GcraLimiter::new(cache, eviction, clock)` replaces
    `new(cache, eviction)` plus `with_clock(clock)`.
  - **Migration (products):** at startup, `let time_source: Arc<dyn TimeSource> =
    Arc::new(SystemClock);`, then `Clock::new(time_source.clone())`, and pass `time_source.clone()`
    to `LoginBackoff::new`, `GcraLimiter::new`, `JwtSigner::new` and `JwtVerifier::new`. Tests
    build the source from their `ManualClock` (`Arc::new(manual.clone())`) the same way.
  - `ForgeReady` takes the `Clock` the same way (#445, the entry above). The OTLP exporter's
    last-success timestamp keeps reading `SystemClock` directly (exemption 4 of #404, an operator
    diagnostic).

- **Breaking: the buffered writer and the audit writer ride out every write failure (#457)** — one
  failed batch used to block `ManagedBatchWriter` (and `AuditWriter` over it) until the product
  called `retry_failed()`, which neither product did, so a short database failure ended audit
  persistence until the next restart. Now a failed write holds its records in memory and is
  repeated (250 ms, doubling to at most 5 s, with jitter) until it succeeds.
  - **Deployment: one more database connection per process.** On `PostgreSQL` and `MySQL`
    `AuditWriter` uses a connection of its own in addition to `pool_size`, opened by the first
    write. Count it in the server's connection limit. A write the server leaves unanswered keeps
    that connection, and the next one waits for it; after five minutes the writer reconnects.
  - **Shutdown:** a drain repeats a failed write every 250 ms until its deadline, so a stop during
    a database outage takes the whole drain timeout.
  - **Schema:** `m20261204_000001_audit_logs` gains the nullable column `truncated`. The entry was
    never released; recreate a development database that already ran it.
  - `AuditWriter::new(store, &db_handles)` and `with_config(store, &db_handles, ..)` take the
    product's `DbHandles`. `retry_failed()` is removed; delete the call.
  - `AuditWriter::snapshot()` returns `AuditWriterSnapshot`: read `.writer.persisted` instead of
    `.persisted`. It adds `refused_invalid`, `refused_clock`, `truncated` and `key_conflicts`.
    `BufferedWriterSnapshot` adds `oldest_pending_age` (the value to alert on), `retries`,
    `refused`, the retries, hold times and possibly committed records of each lane.
  - `WriteFailureClass` is `NotCommitted` or `UnknownCommit`; `Retryable` and `Permanent` are gone.
    `WriteFailure` adds `reason` and `native_code`, `WriteFailureCause` adds `TimedOut`, and
    `RecordError::Invalid`, which nothing returned, is removed.
  - `ManagedBatchWriter::new` takes a `SinkReplay`. `Idempotent` repeats an unknown commit too, and
    gives an attempt up after a minute; `NotIdempotent` never repeats one and blocks that lane.
  - Client-controlled text no longer refuses a record, in the writer and in the atomic creates:
    entity name, IP and user agent are cut to 255, 128 and 512 characters, `details` over 65,535
    bytes become `{"truncated":true,"original_bytes":n}`, and a NUL becomes U+FFFD.
    `AuditLogEntry::truncated` (and `AuditLogColumn::Truncated` in CSV exports) names the changed
    fields. `AuditLogField` keeps `UserId`, `Action` and `EntityType`, and `TooLong` counts
    `max_characters`. Code that reads `details` must accept the marker object.
  - A key that belongs to a different entry no longer fails the writer or `create_many`: the entry
    is stored under a key derived from its key and content, and counted
    (`AuditLogBatchOutcome::key_conflicts`). Never build keys from values a client chooses.
  - `flush(deadline)` waits for a retry while its deadline allows and then returns `Deadline`; it
    returns `Write` only for a failure that is not retried.
- **Startup refuses a database that cannot store Forge's rows (breaking, #457)** — the schema check
  returns `SchemaCheckError::NotUtf8` for a `MySQL` column or session (a `charset` in the URL) that
  is not `utf8mb4`, or a `PostgreSQL` database that is not `UTF8`, naming it, in the same one
  query. For a column the error prints the statement that converts it; don't convert the whole
  table, which would make its byte-exact keys case-insensitive. `AuditLogStore::connect` refuses a
  `MySQL` `max_allowed_packet` below about 72 KB (`ForgeStore::MIN_ALLOWED_PACKET`,
  `StoreNotReady::packet_too_small`). An exhaustive `match` on `SchemaCheckError` adds the arm.
- **`DatabaseErrorKind::ReadOnly` and `DbHandles::open_dedicated` (#457)** — a server that refuses
  writes (`25006`, `1290`, `1836`, `SQLITE_READONLY`) has a kind of its own. `DbError::is_retryable`
  does not retry it (the audit writer holds its batch, as for any failure); an exhaustive `match` adds the arm. `open_dedicated` opens one more connection the way the writer
  was opened, for work that may get stuck in the middle of a statement.

- **`check_fence_in` returns its lock witness (breaking, #441)** —
  `aster_forge_runtime::RuntimeLeaseDbStore::check_fence_in(txn, &fence)` returns
  `Result<aster_forge_db::lock::Locked<'t, RuntimeLeaseFence>, RuntimeLeaseFenceError>` instead of
  `Result<(), _>`: on success, the checked fence as the witness of the lock it took, borrowed from
  `txn`. A fenced writer reads its clock with it after the wait for the lease row
  (`clock.now(&fenced)`, #404), which it could not before (the lock was taken and its `Locked`
  row dropped). The witness covers the reading on every backend: the row lock on PostgreSQL and
  MySQL, the writer lock since BEGIN on SQLite. It is the one proof that the fence holds; there
  is no second method.
  - **Migration (products):** bind the result, `let fenced = lease_store.check_fence_in(txn,
    &fence).await?;` (`Locked` is `#[must_use]`; a check that dates nothing binds `_fenced`),
    and replace a `now_unlocked(WaitBound::RowLocksOf(..))` read after the check with
    `clock.now(&fenced)` (AsterDrive's tunnel `persist_owner`, its FIXME). A closure that only
    checks returns `.map(|_fenced| ())`: the witness cannot leave the transaction.
  - Swept with it: the other lock entry points Forge hands to products already return their
    witness (`SystemConfigStore::lock_key_in`, #404). The store methods that lock rows to write
    them (config `upsert_in` / `delete_custom_in` / `rewrite_value_in`, and the auth, audit, mail
    and external_auth `_in` writes) read their own clock after their locks and are not lock
    entry points; a product reads its time after its own lock (the account row in an
    `AuthTxn`).

- **`aster_forge_external_auth`: OIDC token exchanges keep the HTTP status, and
  `ProviderFailure::class()` says who has to act (breaking, #462)** — the `oauth2` crate drops the
  status of a failed token reply, so an OIDC or Microsoft provider's outage could reach the user as
  refused credentials. Every driver now reads replies with the same code:
  - A token reply with a status other than 2xx is `ProviderProblem::Status { status, error_code }`
    for OIDC, Google and Microsoft too (was `Refused` or `InvalidResponse`), and its `reply()` has
    the `WWW-Authenticate` text. An error document sent with a 2xx status (GitHub's
    `bad_verification_code`) is `Refused` (was `InvalidResponse`).
  - New `ProviderFailureClass`: `Unavailable` (the request did not complete, `server_error`,
    `temporarily_unavailable`, or HTTP 408, 429 or 5xx without a known code that says otherwise),
    `Refused` (the provider refused the grant, whatever the status, or the returned identity
    failed a check) and `Invalid` (the provider's reply or the configuration is wrong; every other
    discovery failure).
  - `OAuth2ErrorCode` holds the RFC 6749 and RFC 6750 codes and `Other` only: new
    `InsufficientScope` (`Invalid`) and `InvalidToken` (`Refused`), and `parse` reads no
    provider's own code. An RFC 6750 code in the `WWW-Authenticate` challenge
    (`invalid_request`, `invalid_token`, `insufficient_scope`) decides before the body's.
  - Each built-in driver reads its provider's own codes itself, once, where the failure is built;
    a failure is never rewritten afterwards. A provider saying in its own code that the client's
    configuration is wrong is the new `ProviderProblem::Misconfigured { status, code }`
    (`Invalid`); `code` comes from the fixed set the driver matched, so `Display` shows it and the
    DEBUG step event logs it as `provider_code`. GitHub: `incorrect_client_credentials` and
    `redirect_uri_mismatch`. Microsoft: `invalid_resource`. Google:
    `invalid_request` when the provider has no client secret. The generic `OAuth2` and OIDC
    drivers read RFC codes only, so GitHub Enterprise on the generic `OAuth2` driver reports
    `incorrect_client_credentials` as a refusal.
  - New `ProviderProblem::RateLimited { status }` (`Unavailable`): GitHub's 403 with
    `x-ratelimit-remaining: 0` or `retry-after`, at the token, `/user` and `/user/emails` steps
    (was `Invalid`).
  - Products map `ProviderFailure::class()`, never `ProviderProblem`, whose new variants are the
    breaking part of this change.
  - QQ: numeric error codes, which QQ sends, are read (the reply was `InvalidResponse`) and
    classified by QQ Connect's table of return codes, every code of which the driver lists. A code
    the table does not tie to the user's grant or to an outage, and an unlisted one, is
    `Misconfigured` (with the code when listed). A non-zero code is an error even when the reply
    also has a token or an openid.
  - The `OAuth2`, GitHub and QQ drivers read at most 1 MiB of a reply, as the OIDC driver does. A
    body that is cut short is `Request`, and `raw()` of a failed request no longer has the URL.
  - `aster_forge_crypto` is a dependency only with `oauth2` or `store`, and
    `aster_forge_validation` only with `oauth2` or `oidc`.
  - **Migration (products): take the Forge bump and this migration in one change.** Read
    `failure.class()` only, never `failure.problem()`.
    - AsterYggdrasil (`feat/forge-beta1-foundation`, `provider_failure_error` in `src/errors.rs`)
      matches `ProviderProblem` exhaustively and stops compiling: delete the function and match
      on `failure.class()`. Its status codes would otherwise change (an OIDC 429 with an HTML
      body becomes 401, a 5xx with `invalid_grant` becomes 503).
    - AsterDrive (`feat/forge-beta1-foundation`, `src/errors.rs`) reads only
      `failure.step().is_discovery()` and keeps compiling, so its statuses would change silently;
      replace it with a match on `failure.class()` (and delete `refuses_request` in
      `src/errors/forge.rs` on `feat/forge-beta1-errors`).
    - In a sign-in, `Unavailable` and `Invalid` are both 503 and only `Refused` is 401. Give
      `Invalid` its own error code, `external_auth.provider_invalid`, with its own text and log
      level: retrying does not fix a wrong client secret, an administrator has to act.
    - When an administrator tests a provider, `Invalid` is a validation error (400) and
      `Unavailable` is 503. Both products use one `From` for sign-in and test, so one of the two
      maps `Invalid` itself.

- **Hashing and MAC only through `aster_forge_crypto` (breaking for `aster_forge_crypto` only,
  RFC 0001 amendment, #440)** — `new_sha256()`, `sha256_digest_to_hex()` and `hmac_sha256_hex()`
  are removed, with no alias: `new_sha256()` returned `sha2::Sha256`, so a caller needed a hash
  crate's traits of its own, and the other two duplicated `Sha256Hasher::finalize_hex` and
  `HmacSha256Key::mac_hex`. `HmacAlgorithm` gains the `Sha1` variant, so an exhaustive `match`
  on it needs an arm.
  - **Migration (products):** AsterDrive's adoption branch calls all three (offline download,
    storage migration, file content, chunked upload, workspace ingest, the WebDAV backend and its
    auth cache); AsterYggdrasil calls none. `new_sha256()` becomes `Sha256Hasher::new()` (a
    stored `sha2::Sha256`, such as Drive's `HashDigestHandle`, becomes a `Sha256Hasher`);
    `sha256_digest_to_hex(&h.finalize())` becomes `bytes_to_hex(&h.finalize())`, or
    `h.finalize_hex()`; `hmac_sha256_hex(key, data)?` becomes
    `HmacSha256Key::new(key).ok_or(..)?.mac_hex(&[data])` for a 32- to 64-byte key (`None`
    otherwise; Drive's WebDAV cache key is a 64-byte SHA-512 digest), or
    `bytes_to_hex(hmac_sign(HmacAlgorithm::Sha256, key, data)?.as_bytes())` for another length.
    The outputs are byte-identical, so cached and stored values stay valid.
  - **Internal (no public API change outside crypto):** `aster_forge_audit` and
    `aster_forge_mail` compute their request digests and mail's `Message-ID` with
    `Sha256Hasher` (mail's hand-written hex table is gone); `aster_forge_auth`'s `CodeHashKey`
    and `CooldownKey` wrap an `HmacSha256Key` (same labels, same `Debug`, same
    `MIN_CODE_HASH_KEY_BYTES`/`MAX_CODE_HASH_KEY_BYTES`), link and recovery-code hashes use
    `sha256_hex` and `Sha256Hasher`, and TOTP uses `hmac_sign(HmacAlgorithm::Sha1, ..)`;
    `aster_forge_external_auth`'s PKCE challenge uses `Sha256Hasher`. audit, mail, auth and
    external_auth no longer depend on `sha2`, `sha1` or `hmac`; audit (feature `store`) and mail
    now depend on `aster_forge_crypto` with `sha256`.
  - **Stored forms unchanged:** request digests, code, cooldown, link and recovery-code hashes,
    TOTP codes, `Message-ID` and PKCE challenges are byte for byte the same, each pinned by a
    test against a value computed outside Rust. No data migration.
  - **Enforced:** `scripts/ci/check-crate-layers.py` refuses a dependency (of any kind,
    dev-dependencies included) on a hash, MAC, key-derivation, password-hashing or
    constant-time crate (`sha2`, `sha1`, `hmac`, `hkdf`, `subtle`, `digest`, `md-5`, ...) in any
    crate other than `aster_forge_crypto`. The one documented exception is
    `aster_forge_utils → md-5`, Gravatar's MD5 URL identifier.

- **Breaking: config sync finds changes whose reload notification was lost, through one
  subscription entry point (#455)** — it reconciled only after a (re)subscription, so a committed
  change whose notification was never published (the publisher died, or every publish failed)
  stayed unapplied on the other instances until the next change or reconnect.
  - **One entry point:** `ConfigSyncRuntime::reload_subscription(check, reconcile, reload)` returns
    a `ConfigReloadSubscription`; `.reload_observer(&o)` and `.connection_observer(&o)` are
    optional, and `.run(shutdown)` runs it. The check and the reconcile are required, so no
    subscription keeps stale configuration until a restart. Removed, with no alias:
    `ConfigSyncRuntime::run_reload_subscription`, `.._with_observer`, `.._with_reconcile` and
    `.._with_reconcile_and_observers`, and the free functions `run_config_reload_worker`,
    `.._with_observer`, `run_config_reload_supervisor` and `.._with_observers`. The two worker
    forms ran without a reconcile and without the check, and retried merged key hints instead;
    that merging is gone with them.
  - `check` is a `ConfigCheck { store, cache }`: the writer-connected `SystemConfigStore`, which
    now implements `AsyncConfigStore`, and the `SyncRuntimeConfig` the callbacks load into.
  - The two are compared after waits of at most `CONFIG_CHECK_INTERVAL` (180 s, jittered to
    80-100%), with one query for all rows. A lost change is applied within that time plus the read
    and the reload. Keys that differ go to the `reload` callback with the source
    `Other("periodic_check")`. An unchanged table or a failed read calls nothing; after a failed
    read only the check is retried, with backoff. A disabled runtime never reads.
  - **Migration (products):** AsterDrive and AsterYggdrasil call the one removed form they use the
    same way:

    ```rust
    // before
    runtime
        .run_reload_subscription_with_reconcile_and_observers(
            shutdown, reconcile, reload, Some(&reload_observer), Some(&connection_observer),
        )
        .await
    // after
    runtime
        .reload_subscription(ConfigCheck { store: &system_config_store, cache: &values }, reconcile, reload)
        .reload_observer(&reload_observer)
        .connection_observer(&connection_observer)
        .run(shutdown)
        .await
    ```

    Invalidate derived state by what `SyncRuntimeConfig::replace` returns, not by
    `message.keys`. A notification for one key that reloads the whole table also applies another
    key's lost change, and the check then finds nothing left to report. Every storage-topology
    notification in AsterDrive does this.
  - `ConfigReloadObservation::source` can be `periodic_check`.

- **`TokenHash` moves to `aster_forge_crypto` (breaking, #437)** — the stored-secret hash from
  #427 is a general type, not an external-auth one: `aster_forge_crypto::TokenHash` (feature
  `sha256`), built with the public `TokenHash::of(secret: &str)`. Same stored form (SHA-256,
  64 lowercase hex characters), so no data migration, and the same comparison contract
  (constant-time, the hash on the left, no constructor from a hash string).
  `aster_forge_external_auth::normalize::{TokenHash, state_hash, token_hash}` are removed with
  no re-export; external_auth calls `TokenHash::of` itself.
  - **Migration (products):** replace `normalize::state_hash(x)` and `normalize::token_hash(x)`
    with `aster_forge_crypto::TokenHash::of(x)` and the type path with
    `aster_forge_crypto::TokenHash` (enable `aster_forge_crypto`'s `sha256` feature). A product
    that used `aster_forge_external_auth` only for this type (AsterDrive's MFA login-flow proofs
    and storage OAuth state) drops that dependency.
  - `aster_forge_auth`'s verification and MFA stores keep their own hashes: a link token's
    stored form is the SHA-256 of its 32 decoded bytes (not of its text), codes use a keyed HMAC
    (short secrets need a key), and recovery codes hash a prefixed normalized code and are looked
    up by the database. `TokenHash::of` would change each stored form.

- **External-auth secret hashes are a `TokenHash` (breaking, #427)** —
  `aster_forge_external_auth::normalize::{state_hash, token_hash}` return
  `normalize::TokenHash` instead of `String`: the SHA-256 lowercase hex, compared in constant time
  (`aster_forge_crypto::constant_time_eq`) with another `TokenHash` or with a stored column
  (`PartialEq<str>`, `PartialEq<&str>`, the hash on the left). `as_str()` and
  `From<TokenHash> for String` give the persisted form. Only the two hash functions make one;
  there is no constructor from a string, so a stored value is compared as `&str` and never
  becomes a `TokenHash`.
  - **Migration (products):** write `Set(TokenHash::of(&token).into())`, query with
    `TokenHash::of(&token).as_str()`, and compare a stored hash as `TokenHash::of(&proof) ==
    stored` (`stored: &str`) instead of `stored == token_hash(&proof)` (the constructor and the
    type's path are #437's). AsterDrive's
    `ensure_recovery_browser` and AsterYggdrasil's `proof_matches` are such comparisons.

- **The runtime CORS resolver returns `Arc<RuntimeCorsPolicy>` (breaking, #449)** — on Actix and
  Axum. It still runs once per request that carries an `Origin` header outside the exempt paths.
  - **Migration (products):** put the `SyncRuntimeConfig` in an `Arc`, keep the policy in a
    `DerivedConfig<RuntimeCorsPolicy>` built by the existing parse function (a plain function of
    the `&SyncConfigSnapshot` that captures nothing), and return `cors.get()` from the resolver. Drop the raw `value` field
    from that function's warnings.

- **`MetricsBasicAuth::new` is infallible; the realm is a const-validated `MetricsRealm`
  (breaking, #428)** — `aster_forge_middleware::metrics_auth::actix::MetricsRealm::new` is a
  `const fn` that accepts non-empty printable ASCII without `"` or `\`, so an invalid realm in a
  `const` item fails to compile. `MetricsBasicAuth::new(config, realm: MetricsRealm) -> Self`
  replaces the fallible `new(config, &str)`, and `MetricsBasicAuthError` (whose only variant was
  `InvalidRealm`) is removed.
  - **Migration (products):** declare `const METRICS_REALM: MetricsRealm =
    MetricsRealm::new("AsterYggdrasil metrics");` and drop the impossible-error mapping
    (AsterYggdrasil `api/routes/health.rs`, AsterDrive's metrics route setup, the service
    template's `create_metrics_auth`, which now returns the `web::Data` directly).

- **One lock-aware clock API for Forge and products (breaking, #404)** — rule D1 ("read the
  clock after the locks") is enforced by types and the shared clippy contract everywhere, not
  only inside Forge stores, and a store handles its own time.
  - `aster_forge_utils::time::Clock` is renamed `TimeSource`. It is only implemented
    (`SystemClock`, `ManualClock`, `LockAwareClock`): the shared clippy contract refuses
    `aster_forge_utils::time::TimeSource::now` (gated on `aster_forge_db` `0.1.0-beta.1`).
    Products get no contract-level exemption (a test fake that wraps `ManualClock` may carry an
    `#[expect]` with a reason); Forge reads a source directly in five documented places, each an
    `#[expect]` naming its exemption (the read inside `aster_forge_db::clock::Clock`, the JWT and
    login backoff seconds, the memory GCRA under its mutex, the OTLP last-success diagnostic, and
    the config migration backup's file name). `aster_forge_config::config_migrations::migrate_config`
    therefore takes `&dyn TimeSource`.
    `stored_now` is gone from `aster_forge_utils`; the stored form of a reading is now private to
    `Clock`.
  - `aster_forge_db::clock::StoreClock` is renamed `Clock` and is the one way to read time, for
    stores and products alike: `now(&held)` with a lock witness, `now_unlocked(WaitBound)`
    otherwise. It has a public constructor, `Clock::new(Arc<dyn TimeSource>)`: build one at
    startup, hand a clone to `ForgeReady::with_clock(clock)` (which now takes the `Clock`, not
    an `Arc<dyn Clock>`) and keep another for the product's own reads. Migration: replace
    `with_clock(Arc::new(source))` with `with_clock(Clock::new(Arc::new(source)))`, and every
    `clock.now()` with `clock.now(&locked)` after a lock or `clock.now_unlocked(WaitBound::..)`.
    `WaitBound::NoLock` now also names statements that skip locked rows and values that leave
    the database (responses, peer-checked times, diagnostics).
  - Lock witnesses for products: `Locked` dereferences to its row (`Locked::row()` is removed),
    so a repository returns the witness and its callers keep reading fields; `Locked::map`
    keeps the witness over a store's own type. `SystemConfigStore::lock_key_in` returns
    `Locked<'_, SystemConfigEntry>`. `aster_forge_db::transaction::TransactionRef` is `Copy`, and
    `AuthTxn::transaction()` returns it by value: bind it once (`let txn = auth.transaction();`
    and pass `&txn`), so a witness taken through it survives `account_locked` and `advance`.
  - `aster_forge_tasks`: the traits products implement receive durations, never a reading.
    `TaskClaimRequest` is `{ lane, max_claim, lease_ttl }` (`now`, `stale_before`,
    `lease_expires_at` and `at()` are removed): the claim store reads its clock after its quota
    lock and derives the times from that reading. `claim_due_for_lane` takes a `LeaseTtl` and no
    clock. `TaskHeartbeatStore::touch_task_heartbeat(lease, lease_ttl)` and the heartbeat loop
    and spawn functions take a `LeaseTtl` (no clock, no `LeaseExpiresFn`). `TaskRetryUpdate`
    carries `retry_delay` (`retry_at(now)` with the store's reading) and `TaskPermanentFailure`
    no time; both lose `failed_steps_json`, and `ClaimedTaskExecutionStore::failed_steps_json`
    is removed: the store builds the failed steps with its own reading.
    `ClaimedTaskExecutionConfig` is built by `ClaimedTaskExecutionConfig::new(heartbeat_interval,
    lease_ttl, retry_delay_secs)`, which derives the renewal timeout
    (`lease_ttl.renewal_timeout(heartbeat_interval)`) and refuses, with the new
    `TaskCoreError::HeartbeatTooSlow`, a zero interval, one longer than half the lease, or one not
    shorter than that timeout (the first heartbeat comes one interval in, so it would time out a
    healthy task). The new `LeaseTtl`
    (`from_secs(NonZeroU32)`, `const`) replaces `task_lease_expires_at` and
    `task_lease_renewal_timeout`, which are removed. The step helpers take `at: DateTime<Utc>`.
    `ScheduledTaskStore` gains `clock()`; `LeasedScheduledRuntimeConfig::new` and
    `ScheduledPeriodicTask` lose their clock (the runner reads the schedule store's), and
    `PeriodicTask.clock` and `run_recorded_task_iteration` take the `Clock` handle (the latter
    also takes the `RecordedTaskHooks` by reference and a `FailureEdge` for its clock
    failures). A body whose start or finish reads an unstorable time is not recorded, logged
    edge-triggered (WARN, then DEBUG, INFO on recovery); a scheduled firing whose finish was
    read still completes. The `runtime` feature now depends on `aster_forge_db`.
  - `aster_forge_auth`: `RefreshRotationRequest` loses `now`; `classify_refresh(request,
    session, now)` takes the store's reading, which the store takes after its account lock;
    `RefreshTokenService::new` loses its clock.

- **Product history inspected read-only and refused before any change (breaking, #423)** —
  `aster_forge_db_migration::inspect_product_history::<M, _>(&db, &options)` is the product
  counterpart of `inspect_forge_history`: it returns `ProductHistory::Empty { pending }` or
  `Current { applied, pending }` and creates nothing, for a CLI preflight or `doctor`;
  `applied()` lists the recorded product migrations in run order (none for `Empty`), so tools
  and tests no longer read the history table themselves (#431).
  `run_product_migrations` runs the same classification under the lock **before** the Forge
  entries (on MySQL their DDL would otherwise already be committed) and refuses, in this order:
  an empty history over a table the product declared with
  `MigrationLockOptions::with_existing_install_markers(&[...])` (`UnanchoredProductHistory`); a
  history below the upgrade floor (`BelowUpgradeFloor`, as before); applied versions the
  product's migrator does not know (`UnknownProductHistory`, which sea-orm used to report only
  in the product step, after the Forge entries ran); and a history missing a migration before
  one it records (`ProductHistoryGap`; sea-orm used to apply it out of order).
  `ForgeMigrationsError::ProductHistory` now also covers reading the catalog for the markers.
  - **Migration (products):** AsterDrive replaces `inspect_migration_history` and
    `MigrationTrack` with `inspect_product_history` in its copy preflight and `doctor`, and
    declares its sentinel tables (`users`, `storage_policies`, `folders`, `files`) as install
    markers; AsterYggdrasil replaces its CLI `pending_migrations` history checks the same way.
  - **Classification in Forge (#431):** `ForgeMigrationsError::kind()` returns a
    `ForgeMigrationsErrorKind`: `RefusedHistory` (`UnknownHistory`, `Pending`,
    `BelowUpgradeFloor`, `UnanchoredProductHistory`, `UnknownProductHistory`,
    `ProductHistoryGap`: nothing changed, `Display` says what to do), `Misconfigured`
    (`Assembly`, `UnknownUpgradeFloor`, `SqliteWriterPool`: a product bug, refused before the
    database is touched) or `Failed` (every other variant). The run's final history check
    under the lock now reports a missing entry as the new `UnrecordedAfterRun` (`Failed`: the
    run committed), so `Pending` comes only from the read-only
    `verify_forge_migrations_applied` and always means nothing changed. Forge classifies in one exhaustive
    `match`, so a new variant does not compile until it is classified and products need no
    change. Products match on the kind instead of listing variants: AsterDrive's `other =>` arm
    and AsterYggdrasil's 18-variant `history_error` (both `TODO(AF #431)`) go.

- **`run_product_migrations` declares an upgrade floor and runs the product step SQLite-safely
  (breaking on SQLite, #401, #402)** — two product-side guards move into the one startup call.
  - **Upgrade floor (#401):** `MigrationLockOptions::with_upgrade_floor(UpgradeFloor::new(
    migration, release))` names the last product migration of the oldest release a product
    upgrades from. Under the lock and before any change (the Forge entries included), a product
    history that is not empty and lacks that migration is refused with
    `ForgeMigrationsError::BelowUpgradeFloor` ("upgrade to `<release>` and start it once, then
    upgrade to this release"); a new database is unaffected. A floor that names none of
    `M::migrations()` is `UnknownUpgradeFloor`, before any database access. Reading the product
    history can fail as `ProductHistory`.
  - **SQLite-safe product step (#402):** on SQLite, `run_product_migrations` (and the
    test-support stepper, which shares its path) now refuses a pool that may hold more than one
    connection (`SqliteWriterPool`, before the connection is touched), turns foreign keys off
    before the lock's `BEGIN IMMEDIATE` (and refuses, before any change, a transaction whose
    connection still enforces them: the pool replaced an expired or broken one), runs `PRAGMA foreign_key_check` before the commit when
    product migrations ran (any violation rolls the whole run back, Forge entries included:
    `ForeignKeyViolations` lists the rows), and restores the connection's own foreign-key setting
    on every path (`SqliteForeignKeys`, `SqliteForeignKeyState`). A table rebuild of a referenced
    parent therefore works without product code, and a violation already in the data stops an
    upgrade until it is fixed. `ForeignKeyViolation`, `ForeignKeyViolations` and `UpgradeFloor`
    are exported.
  - **Migration (products):** AsterDrive drops its v0.7.3 history guard's floor part, its SQLite
    foreign-key wrapper, `foreign_key_check` and single-writer check (`aster_drive_migration::run`
    calls `run_product_migrations` directly) and moves its `production_sqlite_migrator_*` tests'
    product cases onto the new behavior; AsterYggdrasil drops the same logic from
    `coordination.rs`. An SQLite pool opened with more than one connection must be opened with
    one for migrations (`aster_forge_db` already opens SQLite with one).

- **The startup schema check is one query (#449)** — `SchemaPreflight::run` and
  `run_product_migrations` read every required table and its columns with one catalog query
  instead of two per table. The gaps they report, and their order, are unchanged on all three
  backends.

- **A finished task is confirmed before its cancellation is checked (#449)** — when a handler
  returns `Ok`, the runtime calls `ClaimedTaskExecutionStore::confirm_task_succeeded` first and
  `cancel_task_if_requested` only when that returns `false`. AsterDrive saves a write transaction
  per successful task. A cancellation that committed before the success still wins. A handler
  error still checks cancellation first.
  - **Contract:** `confirm_task_succeeded` must return `false` for a task with a persisted
    cancellation request. AsterDrive meets it with its one status column; AsterYggdrasil has no
    task cancellation.

- **A standby's runtime lease attempt is one plain read (#449)** — `RuntimeLeaseDbStore` used to
  start every acquisition with an `INSERT`, which failed whenever the row existed: one ERROR line
  on PostgreSQL every 5 seconds per standby, and on MySQL a wait for the leader's fenced
  transaction. It now reads the row first: a standby runs 1 statement (was 2), a takeover 2 (was
  3), and the first acquisition of a lease id 2 (was 1). Generations and fences are unchanged.

- **A scheduled task tick runs 2 statements instead of 5 (breaking, #449)** — every tick used to
  start with an `INSERT` of a catalog row that was already there: on PostgreSQL one ERROR line and
  one dead tuple each time. The runner now ensures the row when it starts and after a declined
  claim (a deleted row is still restored and claimed in the same tick), and an ensure reads before
  it inserts. A claim is one `UPDATE ... RETURNING`; MySQL keeps a read before the update, 3
  statements per due tick. A claim TTL past the storable range is now refused before the due
  check.
  - **Migration:** `ScheduledTaskStore::ensure_scheduled_task` returns `bool`, whether the call
    added the task. Only implementations of the trait change.

- **Audit batches of new entries skip the verifying read (#449)** — on PostgreSQL and SQLite a
  chunk whose insert wrote every entry is no longer followed by the locking read of its digests:
  one round trip less per chunk: 3 instead of 4 on SQLite, 4 instead of 5 on PostgreSQL, where the
  commit also sends a `SELECT 1`. A chunk with a key that was already
  taken, and every chunk on MySQL (its row count includes skipped duplicates), still reads.

- **`RedisEventBus` publishes on one kept connection (#449)** — `publish` used to open a TCP
  connection each time; AsterDrive publishes an event per file mutation, so a bulk upload opened
  one connection per event. All publishes of a bus and its clones now share one. When a publish on it
  fails (closed while idle, Redis restarted, no answer), the payload is published once more on a
  new connection, so a dead connection loses no event. A publish whose first attempt had been
  delivered reaches subscribers twice, possibly after a newer event: a subscriber must tolerate
  that. Forge's config reload, AsterDrive's storage events and AsterYggdrasil's config reload do.
  The connection is replaced 30 seconds after it was opened, which bounds how long events can go
  to a primary that a failover demoted to a replica. Redis Sentinel disconnects that primary's
  clients, which ends it sooner.

- **`generated_secrets`: the environment probe is asked about key paths (breaking, #419)** —
  `ensure_generated_secrets` takes `env_sets_key: impl Fn(&[&str]) -> bool`, asked about a
  secret's key path (`["auth", "mfa_secret_key"]`), instead of `env_is_set: impl Fn(&str) ->
  bool` asked about the exact name in `GeneratedSecret::env_var`, which is removed: a secret's
  `table` and `key` are the path asked about. Products read the environment through config-rs,
  which also reads `ASTER__AUTH.MFA_SECRET_KEY` and any case of the name, so a secret overridden
  that way was still generated and written. The new module `environment` answers the probe for
  them, and for `config_migrations`: `EnvironmentKeys::from_process(prefix)` (or `from_names`)
  reads the variable names as config-rs 0.15's `Environment::with_prefix(prefix).separator("__")`
  does (`ENVIRONMENT_SEPARATOR` is `"__"`) and places the keys as its path parser does; pass
  `|key| keys.sets(key)`. A variable below a table, or an array subscript such as
  `ASTER__OLD[0]`, sets `old`; a key the path parser refuses is one literal top-level key; and
  since keys are case-sensitive and variables only set lowercase ones, a path is compared as
  written. `EnvironmentKeys::collisions()` (#432) lists every key that more than one variable
  sets, or that one variable sets while another sets something below it (`ASTER__OLD` and
  `ASTER__OLD__X`; a negative subscript may be any element, so `ASTER__OLD[-1]` collides with
  `ASTER__OLD[0]`), as an `EnvironmentCollision` (`key()`, an `EnvironmentKeyPath`; `names()`,
  sorted; a `Display` naming both, never a value): config-rs applies them in `HashMap` order, so
  the effective value would be random. Products refuse to start while it is non-empty, and
  AsterDrive drops its own normalizer (`validate_environment_key_collisions`), which could not
  follow the path grammar.

- **Scheduled task completion and audit retention read the store's clock
  (breaking, #412)** — two store calls no longer take a time the caller
  computed from its own clock.
  - `ScheduledTaskCompletion` loses `next_run_at` and gains `interval:
    Duration`. `ScheduledTaskDbStore` completes a firing with its own reading
    (`now_unlocked(RowLocksOf(..))`, like its other calls): `updated_at` is the
    reading and `next_run_at` is the reading plus the interval, rounded up to
    whole microseconds. Before, the runner computed both from the body's end,
    before the outcome hook ran, so they lagged by the hook's duration.
    `finished_at` stays the runner's measured body end, stored as
    `last_finished_at`. An interval past `LATEST_STORABLE` is the new
    `ScheduledTaskStoreError::NextRunOverflow`; the runner used to log a
    warning instead. A next run not after the claimed due time is still
    `InvalidEntry { field: NextRunAt, problem: NotAfterScheduledAt }`. It now
    happens only when the store's clock reads behind the firing's by more than
    the interval. The public `next_scheduled_run_at` is removed.
  - `AuditLogStore::delete_before(cutoff)` is replaced by
    `delete_expired(retention: Duration)`. It reads the store's clock
    (`now_unlocked(RowLocksOf(..))`; a reading made stale by a lock wait only
    deletes less) and deletes rows created before the reading minus the
    retention. A retention reaching back before the Unix epoch deletes nothing.
    A zero retention deletes every row created before the reading. A reading no
    backend stores is `AuditLogStoreError::Clock`.
  - **Migration:** a custom `ScheduledTaskStore` reads its own clock in
    `complete_scheduled_task` and sets the next run to that reading plus
    `completion.interval`. Code that built a `ScheduledTaskCompletion` passes
    the task's interval in place of `next_run_at`; a call to
    `next_scheduled_run_at` is deleted. Replace `let cutoff = clock.now() -
    retention; store.delete_before(cutoff)` with
    `store.delete_expired(retention)`. Products that skip cleanup when
    retention is disabled keep skipping before the call.

- **Reverse-DNS namespaces are typed (breaking, #392)** — the last public
  APIs that took a product's reverse-DNS namespace as a string take
  `aster_forge_utils::reverse_dns::ReverseDns`, like `ScheduledTaskKey`,
  `LeasedScheduledRuntimeConfig` and the Forge domains already did; there are
  no string overloads. Products pass their namespace constant instead of
  `.as_str()`. **Upgrade with every instance stopped**: the values below
  change for a product that moves from its old namespace (`aster_drive`) to
  its reverse-DNS one (`com.astercosm.drive`), and old and new instances do
  not interoperate.
  - `aster_forge_tasks::scheduled_task_dedupe_key(namespace: &ReverseDns,
    task_name, scheduled_at)`. The key's format is unchanged, but its value
    changes with the namespace: a scheduled firing whose key an old instance
    already recorded gets a different key from the new release, so a firing
    that straddles the upgrade can insert a second row.
  - `aster_forge_config` config sync: `build_config_sync_runtime(config,
    namespace: ReverseDns)` and `build_config_sync_runtime_with_runtime_id`,
    every `ConfigSyncRuntime` constructor, `ConfigSyncRuntime::namespace()`
    (`&ReverseDns`), `ConfigReloadMessage.namespace` and
    `ConfigReloadWorkerConfig.namespace`. The namespace on the wire changes
    with the product's (`aster_drive` → `com.astercosm.drive`). Decoding
    validates it: a reload hint from an old instance fails to decode and is
    skipped with a WARN per message (`failed to parse Redis config reload
    message`), not counted as `IgnoredNamespace`, and old instances ignore the
    new instances' hints as another namespace's. Config sync is broken both
    ways while old and new instances run together.
  - `ConfigSyncConfig.topic` is removed, with `default_topic()`,
    `default_config_sync_topic(&str)` and the "derive it" sentinel. The
    reload topic is always `<namespace>.config_reload`, and the Redis
    channel derives from it and the endpoint's logical database (below):
    the endpoint URL is the one isolation setting. **A configuration that
    still sets `[config_sync].topic`, from any source (the file, or a
    product's environment mapping such as `ASTER__CONFIG_SYNC__TOPIC`; any
    value, `aster.config_reload` and `null` included), fails to load** with
    "remove [config_sync].topic from the configuration file and the
    environment (such as ASTER__CONFIG_SYNC__TOPIC): the reload channel is
    derived from the product namespace and the Redis database of
    config_sync.endpoint". Operators remove that line or variable; two
    deployments that shared one Redis and told apart by their topics now use
    different database numbers in their endpoint URLs. A product namespace
    too long for `<namespace>.config_reload` is the new
    `ConfigCoreError::ReloadTopic`, a product-constant error: products assert
    `PRODUCT_NAMESPACE.join("config_reload")` in a test.
  - `aster_forge_events::RedisEventBus` takes its topic as a `ReverseDns`
    (`from_url`, `from_credentials`, `from_client`; `topic()` returns
    `&ReverseDns`, `RedisEventBusError::EmptyTopic` is gone) and publishes on
    the channel `RedisEventBus::channel()` returns: the topic's segments
    joined by `:`, then `:db<N>` for the endpoint's logical database
    (`com:astercosm:drive:config_reload:db2`). Redis Pub/Sub is not scoped by
    the database index while keys are, so two deployments sharing a Redis
    server on different databases used to hear each other's events; now they
    don't, as for the cache. An endpoint that selects a negative database is
    refused at construction (`RedisEventBusError::NegativeDatabase`;
    `from_client` and `RedisConfigChangeNotifier::new` now return `Result`).
    Redis Cluster is not supported (Forge does not enable redis-rs's cluster
    client). `RedisConfigChangeNotifier` takes a `ReverseDns` topic the same
    way.
    Products name every Pub/Sub topic with the new
    `ReverseDns::join(&self, suffix)` (`PRODUCT_NAMESPACE.join("storage_events")`)
    and hand it to `RedisEventBus`; they no longer build channel strings.
    The channel names change, which is one more reason the upgrade stops
    every instance first.
  - `aster_forge_metrics`: `MetricsIdentity.profile_namespace` is a
    `ReverseDns` (validated when deserialized; `MetricsIdentity` no longer
    implements `Default`), and `MetricsProviderBuilder::with_profile(namespace:
    &ReverseDns, version)` checks only the version.
  - `aster_forge_runtime` lease ids: `RuntimeLeaseConfig::new(lease_id:
    ReverseDns, owner_id)` (now `const`), `RuntimeLeaseConfig.lease_id`,
    `RuntimeLeaseFence.lease_id` and `RuntimeLeaseClaim.lease_id`
    (`&ReverseDns`), `RuntimeLeaseDbStore::current_holder(&ReverseDns)`, and
    the test-support `RuntimeLeaseDbStore::find(&ReverseDns)`.
    A lease row under an old name is short-lived and needs no migration, but
    renaming a lease means instances on the old and new release contend for
    different rows and each can lead: every instance must run one version.
    This includes product leases built at run time, such as AsterDrive's
    per-follower remote-tunnel owner leases.
  - The service template declares `PRODUCT_NAMESPACE`
    (`com.example.<crate>`), the namespace its config-sync reload topic
    derives from.
  `MigrationLockOptions::new(namespace)` stays a string: products keep their
  existing lock namespaces, which are not reverse DNS.

- **`assert_schema_equals_entities` checks products' databases too (breaking for domain tests,
  #403)** — `aster_forge_db_migration::test_support::assert_schema_equals_entities(migrated,
  expected, forge, tables)` takes the Forge domain sets the database was migrated with. Before, a
  product could not declare the Forge tables its database holds (Forge entities are private), and
  the check panicked with "[aster_forge_audit_logs, …] were migrated but not declared". The check
  runs `forge` on `expected` through `run_product_migrations` and compares each of their tables
  with the migrated one, so a product migration that changes a Forge table fails too. `tables`
  holds the product's own entity tables, checked as before. A Forge table nobody declared is still
  refused, and so is a table declared both by an `EntityTable` and by a set. No Forge entity
  becomes public.
  - **Migration (Forge domains):** pass `ForgeMigrations::new()` as the new third argument; each
    domain keeps checking its tables against its entities.
  - **Migration (products):** one check per backend, with the product's
    `forge_migrations()` and its `EntityTable`s (AsterDrive's replacement for its deleted table
    shape tests, `tests/platform/migrations.rs`; AsterYggdrasil's hand-written table checks in
    `tests/test_database_backends.rs`). On SQLite, open `expected` with a one-connection pool.

- **Startup notes: what runs before logging reaches the log (breaking, #495)** —
  `aster_forge_logging::StartupNotes` collects notes for the operator from startup work that runs
  before logging is installed, each with a level (`info`, `warn`) and text that names keys and
  paths, never a value. `Logging::init` takes it as a required argument, `init(notes)`, and emits
  every note at its level right after the subscriber is installed (target
  `aster_forge_logging::startup_notes`, message "noted before logging started", the text in the
  `note` field), so no caller can forget them. Notes that do not reach the log (a refused
  `init`, a command that never starts logging, or a note the configured filter drops, such as an
  INFO note under `level = "warn"`) are printed to stderr, one per line as `<level>: <text>`,
  when the collector is dropped; a failed write is ignored. `take()` hands them to a product
  that reports them itself (a CLI's JSON output) or to a test. `std::process::exit` and
  `panic = "abort"` skip the drop, so hand the collector on before such a path. `aster_forge_config`'s pre-logging helpers take `&mut StartupNotes` instead of returning
  operator text:
  - `generated_secrets::ensure_generated_secrets(path, secrets, template, env_sets_key, notes)`.
    `GeneratedSecretsReport` keeps `content()`, `created()` and `written()`; `info()`,
    `warnings()`, `is_empty()`, `file_access()`, `unsynced_directory()` and `Display` are gone,
    and with them the public `FileAccess` and `OpenReason`.
  - `config_migrations::migrate_config(path, plan, env_sets_key, clock, notes)` returns `()`;
    `ConfigMigrationReport` is removed.
  - `config_migrations::migrate_config_read_only(path, plan, env_sets_key, notes)` returns the
    migrated content as `Option<String>`; `MigratedContent` is removed.
  - **Migration (products):** create one `StartupNotes` before the configuration is loaded, pass
    it to `migrate_config`, `ensure_generated_secrets` (and `migrate_config_read_only`), add the
    product's own startup lines to it (`notes.info(..)`), and hand it to `Logging::init(notes)`.
    Delete the `eprintln!("{report}")` calls and the stored report text (AsterDrive's
    `ConfigLoadReport::messages()` lines for migrations, created defaults and generated keys).
- **`generated_secrets`: `config.toml` is created from a template and kept private (breaking,
  #481, #479)** — `ensure_generated_secrets` takes the text of the product's default
  configuration as its third argument, `template: &str`. When there is no file, it is created
  from the template plus the generated secrets, through the existing write path (lock, private
  temporary file, atomic rename, directory sync), also when the environment supplies every
  secret. Missing directories on its path are created, and concurrent first starts all use one
  file. The new file is published with a no-replace rename (`renameat2(RENAME_NOREPLACE)` on
  Linux, `renamex_np(RENAME_EXCL)` on macOS, `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`
  on Windows), or a hard link where Linux refuses that rename with `EINVAL` (NFS, FUSE without
  `rename2`), so a file that something outside Forge creates meanwhile is kept, and only the
  missing secrets are added to it. FAT mounted with a private mask works through the rename
  (#497; checked on Linux vfat with `fmask=0077` and macOS msdos). Where the filesystem has neither (exFAT on macOS; possibly some FUSE and SMB
  mounts), a first start is refused
  with the new `ConfigFileError::CreateUnsupported`, which tells the operator to create the file
  from the product's default configuration or keep it on another filesystem. Every file Forge
  creates or writes there (the new configuration, a rewrite's temporary file, the lock, a
  migration backup) is checked after its mode is set to `0600`: where the filesystem ignores the
  mode (FAT or exFAT without a private mask, such as Linux vfat mounted with the default umask),
  the write is refused with the new `ConfigFileError::NotPrivate` before a secret reaches the
  file. A rewrite on such a mount, which wrote a file readable by others before, is now refused
  too; mount it with options that keep modes private (`fmask=0077` or `umask=0077` for FAT). An operator's existing file that Forge only
  reads keeps the warning below. A writer now also
  removes, best effort, the temporary files an interrupted writer left
  (`<file>.tmp-<pid>-<uuid>`). An existing file, even an empty one, takes
  nothing from the template. `GeneratedSecretsReport::created()` says that this call created the
  file. The template must be valid TOML and leave the generated secrets out (or empty). It is
  checked on every call, also when the file exists, so a broken template fails every start.
  - An existing file that holds one of the secrets and that its group or other users can access
    loses those permissions on Unix (`0644` becomes `0600`, `0440` becomes `0400`), through the
    open file, never widening a mode the operator set meanwhile. Only a file the process's
    effective user owns is changed, also behind a symlink. ACLs are not inspected. When it
    cannot be changed (a read-only mount, another owner), a WARN startup note gives the file, its
    mode and what to do, and the start goes on. On Windows nothing is checked; restrict the
    directory.
  - The error is `GeneratedSecretsError`: `File(ConfigFileError)` and
    `Template(TemplateError)` (`InvalidToml`, `SetsSecret`, `NotATable`).
  - **Migration (AsterDrive, AsterYggdrasil):** pass the default file's text to
    `ensure_generated_secrets` and delete `create_default_config`, AsterDrive's
    `write_private_config`, the check for an existing file and the directory creation before it.
    Take "default configuration created" from `report.created()`. Deployments where another local user or a
    group reads `config.toml` lose that access when the service user owns the file.
- **`aster_forge_config`: one error for the `config.toml` write path (breaking, #415)** —
  the write path's failures are `config_file::ConfigFileError` (`Io`, `InvalidToml`,
  `NotATable`, `NotARegularFile`, `ReadOnly`, `DirectorySync`), which
  `generated_secrets::GeneratedSecretsError::File` and `config_migrations` wrap; the
  `ReadOnly` and `DirectorySync` messages no longer mention generated secrets. The write path
  itself moved from `generated_secrets` to `config_file`.
- **Old-name aliases removed; pre-1.0 compatibility paths marked `TODO(1.0)` (breaking,
  #399)** — under "only the best API", two items that existed only to keep an old name are
  removed, with no replacement alias: `aster_forge_utils::http_validators::format_http_date`
  (deprecated; use `try_format_http_date`, which refuses a time outside the HTTP-date range) and
  `aster_forge_events::RedisEventReconnectPolicy` (an alias of `EventReconnectPolicy`, which
  `RedisEventBus::with_reconnect_policy` now names). Under "one best API",
  `aster_forge_config::ConfigSyncConnectionState`, a second name for
  `aster_forge_events::EventConnectionState`, is removed too:
  `ConfigSyncConnectionObservation::state` is an `aster_forge_events::EventConnectionState`.
  No AsterDrive, AsterYggdrasil or AsterACME branch uses any of the three; AsterDrive already
  names `aster_forge_events::EventConnectionState`. The data, configuration and storage compatibility paths that 1.0 removes
  or keeps in one sweep (the legacy table imports and their `legacy:` keys, the mail outbox's
  imported claims, the `redis_url` and `oauth2` config values, the single-item array form of a
  single-select config value, unlabelled test containers) carry `TODO(1.0): <what>; remove when
  <condition> (#399)`; the legacy modules' `TODO(v1.0.0)` is respelled.
  `scripts/ci/check-todo-markers.py` (Rust CI) lists them and fails a marker without a "remove
  when" clause or an issue reference, or another spelling of the tag.

- **Audit and mail stores date their rows from their own clock (breaking,
  #394)** — the stores read the clock set on `ForgeReady::with_clock` (D1,
  #286), so products no longer read a clock to stamp audit or mail rows.
  - `AuditLogCreate` loses `created_at`. `AuditLogStore::create_in` inserts
    the row, then reads the store's clock under the row's lock and sets
    `created_at` (`aster_forge_db::lock::Inserted::stamp`).
    `AuditLogStore::create_many_in` dates each chunk with one reading taken
    just before its insert. `AuditWriter::record` dates a record with the
    store's clock when it accepts it, into the new `AuditRecord` (the request
    and that time, readable, not constructible by products).
    `AuditWriter::unconfirmed`, `AuditLogBatchError::unconfirmed` and
    `AuditLogStore::create_many` (the replay) now take and return
    `AuditRecord`s, so a replayed row keeps the time its event was recorded;
    the recovery file keeps it too, and the new `aster_forge_audit::recovered`
    reads it back for the operator's reconciliation (`version` 2,
    `requires_database_reconciliation`, every key and time checked; typed
    `AuditRecoveryError`). New errors: `AuditLogStoreError::Clock`,
    `AuditLogStoreError::AfterInsert` and `AuditRecordError::Clock`;
    `AuditLogField::CreatedAt` and `AuditLogFieldProblem::OutOfRange` are gone.
    `AuditLogBatchError`'s `Display` counts "records unconfirmed" instead of
    "requests unconfirmed".
  - `create_in` (audit and mail) is an insert and then a stamp `UPDATE`: never
    commit a transaction after a failed or cancelled `create_in`, since a create
    stopped between the two leaves a row dated at the Unix epoch. An insert that
    skipped the row on another unique key (a lagging identity sequence) and then
    finds no row under its key is a retryable serialization failure (it was a
    `UniqueConstraint` error on `PostgreSQL`); each attempt advances the
    sequence, so retries succeed once it has passed the ids already taken.
  - `MailOutboxCreate` loses `now` and `next_attempt_at`: `create_in` inserts
    the row, then reads the store's clock under its lock and sets
    `created_at`, `updated_at` and `next_attempt_at`, so a queued mail is due
    at once. New error `MailOutboxStoreError::AfterInsert`;
    `MailOutboxField::{NextAttemptAt, Now}` and
    `MailOutboxFieldProblem::Timestamp` are gone.
  - Legacy imports keep their rows' original times (they never went through
    these create types); a retry under the same key still returns the stored
    row with the first attempt's times.
  - **Migration:** delete `created_at` from every `AuditLogCreate` and
    `now` / `next_attempt_at` from every `MailOutboxCreate`, and drop the clock
    the product threaded through to fill them. Connect the stores from a
    `ForgeReady` carrying the product's clock (`with_clock`; `SystemClock`
    otherwise). A replay passes `AuditWriter::unconfirmed()` to
    `AuditLogStore::create_many` unchanged; code that read a record's fields
    goes through `AuditRecord::request()` and `AuditRecord::created_at()`. An
    operator reconciles a recovery file with
    `store.create_many(aster_forge_audit::recovered(&path)?).await`.

- **Redis TLS by default through cache, events and config (breaking, #386, RFC 0003 amendment
  2026-12-08)** — `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` each have a
  new default feature, `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]`. It takes effect
  only with their Redis feature (`redis`, `redis-pubsub`), so a product that keeps their defaults
  accepts `rediss://` with no `aster_forge_redis` dependency. Before, it got `TlsNotCompiled`
  unless it selected a backend on `aster_forge_redis` itself.
  - **Migration (rustls):** delete the `aster_forge_redis` workspace entry and dependency that
    only selected `rustls-aws-lc-rs`, and keep the defaults of at least one of the three crates
    that has its Redis feature on.
  - **AsterDrive** and **AsterYggdrasil:** delete `aster_forge_redis = { version = ..,
    default-features = false }` and `aster_forge_redis = { workspace = true, features =
    ["rustls-aws-lc-rs"] }`. Both keep `aster_forge_config`'s defaults with `redis-pubsub`, which
    compiles rustls for the cache too; AsterYggdrasil's `default-features = false` on
    `aster_forge_cache` can stay.
  - **Migration (native-tls or no TLS):** set `default-features = false` on each of the three
    crates you use (re-adding `memory` on cache if needed), and keep selecting on
    `aster_forge_redis`. Keeping a default and selecting `native-tls` fails to compile with
    `aster_forge_redis`'s two-backend error.
  - Forge-internal edges stay neutral: the workspace entries for `aster_forge_config` and
    `aster_forge_events` are now `default-features = false`, like cache's, and
    `check-db-tls-selection.py` fails any other dependency on the three with default features or
    `redis-rustls`.
  - The `aster-service-actix` template drops its `aster_forge_redis` dependency, and its comment
    states the opt-out.
  - Tests: each of the three crates has the sets `redis-tls-default` and `redis-tls-none`, and
    `aster_forge_redis`'s `tls-selection` set builds isolated consumers that keep the defaults.

- **Cache construction falls back to memory only when the backend is unavailable; one
  constructor, `create_cache`, with a policy (breaking, #388)** — `create_cache_with_policy` with
  `CacheBackendFailurePolicy::FallbackToMemory` built a memory cache for every construction error,
  so a typo in `[cache]`, an invalid Redis URL or endpoint, a `rediss://` endpoint without a
  Redis TLS backend, or a certificate rustls refuses started the service on memory with only a
  WARN. Configuration errors are now returned under either policy (fail fast). The fallback
  covers only an unavailable backend: a first connection that failed because Redis is
  unreachable. The new `CacheError::is_unavailable()` decides with an exhaustive match on the
  error kinds, and uses `RedisDriverError::is_unavailable()` for the Redis cases, so a Redis that
  refuses the credentials is a configuration error too. `RedisDriverError::is_unavailable()` no
  longer counts rustls's handshake failures as unavailability: redis-rs reports them (and a host
  name that is no DNS name) as I/O errors, and they are now recognized by their typed source,
  as native-tls already reported them as client errors. The old `create_cache(config, metrics) ->
  Arc<dyn CacheBackend>`, which fell back on any error, is removed, and
  `create_cache_with_policy` takes its name: `create_cache(&config, policy, metrics) ->
  Result<Arc<dyn CacheBackend>>`.
  - **Migration:** a call to the old `create_cache(&config, metrics).await` becomes
    `create_cache(&config, policy, metrics).await?`. Startup code picks the policy it means
    (`FallbackToMemory` still degrades on an unreachable Redis); tests usually want
    `ReturnError` and `.expect(..)`. A call to `create_cache_with_policy` is renamed. A
    configuration that relied on an invalid `[cache]` falling back to memory now fails at
    startup; fix the configuration.
  - **AsterDrive:** rename every `create_cache_with_policy` to `create_cache`. A test that builds
    the backend name `unknown-backend` with `ReturnError` and expects a cache configures `memory`
    instead (`tests/platform/cache.rs`).
  - **AsterYggdrasil:** each `create_cache(&config, metrics)` gains a policy argument and a `?` or
    `.expect(..)` (`src/runtime/test_support.rs`, `src/services/auth/login_backoff.rs`,
    `src/services/auth/captcha/tests.rs`, `src/services/yggdrasil/session_flow/cache.rs`,
    `tests/common/mod.rs`, `tests/test_auth_ip_rate_limit.rs`, `tests/test_cache.rs`,
    `tests/test_login_backoff.rs`, `tests/test_rate_limit_outage.rs`).
  - The cache's unit tests moved from `lib.rs` to `src/tests.rs`.

- **`aster_forge_test` registers test users (breaking, #410)** — the shared-state registry types
  its entries: `TestResource::{Database, User}`. `SharedContainerState::{remember_resource,
  remember_current_process_resource, forget_resource}` and `MysqlTestContainer::{remember_resource,
  forget_resource, forget_resources}` take `TestResource` (was a database name), and
  `live_resources` / `prune_stale*` return it. `MysqlTestContainer::create_user(name, password)`
  returns a `MysqlTestUser` (`name`, `grant_all_on(&MysqlTestDatabase)`, `cleanup`) and
  `PostgresTestContainer::create_user(name, password)` a `PostgresTestUser` (`name`, `cleanup`);
  the name is registered before the user exists, and a later `start` drops a user an exited
  process left (`DROP USER IF EXISTS`, which revokes its grants, or `DROP ROLE IF EXISTS` after
  the databases). State files written before keep working: databases stay bare names in
  `resources_by_pid`, users go to a new `users_by_pid` field that an older `aster_forge_test`
  ignores. `aster_forge_db`'s credential and driver-error tests create their users this way, so a
  panicking test no longer leaks one into the reusable container.
- **`aster_forge_http` and URL errors: Forge-owned error types, no third-party error in the
  API (breaking, #389)** — `HttpClientBuildError` is an opaque struct (was an enum with
  `Transport(reqwest::Error)`). `BufferedHttpError::{Transport, ResponseBody}` and
  `ResponseBodyError::Read` carry the new `HttpTransportError` (was `reqwest::Error`), whose
  `kind()` is `HttpTransportKind::{Timeout, Connect, Request, Exchange}`, the crate's one
  classifier, from reqwest's flags. `HttpTransportError: From<reqwest::Error>` applies it to the
  `reqwest::Error` that `HttpClient::execute` / `HttpRequestBuilder::send` return (they keep
  reqwest's request, response and error types on purpose: the crate is a thin reqwest
  wrapper). `HttpOutcome` is `Response | Failed(HttpTransportKind) | Cancelled` (was
  `Response | Timeout | Connect | Transport | Cancelled`). `Display` is fixed per kind and
  `Debug` shows only the kind. reqwest's error, with its URL removed, is the `source()` of both
  error types (`&dyn Error`), so logged chains keep it. `BufferedHttpError::ResponseBuild` is
  removed: the buffered response is assembled from typed parts and cannot fail.
  `aster_forge_utils::url::UrlProblem::NotAbsolute` and `aster_forge_external_auth`'s
  `ExternalAuthFieldProblem::NotUrl` carry the new `aster_forge_utils::url::UrlParseProblem`
  (`RelativeWithoutBase`, `EmptyHost`, `InvalidDomain`, `InvalidIpAddress`, `InvalidPort`,
  `Other`) instead of `url::ParseError`. Migration: map `HttpClientBuildError` as a whole (it is
  a configuration error, not a transient one) instead of matching `Transport(reqwest_error)`.
  Branch on `HttpTransportError::kind()` (`HttpTransportError::from(error).kind()` on a
  `send()` error) instead of `reqwest::Error::is_timeout()` / `is_connect()`. Match
  `HttpOutcome::Failed(kind)`, and drop `ResponseBuild` arms. A caller that walked the source
  chain for an `io::Error` still can.
- **Credential verification and login backoff take an identifier type
  (breaking, #379)** — both identifier kinds implement the sealed
  `CredentialIdentifier`, whose `login_key()` is the one value lookups use and
  `CredentialAccount::login_key` is compared with byte for byte (a
  `LoginIdentifier`'s canonical key, an `ExactIdentifier`'s value as given).
  - `LoginBackoffKey::new` takes `&impl CredentialIdentifier`. A
    `LoginIdentifier`'s bucket digest is unchanged, so live backoff state
    survives the upgrade.
  - `CredentialVerifier<P>` is generic over its `IdentifierParser` `P`
    (`parse_identifier(&str) -> Option<Identifier>`), one verifier per
    identifier kind. `UsernamePolicy` implements it for `LoginIdentifier`; a
    product implements it for its exact namespace, and an identifier its rules
    refuse is a `MalformedIdentifier` rejection that touches no bucket, lookup
    or hash. `verify`'s lookup receives `&P::Identifier`;
    `CredentialOutcome<A, I>` and `VerifiedCredential<A, I>` carry the
    identifier type; `username_policy()` is renamed `identifier_parser()`.

  **Migration:** `CredentialVerifier::new(hasher, backoff, POLICY)` is
  unchanged; name the type `CredentialVerifier<UsernamePolicy>` and the outcome
  `CredentialOutcome<A, LoginIdentifier>`, and look accounts up by the parsed
  `LoginIdentifier` as before. A `WebDAV` surface builds a second verifier with
  its own parser (it may share the `LoginBackoff`) and looks accounts up by
  `identifier.login_key()`.

- **Forge drops rustls's ring provider: aws-lc-rs is the only one (breaking, RFC 0003 amendment
  2026-12-08)** — rustls 0.23.48 deprecated its ring provider for lacking post-quantum key
  exchange ([rustls#3487](https://github.com/rustls/rustls/pull/3487)), and rustls main, the 0.24
  line, removed it ([rustls#3499](https://github.com/rustls/rustls/pull/3499)). Removed features:
  - `aster_forge_http`: `rustls-ring` (and its `rustls::ClientConfig::builder()` call before
    building a client, which existed only for reqwest's provider-less rustls);
  - `aster_forge_mail`: `rustls-ring`;
  - `aster_forge_db` and `aster_forge_db_migration`: `rustls-ring`;
  - `aster_forge_redis`: `rustls-ring`;
  - `aster_forge_tls`: `ring` (and the two-provider `compile_error!`; the compile-time probe that
    fails a build in which any dependency enables rustls's ring stays).

  Each driver crate now chooses at most one of `rustls-aws-lc-rs` (the default) or `native-tls`;
  `TlsNotCompiled` names those two. **Migration:** use `rustls-aws-lc-rs`, the default (or
  `native-tls` where aws-lc-rs cannot be built). The dev-dependencies `testcontainers` and `rcgen`
  use aws-lc-rs too, so no Forge build reaches ring. rustls 0.24 requires an explicit
  `CryptoProvider`, so the feature-derived process default (RFC 0003 rule 5) is revisited when
  Forge moves to it.

- **Dependencies upgraded for beta.1.** Compatible upgrades (actix-web 4.21.0, lettre 0.11.25,
  redis 1.8.4, serde_json 1.0.157, pin-project-lite 0.2.19, plus a lock refresh) and two
  incompatible ones:
  - `tikv-jemalloc-ctl` 0.7 → 0.8 (jemalloc 5.4.0) in `aster_forge_alloc`'s `jemalloc-stats`.
    **Products must move `tikv-jemallocator` to 0.8 in the same upgrade**: both crates link the
    same `jemalloc` native library (`links = "jemalloc"`), so Cargo refuses a build that mixes
    0.7 and 0.8.
  - `windows` 0.62 → 0.101 in `aster_forge_process` and `aster_forge_cloud_files_windows`
    (`HRESULT::from_win32` is gone; the invalid-parameter failure is built from
    `ERROR_INVALID_PARAMETER`).
  - serde_json 1.0.157 fixes RUSTSEC-2026-0649 and RUSTSEC-2026-0650.
  - `aster_forge_process` probes and reaps the Unix process group with rustix's safe
    `test_kill_process_group` / `waitpgid` instead of `unsafe` libc `kill` / `waitpid`, and no
    longer depends on `libc`. Behaviour is unchanged.

- **`aster_forge_webdav`: PROPFIND `propname` loads only what property names depend on (#351)**
  — no API changes; the response bodies are unchanged. RFC 4918 §9.1 returns property names
  only, so `live_property_requirements` for `DavPropfindRequest::PropName` now selects just the
  groups that decide whether a name is defined: `metadata` (a content or validator name exists
  only with its value), `dead_properties` (dead names come from the store), `quota` when a quota
  property is in the target's catalog (RFC 4331 §2 omits `quota-available-bytes` for an infinite
  limit) and `extension_values` when a catalog property exists only with product XML. It no
  longer selects `locks`, `current_principal`, `sync_token` or `add_member`, whose names the
  capability snapshot decides; a class-1 product stops loading lock records for every
  `propname` request, and a target whose catalog has no property that needs product XML (only
  quota, sync, current-principal, add-member or SEARCH properties) stops fetching extension
  values.

- **`aster_forge_logging`: a level policy, a field vocabulary the macros enforce, and a longer
  denylist (breaking, #294)** — the crate docs now carry the level policy every Forge crate follows
  (return or log, never both; WARN edge-triggered when the cause can repeat; INFO O(1) per process
  or outage and never "nothing happened"; TRACE only on hot paths; new events start at DEBUG; span
  levels), and `fields` the shared names for operations, phases, secondary errors, reconnects,
  durations and the backend host.
  - `fields::DENIED` adds `redirect_uri`, `authorization_url`, `origin`, `referer`, `user_agent`,
    `ip_address`, `display_name`, `preferred_username`, `panic_message`, `cache_key`,
    `limiter_key` and `dedupe_key`; a field with one of these names no longer compiles.
    `aster_forge_tasks`' panic events (background task, scheduled task and its outcome recorder)
    drop their `panic_message` field: a panic payload stays private (`aster_forge_panic`).
  - The level macros, `span!` and `record!` refuse an alias of a shared name, naming the canonical
    field in the compile error (`fields::ALIASES`: `kind` → `task_kind`, `attempt_count` →
    `attempt`, `count` → a plural noun, `user_id` → `account_id`, `target`, `host` and
    `smtp_host` → `endpoint_host`, `duration` and `elapsed` → `elapsed_ms`, ...), a name ending
    in `_secs` or `_seconds` (`fields::REFUSED_DURATION_SUFFIXES`: durations are `<name>_ms`,
    `u64`), and `?` on a classification (`fields::CLASSIFICATIONS`: `outcome`, `reason`,
    `decision`, `error_kind`, `backend`, `operation`, ...; log `as_str()`). Forge call sites not
    yet migrated are exempt per crate until their crate's follow-up renames them; every other
    caller, products included, is checked now.
  - One credential-stripped backend host may be logged, as `endpoint_host` (host only), the
    single exception to "configuration values are never logged".
  - `aster_forge_utils::numbers::duration_to_u64_millis_saturating` is the one conversion from a
    `Duration` to a `*_ms` value (truncated, saturating at `u64::MAX`); the private
    `duration_millis_u64` copies in `aster_forge_db`, `aster_forge_cache` and
    `aster_forge_config` are gone.
  - Product adoption: rename fields the macros now refuse as the compile error says; log a
    classification as `name = value.as_str()`; convert durations with the utils helper.

- **Log levels and DEBUG decision events in auth, external_auth, middleware, metrics and alloc
  (breaking, #294)** — these crates follow the level policy of #294: what Forge returns is logged
  at DEBUG at most, a WARN that a request, poll or tick can repeat is edge-triggered, and every
  decision is one DEBUG event whose classifications come from `as_str()`. No event carries a
  secret or personal value.
  - Levels: the metrics scrape's saturated basic-auth budget is DEBUG (capacity, not a fault);
    a missing `MetricsBasicAuth` registration warns once per worker, then DEBUG; the login
    backoff's uncountable failure is DEBUG and its clock-before-epoch WARN fires once per
    `LoginBackoff`; the unusable stored hash stays WARN. The OTLP export failure, the system
    sampler's initialization and task failures and the jemalloc stats epoch refresh are
    edge-triggered: the first failure of an outage is WARN, repeats are DEBUG, the first success
    after it is INFO (`... recovered`).
  - `aster_forge_logging::FailureEdge` is the one tracker of a P3 failure run: `failed()` is
    `true` on the first failure of a run (WARN) and `false` on repeats (DEBUG), `recovered()` is
    `true` on the first success after it (INFO); `new()` is `const` for a `static`. Metrics (OTLP
    export, system sampler and its initialization) and alloc (the jemalloc epoch refresh) use it;
    their private and inline copies are gone.
  - DEBUG decision events: `CredentialVerifier::verify` (`outcome`, `reason`, `needs_rehash`,
    `retry_after_ms`, `error_kind`), `classify_refresh` and `RefreshTokenService` (`decision`,
    `rejection`, `outcome`, `conflict`), verification token issue and check (`purpose`,
    `token_kind`, `verdict`), cooldowns (`purpose`, `decision`, `retry_after_ms`), second-factor
    checks (`operation`, `account_id`, `outcome`, `retry_after_ms`), the `delete_expired`
    cleanups (`table`, `deleted`, `limit`); external auth provider steps (`provider_kind`, `step`,
    `outcome`, `error_kind`, `status`, `oauth2_error`, from `ProviderFailure::step()` and
    `problem()` only), flow store steps (`operation`, `provider_id`, `outcome`), link, sign-in and
    unlink (`provider_id` or `identity_id`, `account_id`, `outcome`); rate-limit, CORS and CSRF
    refusals (`reason`, `retry_after_ms`; never the key, IP, Origin or token) and the client IP
    source at TRACE (`source`, never the address).
  - New `as_str()` names: `RefreshDecision`, `RefreshRejection`, `CodeVerdict`,
    `CooldownDecision`, `SecondFactorOutcome`, `CorsRejection`, `CsrfErrorKind`, `ProviderStep`
    and `ProviderProblem`.
  - The `request` span records `account_id = _` (was `user_id`), and its method and route are
    evaluated inside the span macro: a disabled span no longer allocates them per request.
  - `Debug` no longer prints secret or personal values: `ExternalAuthAuthorizationStart` (URL,
    state, nonce, PKCE verifier), `ExternalAuthCallback` (code, nonce, PKCE verifier, redirect
    URI), `ExternalAuthProfile` (subject, email, names), `ExternalIdentity` (snapshots),
    `IdentitySubject`, `ClientContext` (IP, user agent) and `VerifiedCredential` (account and login
    identifier) show only whether a value is present; external_auth's client secret marker is
    `<redacted>` like the rest of Forge.
  - `aster_forge_external_auth` depends on `aster_forge_logging` (`default-features = false`),
    and `aster_forge_auth` depends on it unconditionally (it was optional behind `login-backoff`
    and `mfa`).
  - `aster_forge_logging::test_support::CapturedLogs` captures every event of its scope
    whichever thread registered the callsite first (#375). While at most one dispatcher is
    registered, `tracing-core` computes a callsite's first interest from the registering
    thread's default without a lock, so a test thread that captured nothing could store
    "never" after a parallel test's first capture had rebuilt the cache, and that capture lost
    the callsite's events. With `test-support` compiled in, the macros register two permanent
    dispatchers that capture nothing before their first callsite registers (`CapturedLogs::new`
    does too), so every later registration asks every dispatcher under `tracing-core`'s lock.
  - Product adoption: record the authenticated account on the request span with
    `record!(span, account_id = ..)` instead of `user_id`; update assertions on the `Debug`
    output of the types above; a log query on the old WARN lines now finds one WARN per outage
    and the DEBUG repeats.
- **Log levels, phase and lease spans and edge-triggered failures in runtime and tasks
  (breaking, #294)** — both crates follow the level policy of #294.
  - Spans: every startup phase runs in a `startup_phase` span (`phase`, `policy`) and every
    shutdown phase, the component registry's included, in a `shutdown_phase` span (`phase`,
    `timeout_ms`); both are INFO and frame the phase's own events. The lease supervisor runs in a
    `runtime_lease` span (`lease_id`, `owner_id`, and `generation` recorded on each acquisition),
    and its events no longer repeat those fields. `task_execution` carries `task_kind` (was
    `kind`), `attempt` and `queue_delay_ms`; the `bg_task` spans are `periodic_task` and
    `scheduled_task`.
  - Levels: "starting phase" is DEBUG and "phase completed" carries `elapsed_ms` (was
    `?duration`); `run_required_startup_phase` returns its failure and logs it at DEBUG, and only
    `StartupCoordinator` logs a failed required phase at ERROR. "Held by another owner", the
    database health check's success, per-poll and per-iteration consumer lines, task temp
    directories and wakeups are TRACE. Draining is DEBUG; a passed drain deadline is a WARN with
    `executing` and `drain_timeout_ms`. A worker stopped by shutdown or cancellation is DEBUG,
    by lease loss or renewal timeout WARN; "ignoring stale worker" is WARN; heartbeat lease loss
    is DEBUG. A lane claim failure or a rejected claim contract is returned, so it is DEBUG (no
    second WARN beside the consumer's).
  - Edge-triggered with `FailureEdge` or the consumer's `claim_failed` flag (one WARN per
    outage, DEBUG repeats, an INFO on recovery): runtime lease acquisition, consumer claims,
    heartbeats (per lease, with the error as `&dyn Error`), scheduled task ticks (per task), and
    the buffered writer's batch lane (`class`, `cause`, `batch`; never the sink's error).
  - New DEBUG decision events: the lease workload's `exit`, health check timeouts and panics,
    scheduled task claims (`decision` acquired, declined or completed), retry-or-fail
    (`decision`, `max_attempts`, `retry_class`, `retry_delay_ms`), cancellation before start,
    periodic iteration ends (`outcome`, `elapsed_ms`) and `ensure_active_task`'s outcome
    (`task_kind`, `outcome`, never the dedupe key); the first dropped buffered writer observer
    event. The lease store traces its acquisition path (`outcome`, `generation`).
  - New `as_str()` names: `StartupPhaseFailurePolicy`, `WriteFailureClass`,
    `WriteFailureCause`, `BackgroundTaskDispatchTrigger`, `BackgroundTaskDispatchIteration`,
    `TaskRetryClass` and `EnsuredTask`.
  - Breaking: registering the same shutdown phase name twice for one component is refused:
    `RuntimeComponentRegistry::validate`, and so `AsterRuntimeBuilder::build`, returns
    `RuntimeComponentGraphError::DuplicateShutdownPhase` (it was a WARN and both phases ran).
    `claim_due_for_lane` requires the lane to implement the new `DispatchLane` (`as_str`, its
    static name, logged as `lane`). `TaskHeartbeatStore::Error` must implement
    `std::error::Error + 'static`. `ensure_active_task` requires the task row to implement
    `TaskRecord<Kind>`.
  - Product adoption: implement `aster_forge_tasks::DispatchLane` for the lane enum (Drive and
    Yggdrasil already name their lanes in `TaskConsumer::name`); remove a duplicated shutdown
    phase registration if `build` now refuses it; log queries on `bg_task`, `kind`,
    `attempt_count` or `?duration` move to the new names.
- **Log levels, outbox and subscription spans, and `EscapedChain` in mail, config, events,
  cache and audit (breaking, #294)** — these crates follow the level policy of #294: a WARN that
  a request, poll, tick or reload can repeat is edge-triggered with `FailureEdge`, an idle tick
  logs at TRACE only, and every decision is one DEBUG event. No event carries an address, a
  subject, a cache key or a configuration value.
  - `aster_forge_logging::EscapedChain` is the field for an error whose text Forge does not
    control (a product's error, a provider's): `error = ?EscapedChain::new(&e)` writes every link
    of the source chain as an escaped string literal, so a newline or an ANSI sequence cannot
    forge a log record. Mail's private copy is gone; mail (`deliver` and `mark_sent` errors),
    config (reload and reconcile callbacks) and events (the subscription source's error) use it.
  - `aster_forge_events::supervise_event_subscription(subscription, ..)` and
    `RedisEventBus::run_subscription(subscription, ..)` take a static `snake_case` name first:
    the supervisor runs in an INFO span `event_subscription` with it. An outage warns once (the
    first failed subscribe or receive), repeats are DEBUG, the subscription that ends it is INFO
    (`event subscription recovered`); config's reload subscription is `"config_reload"`, and its
    own connection transitions are DEBUG, so one disconnect is one WARN instead of three. A Redis
    payload that is not UTF-8 is logged as `error_kind = "payload_not_utf8"`, never redis-rs's
    error text (which quotes the payload), edge-triggered per subscription.
  - Mail: DEBUG spans `mail_outbox_dispatch` (`batch_size`, `due`) and `mail_outbox_delivery`
    (`mail_outbox_id`, `template_code`, `attempt`); events inside them no longer repeat those
    fields (`attempt_count` is gone). The dispatch tick is DEBUG only when rows are due; a
    failed delivery logs its decision (`decision`, `max_attempts`, `error_kind`, `permanent`,
    `retry_delay_ms`); a scheduled retry warns on the row's first failure only, later attempts
    are DEBUG; a failed `mark_sent` retry is DEBUG with `attempts_left` and the last one is left
    to the dispatcher's ERROR (no longer prefixed `CRITICAL:`); the sender's per-mail lines are
    TRACE and `smtp_host` is `endpoint_host`. New `as_str()`: `MailOutboxMark`,
    `MailOutboxDeliveryFailureDecision`, `SmtpFailureKind`.
  - Config: an invalid runtime value read through `read_positive_u64` and the other `read_*`
    helpers warns once per key per load, then DEBUG with `reason` (and `min`, `max`), never the
    value: `ConfigValueLookup` gains the provided method `first_refusal(key)`, which the runtime
    snapshots track per load (a reload, or an `apply` or `remove` of the key, starts afresh) and
    other lookups leave at `true`. `replace`, `reload` and `apply` log `changed` and
    `restart_required` at DEBUG and the key names at TRACE. Reload and reconcile failures warn
    once per run (`operation`), INFO `runtime config reload recovered`; an ignored notification
    is a DEBUG decision. The deprecated-key cleanup names the keys it deleted (one statement per
    key); `count` becomes `deleted`, `inserted` and `generated`; a generated secret skipped
    because its environment variable is set is DEBUG.
  - Cache: one INFO `cache backend selected` (`backend`, `endpoint_host` host only or
    `default_ttl_ms`). A Redis command error warns once per operation per run and logs the
    operation's next success at INFO; a full GCRA bucket map warns once per run of refusals and
    logs INFO when a bucket fits again (`source` from the new `GcraSource::as_str()`); the GCRA
    fallback decisions and the healthy probe are DEBUG and TRACE; each read logs `hit` and
    `source` at TRACE, never the key; `cooldown_ms` replaces `cooldown_secs`, `backend` +
    `fallback` replace `configured_backend` + `active_backend`.
  - Audit depends on `aster_forge_logging` (feature `store`): a stored batch is DEBUG
    (`entries`, `already_present` where the backend tells; `MySQL` does not), and the writer's
    failure classification is DEBUG (`class`, `reason`).
  - Product adoption: pass a subscription name to `supervise_event_subscription` and
    `RedisEventBus::run_subscription`; a log query on the old per-read, per-attempt or
    per-request WARN lines now finds one WARN per run and DEBUG repeats; implement
    `first_refusal` on a product lookup that is reloaded, or leave the default.
- **Log levels, migration spans and decision events in db and db_migration (breaking, #294)** —
  a start with no pending migration logs one INFO line per pool and nothing else from Forge.
  - Connection: one INFO "database connected" per pool, the reader pool included, with a static
    lowercase `backend`, `role` (`writer`, `reader`) and `max_connections` (`backend` was
    `?DatabaseBackend`). The pool options ("database pool options resolved"), the SQLite PRAGMAs
    ("SQLite PRAGMAs applied", after they ran, with their values) and the read/write split
    ("database read/write split decided", `split`, `reason`) are DEBUG; the health-check ping is
    TRACE.
  - Retries: `with_retry` logs each decision at DEBUG: "retrying database operation" (`operation`,
    `attempt`, `max_attempts`, `delay_ms`, `outcome`, `error_kind`, `error`) or "database operation
    not retried" (`reason` `budget_spent` or `not_retryable`). Only connection setup
    (`operation` `connect`, `connect_reader`, was `"connect reader"`) still warns per retry.
    `with_transaction_retry` and `with_effects_retry` log "retrying transaction" or "transaction
    not retried" (`reason` also `commit_outcome_unknown`) at DEBUG.
  - Transactions: the `db_transaction`, `db_transaction_retry` and `db_read_snapshot` spans are
    DEBUG (were INFO: every transaction paid for a UUID and a span). A boundary failure the
    caller receives (`begin_error`, `commit_error_*`) is DEBUG (was WARN); a failure Forge
    swallows (the rollback after a callback error, a read snapshot's release) is a WARN
    "transaction rollback failed" carrying `rollback_error`. Durations are `elapsed_ms` and
    `phase_ms` (were `elapsed_seconds`, `phase_seconds` as `f64`); `attempt` counts from 1.
  - New TRACE detail: the `db_row_lock` span (`table`, `mode`, `outcome`) around every locking
    read, `insert_locked` and `ensure_locked`; "driver error classified" (`stage`, `error_kind`,
    `driver_code`); one "table checked" per table of a schema check. `schema::verify` runs in a
    DEBUG `schema_verify` span and ends with DEBUG "schema verified" (`tables`, `gaps`).
  - Migrations: `run_product_migrations` runs in an INFO `migrations` span (`backend`,
    `namespace`), each migrator in an INFO `migrator` span (`migrator` `forge` or `product`,
    `pending`), which tells sea-orm-migration's two "Applying all pending migrations" lines apart.
    "forge migrations applied" is INFO only when entries ran; "assembled", "history inspected",
    "product migrations applied" and "history verified" are DEBUG, and "forge schema verified" is
    gone (`schema_verify` reports it). Each Forge entry runs in a DEBUG `forge_migration` span
    (`migration`, `domain`); an index already present on a rerun is DEBUG.
  - Migration lock: a DEBUG `migration_lock` span (`backend`, `namespace`). A start that finds the
    lock held logs INFO "waiting for the migration lock held by another instance" once, and DEBUG
    "migration lock acquired" (`waited_ms`, `contended`) when it gets it, on every backend. MySQL
    first tries `GET_LOCK` without waiting, then waits as before; on SQLite a `BEGIN IMMEDIATE`
    still running after 100 ms counts as waiting. The coordination WARNs carry `backend`.
  - Legacy import: "legacy table imported" (`legacy_table`, `table`, `inserted`,
    `already_present`) and "legacy table discarded" are INFO, "no legacy table" DEBUG.
  - New `as_str()`: `DatabaseErrorKind`, `DriverStage`, `TransactionOutcome`; new
    `aster_forge_db::backend_name`.
  - The vocabulary checks of `aster_forge_logging`'s macros now apply to every crate: db was the
    last crate with exempt call sites, so the exemption list (`fields/pending.rs`) is deleted.
  - Product adoption: a log query on "transaction boundary failed" at WARN, on the INFO
    transaction spans or on "applying SQLite PRAGMA optimizations" / "SQLite reader pool
    connected" needs the new levels and messages; a product that relied on the transaction spans
    at INFO enables `aster_forge_db::transaction=debug`.
- **Every Forge crate logs through `aster_forge_logging` (breaking, #295)** — the L0 facade from
  #295's first part is now the only logging API in Forge; no crate but `aster_forge_logging`
  depends on `tracing`, `tracing-subscriber` or `log`.
  - alloc, auth, cache, config, db, db_migration, events, external_auth, mail, metrics,
    middleware, runtime, tasks and utils call its level macros, `span!` and `Instrument` instead
    of `tracing`'s, and depend on it with `default-features = false` (alloc and auth keep it
    optional behind `jemalloc-stats`, `login-backoff` and `mfa`). The L0 same-layer edges
    `utils`, `alloc`, `db` and `db_migration → logging` are registered in RFC 0001.
  - Values leave log messages and become fields (`ttl_secs`, `panic_message`, `task`), dotted
    field names become flat ones (`task.name` → `task`), and fields on the redaction denylist are
    renamed or removed. Leaks fixed: the request span of `aster_forge_middleware`'s actix and
    axum request-id middleware records the matched route pattern as `route` (`"unmatched"`
    without one) instead of the raw `path`, which can carry tokens; `SmtpMailSender` and
    `send_rendered` no longer log the recipient, sender or subject; config's runtime readers
    (`read_positive_u64` and the others) no longer log the refused raw value. Renamed: utils'
    temp-file cleanup `path` → `temp_path` / `temp_dir`, generated secrets' `path` →
    `config_file`.
  - Every error is logged as `error = &e as &dyn std::error::Error` (#307 R6), so all outputs
    carry its cause chain: the JSON output adds `"<field>.sources": [..]`, nearest cause first,
    and otherwise writes the object tracing-subscriber's `json()` writes; the text output, the
    `log` output and the test capture render `<field>.sources=[..]` in the value. Only mail's
    product deliver error, which is `Display`-only and may hold personal data, stays escaped
    at debug level. To log with the chain, these generic errors are now bounded
    `std::error::Error + 'static`: `aster_forge_mail::dispatch_mail_outbox`, `retry_mark_sent`
    and `MailOutboxStore::dispatch_due`'s `E`; `aster_forge_events::EventSubscriptionSource::Error`,
    `aster_forge_runtime::RuntimeLeaseStore::Error` and
    `aster_forge_tasks::ScheduledTaskStore::Error` (also `Send + Sync`).
    `aster_forge_runtime::run_required_startup_phase` takes `E: Into<PhaseError>` (below,
    #307). `aster_forge_alloc`'s
    `jemalloc-stats` enables `tikv-jemalloc-ctl/use_std` for the same reason.
  - `aster_forge_test::logs` and its `logs` feature are removed, with no alias: capture with
    `aster_forge_logging::test_support::CapturedLogs::new()` (feature `test-support`, in
    dev-dependencies). Its `text()` is one line per event, `LEVEL target span{..}: message
    field=value`, with string fields unquoted; `events()` gives the structured fields.
  - `aster_forge_config` loses its `logging` feature: config logs through `aster_forge_logging`
    anyway, so `ValidatableConfig` for `LoggingConfig` is always implemented.
  - `aster_forge_logging`'s own errors no longer echo input (#307 R2, R3):
    `LoggingConfigError::Target { target }` → `InvalidTarget { position, problem:
    ModulePathProblem }`, `RustLogError::Directive { directive }` → `InvalidDirective { position,
    problem: DirectiveProblem }` (1-based positions), and `LoggingInitError::File`'s text is
    "cannot open the log file", its path a field and the io error its source.
  - Enforcement: `scripts/ci/check-logging-deps.py` (Rust CI, "Format and workspace policies")
    refuses a direct `tracing`, `tracing-subscriber`, `log` or other `tracing-*` dependency
    outside `aster_forge_logging` (dev-dependencies included), a logging output or
    `test-support` selected outside dev-dependencies, `tracing/log-always` anywhere, and
    `aster_forge_logging::__` in any other source; `clippy.toml` gains a Forge-local
    `disallowed-macros` list of the `tracing` and `log` macros (not `tracing::event`, `span`
    and `enabled`, which the facade expands to and clippy would flag at every caller); the
    workspace denies `print_stdout`, `print_stderr` and `dbg_macro`.
  - Product adoption: drop `logging` from `aster_forge_config`'s features (Cargo refuses an
    unknown feature); replace `aster_forge_test::logs::CapturedLogs::default()` with
    `aster_forge_logging::test_support::CapturedLogs::new()` and update text assertions to its
    format (unquoted strings; `span{..}:` after the target); implement `std::error::Error` for
    the error types passed to the APIs above. Forge's clippy configuration does not reach
    products; the recommended shape, which `templates/aster-service-actix` now follows, is to
    log only through `aster_forge_logging`'s macros and drop the product's own `tracing`
    dependency, then adopt the same `disallowed-macros` entries and print lints (to be
    distributed through aster-automation's shared clippy contract).

- **`aster_forge_external_auth`: typed errors without message strings; invalid stored provider
  options fail (breaking, #307)** — every `ExternalAuthError` variant carried rendered text, which
  included provider replies and reqwest errors (whose text names the request URL; QQ's carries the
  access token). Now:
  - `ExternalAuthError` variants: `InvalidInput { field: &'static str, problem }` (a refused
    provider setting or submitted value), `DriverNotRegistered { kind }`,
    `DriverAlreadyRegistered { kind }`, `DriverDescriptorMismatch { kind, described }`,
    `ProtocolMismatch { kind, configured, expected }`, `Provider(ProviderFailure)`,
    `InvalidStored { field: &'static str, problem }` (missing or malformed flow state, provider
    options or allowed domains), `HttpClient(HttpClientBuildError)` (features `oauth2`/`oidc`) and
    `Tls`. `Validation`, `Config`, `InvalidCredentials`, `State` and `Internal` are removed, with
    their constructors (`validation_error`, `config_error`, `auth_invalid_credentials`,
    `state_error`, `internal_error`, and the compatibility constructor `database_operation`), the
    `MapExternalAuthErr` trait and `From<ValidationError>` (unused; it flattened the kind and
    field). `Display` is fixed text with code-chosen field names, kinds, protocols and HTTP
    status codes only.
  - `ExternalAuthFieldProblem` is now always available (no longer behind `store`), is shared by
    `InvalidInput`, `InvalidStored` and `ExternalAuthStoreError::InvalidEntry`, and gains the
    URL, key, domain, path, Microsoft and JSON problems; no longer `#[non_exhaustive]`.
  - `ProviderFailure` (new): the step (`ProviderStep`: discovery, JWKS, token exchange, ID token,
    userinfo, emails, openid), the problem (`ProviderProblem`, with the HTTP status and the RFC
    6749 `OAuth2ErrorCode`), and, behind never-log accessors, the provider's sanitized reply
    (`reply()`) and the underlying error (`raw()`). `Display` and `Debug` show only the step, the
    problem, the status and the code; it has no `source()`. `ProviderStep::is_discovery()` says
    whether the configuration (not the sign-in) is at fault. A driver outside Forge builds one with
    `ProviderFailure::new(step, problem)` and `.into()`.
  - `normalize_required_field`, `normalize_optional_claim` and `normalize_manual_endpoint_input`
    take the field as `&'static str`.
  - `parse_external_auth_provider_options` returns `Result`: an empty value is no options, and a
    value that does not decode is `InvalidStored { field: "options", problem: NotJson { line,
    column } }` instead of a warning and the default options (fail fast: a Microsoft provider
    whose stored tenant is corrupted no longer falls back to its legacy issuer URL or to the
    `common` tenant).
  - `ExternalAuthStoreError` is no longer `#[non_exhaustive]`; the token response types no longer
    derive `Debug`.

  Product adoption: Drive's and Yggdrasil's `From<ExternalAuthError>` match the new variants
  (`InvalidInput` → validation, or configuration when a stored provider setting is refused
  during a sign-in; `Provider` → unavailable when `problem()` is `Request`, otherwise validation
  when `step().is_discovery()` and invalid credentials for the sign-in steps; `InvalidStored` →
  their stored-state
  error; `Driver*` → configuration), and their tests build typed errors instead of calling the
  removed constructors; Drive's `ProfileDriver` test double returns
  `ProviderFailure::new(..).into()` instead of `auth_invalid_credentials`; Drive's
  `parse_external_auth_provider_options` calls handle the `Result`; Yggdrasil's
  `normalize_required_field`/`normalize_optional_claim` wrappers take `&'static str`.
- **`aster_forge_http`: an oversized response body is its own error (breaking, #307)** —
  `BufferedHttpError::ResponseBody(String)` covered both a body over the limit and an interrupted
  stream, as text. Now `ResponseTooLarge { limit }` is the oversized body and
  `ResponseBody` is only a read failure (reqwest's error, without its URL, is the
  source). `read_reqwest_body_limited(response, max_bytes)` drops its `context` and `map_error`
  parameters and returns the typed `ResponseBodyError` (`TooLarge { limit }`, `Read`), which
  converts into `BufferedHttpError`. `aster_forge_external_auth` classifies both paths the same
  way: an oversized discovery, JWKS or token response is `ProviderProblem::InvalidResponse`
  (OIDC discovery reported it as `Request` before), an interrupted one is `Request`.

  Product adoption: Drive's `read_reqwest_body_limited` calls (WOPI discovery, the OSS/OBS/COS/
  Kodo/Azure CORS helpers, COS media metadata) drop the context argument and map
  `ResponseBodyError` with `map_err` instead of passing a `String` mapper.
- **`aster_forge_auth` error and problem enums are exhaustive (breaking, #307)** —
  `AccountPublicIdError`, `SecondFactorBudgetError`, `MfaFieldProblem`, `MfaStoreError`,
  `CooldownStoreError`, `VerificationFieldProblem` and `VerificationStoreError` are no longer
  `#[non_exhaustive]` (R7): a new variant is a breaking change, and products drop their wildcard
  arms.
- **`aster_forge_crypto`, `aster_forge_process`, `aster_forge_storage_core`,
  `aster_forge_file_classification`, `aster_forge_xml`: typed errors without message strings
  (breaking, #307)** — these errors carried rendered text (object keys, S3 endpoints, XML names
  and the XML parser's message, which quote input), or were not `std::error::Error` at all. Now:
  - `CryptoError`: `PasswordHash(String)` → `MalformedPasswordHash(LibraryError)` (the PHC
    parser's error as the source), `InvalidPasswordHashParams(LibraryError)`,
    `UnsupportedPasswordHash(UnsupportedPasswordHash)` (`Algorithm`, `Version`, `MissingSalt`,
    `MissingOutput`, `KeyIdOrData`) and `PasswordHashing(LibraryError)`;
    `PasswordHashPolicy(String)` → `InvalidPasswordHashPolicy { field, problem:
    PasswordHashPolicyProblem }` (`OutOfRange { min, max }`, `BelowArgon2Minimum`,
    `ExceedsVerificationLimit { actual, maximum }`, `Argon2Rejected`);
    `MessageAuthentication(String)` → `MessageAuthentication(LibraryError)`. `LibraryError` is
    `Box<dyn Error + Send + Sync>`, so the variants stay the same with every feature set. The
    constructors `password_hash`, `password_hash_policy` and `message_authentication` are
    removed. `MasterKeyProblem` is no longer `#[non_exhaustive]`.
  - `ProcessFailure` implements `std::error::Error` and `Display` (fixed text; `Spawn` and `Wait`
    keep their `io::Error` as the source). `CapturedOutput::read_error` is
    `Option<io::ErrorKind>` instead of the error's text, like `ProcessOutcome::stdin_error`.
  - `StorageCoreError::InvalidObjectKey(String)` → `InvalidObjectKey(ObjectKeyProblem)`
    (`ParentSegment`, `DrivePrefix`, `NamespaceRoot`); the error is `Copy`.
  - `S3ConfigError` implements `std::error::Error`; `InvalidEndpoint(String)` →
    `InvalidEndpoint(S3EndpointProblem)` (`HasFragment`, `NotUri`, `MissingScheme`,
    `NotHttpScheme`, `MissingHost`, `HasQuery`); neither shows the endpoint.
  - `FileClassificationError` is an enum: `InvalidInput { field, problem:
    FileClassificationProblem }` (`Empty`, `TooLong { max_chars }`, `InvalidCharacters`,
    `TooMany { max }`, `UnknownCategory`); `new` and `message()` are removed (its `Display` reads as
    the old messages).
  - `XmlError` is written with `thiserror`: `Safety` is transparent, `Io` is "XML I/O failed" with
    the `io::Error` as its source (neither repeats its source any more);
    `InvalidXml(String)` → `InvalidXml(XmlSyntaxError)`, whose `Display` and `Debug` show only its
    `XmlSyntaxProblem` and whose `raw()` returns the XML parser's error (never log it: it quotes
    the document); `InvalidData(String)` → `InvalidData(XmlDataProblem)`.

  Product adoption: Drive's `From<FileClassificationError>` maps `error.to_string()` instead of
  `message()`. Yggdrasil's `From<StorageCoreError>` for `TextureStoreError` keeps working through
  `to_string()`, and its `map_s3_config_error` maps `InvalidEndpoint(problem)` (to the problem's
  text or a fixed message) instead of the removed message. AsterACME reads
  `CapturedOutput::read_error` as an `io::ErrorKind` (its `Display` still prints), and can keep a
  `ProcessFailure` as the source of its reload error instead of converting it to `io::Error`.
- **`aster_forge_middleware`, `aster_forge_metrics`, `aster_forge_cloud_files`, `aster_forge_webdav`:
  typed errors without message strings (breaking, #307)** — these errors carried rendered text
  (a source-header label and limit, a config error's text, adapter context, client-sent names),
  and the Windows CFAPI error printed its source twice. Now:
  - `CsrfError` and `CorsMiddlewareError` hold a fixed `&'static str` message and are `Copy`;
    `message()` returns `&'static str`. An oversized CSRF source header is reported as
    "Origin header is too long (more than N bytes)" with `CsrfError::max_bytes()`; an invalid CSRF
    header name or CORS `Origin` no longer carries the parser's text.
  - `MetricError::InvalidConfiguration(String)` → `InvalidConfiguration { field: &'static str,
    problem: MetricConfigProblem }` (the setting path and the rule, never the value); a
    configuration or identity refused by its own `ValidatableConfig` is the new
    `Config(Arc<ConfigCoreError>)`, with the configuration error as its source. `MetricError` no
    longer derives `PartialEq`/`Eq` (match on the variants).
  - `CloudFilesStoreError::new` and `LinuxNamespaceMutationStoreError::new` take a fixed
    `&'static str` context (`context()` returns it); both errors are `Copy`.
  - `WindowsCloudFilesError::Native` displays "a CFAPI operation failed" and keeps the Windows
    error only as its source.
  - `DavReportPlanError::UnknownType` and `DavExpandPropertyError::Cycle` keep the client's name,
    namespace and href as fields but no longer print them.

  Product adoption: none needed for Drive's and Yggdrasil's CSRF/CORS mappings (`message()` still
  returns text, now `&'static str`). A product `ObservabilityConfigSource::validate` that wrapped
  a config error as `InvalidConfiguration(error.to_string())` returns
  `MetricError::Config(Arc::new(error))`. Product cloud-files stores pass fixed context text to
  `CloudFilesStoreError::new`/`LinuxNamespaceMutationStoreError::new`.
- **One Redis unavailability check; Redis errors are typed sources with fixed text (breaking,
  #307)** — the only structured Redis classifier was private to `aster_forge_cache`, events and
  config flattened Redis errors to `String`, and several errors printed their source twice or
  carried Redis's own text (which can quote URL values and command arguments). Now:
  - `aster_forge_redis::RedisDriverError` (new) holds a `redis::RedisError`. Its `Display` and
    `Debug` show only the kind and the server's code word, it has no `source()`, and
    `redis_error()` returns the raw error, never to be logged. `is_unavailable()` is the one
    Redis unavailability check (the cache's former private `redis_error_indicates_unavailability`,
    same semantics); cache, events and config use it.
  - `RedisClientError`: `InvalidEndpoint(String)` → `InvalidEndpoint(UtilsError)` (a source,
    `Display` "invalid Redis endpoint"); `InvalidUrl` and `Connect` hold `RedisDriverError`
    instead of `redis::RedisError`; no longer `#[non_exhaustive]`.
  - `CacheError`: `InvalidConfiguration(String)` → `InvalidConfiguration { field, problem:
    CacheConfigProblem }` (`UnknownBackend`, or `BackendNotCompiled { feature }` for `redis`
    without the feature); `RedisConnection(String)` and `From<redis::RedisError>` are removed
    (nothing produced them); `RedisHealthCheck(String)` → `RedisHealthCheck(RedisDriverError)`
    (feature `redis`); `RedisClient` no longer prints its source.
  - `GcraStartupError`: `RedisCheckRefused` and `RedisUnavailable` hold `error:
    RedisDriverError` (a source, feature `redis`) instead of text; a timed-out startup `INFO` is
    the new `RedisTimedOut { command, timeout_ms }` instead of `RedisUnavailable` with
    "timed out" text; no longer `PartialEq`, `Eq` or `#[non_exhaustive]` (match it instead).
  - `RedisEventBusError`: `Publish(String)` and `Subscribe(String)` →
    `Publish(RedisDriverError)` and `Subscribe(RedisDriverError)`; `Open` no longer prints its
    source.
  - `ConfigCoreError::Notification(String)` → `Notification(ConfigNotificationError)`, with
    `Display` "config notification failed"; `ConfigNotificationError` (new) passes the
    transport's error through: `Channel(broadcast::error::RecvError)` or, with `redis-pubsub`,
    `Redis(RedisEventBusError)`. `ConfigCoreError::notification(message)` is removed: a test
    notifier fails with `ConfigNotificationError::Channel(RecvError::Closed).into()`.
  - Log lines for these errors (cache command errors and circuit openings, the startup fallback
    to memory, the GCRA `INFO memory` warning) record `error = &e as &dyn Error` and no longer
    contain Redis's reply text.

  Product adoption: Drive's and Yggdrasil's `ConfigCoreError::Notification(message)` mapping
  arms take the typed error (map it without its text); Drive's test notifier and its fake
  `CacheError::RedisHealthCheck("…")` build typed errors; anything that matched on the removed
  text uses `RedisDriverError::is_unavailable()` or the variants.
- **`aster_forge_mail`: typed delivery errors; permanent SMTP failures are not retried
  (breaking, #307)** — `MailDeliveryError` no longer carries message strings, and no longer
  derives `PartialEq`/`Eq` (it stays `Clone`). Its variants are `NotConfigured(MailSettingsProblem)`
  (`Missing`, `PartialCredentials`), `InvalidAddress { role: MailAddressRole, source:
  MailAddressParseError }`, `Message(MailMessageBuildError)`, `Smtp(SmtpFailure)`, `TimedOut {
  timeout: MailSendTimeout }`, `Tls(TlsNotCompiled)`, `ClaimEnded` and `NotSent`; `Config`,
  `Delivery`, `Internal` and `InvalidMessage` are removed (a poisoned `MemoryMailSender` now
  recovers instead of failing). `Display` is fixed text with at most an SMTP reply code or the
  timeout in milliseconds: never server text, an address or a subject. `SmtpFailure` keeps
  only `kind()` (`SmtpFailureKind::{Permanent, Transient, Authentication,
  Timeout, Tls, Protocol, Connection}`, from lettre's reply code and flags, never its text;
  530/534/535/538 are `Authentication`) and `reply_code()`: the
  classification reads lettre's error once and drops it, so the server's reply text, which can
  echo addresses, is neither kept nor reachable (no `raw()`, no `source()`). `SmtpFailure` is
  `Copy` and `Eq`. No variant names a lettre type: `MailAddressParseError` and
  `MailMessageBuildError` have fixed `Display` and keep lettre's reason (fixed text, never the
  address) only as their `source()`, so logged chains keep it and a lettre upgrade is not a
  Forge break. `MailDeliveryError::is_permanent()` is the one classifier: an
  SMTP 5yz refusal other than authentication, or an unparsable recipient.
  `MailOutboxRetryPolicy::delivery_failure_decision(attempt_count, &MailDeliveryError)`
  replaces the `impl AsRef<str>` form and fails a permanent failure at once; others keep the
  backoff and the attempt budget. The dispatcher decides on the claim's own send error, which
  `MailOutboxDelivery::send` records, not on what `deliver` returns; a `deliver` that ends
  without sending, with `Ok(())` or its own error, is `NotSent`, and the product's error is
  logged at debug level (escaped) instead of stored. `last_error` and `on_failed` now receive that fixed
  description (for example `the SMTP server refused the mail permanently (reply 550)` or
  `mail delivery timed out after 15000 ms`) instead of lettre's or the product's text; the column
  type is unchanged. Warn and error outbox logs no longer include the recipient address, and
  failures are logged as `error = &e as &dyn std::error::Error`. `StoredMailPayload`'s `Debug`
  shows only its length. The retry policy moves to `outbox/retry.rs` (same public paths).
  Migration: match the new variants (or use `to_string()`, now safe to show) in
  `From<MailDeliveryError>`; pass `&error` to `delivery_failure_decision`. Only Forge's SMTP
  sender produces `Smtp`, `InvalidAddress` and `Message`; a test fake returns
  `Smtp(SmtpFailure::refused(code).expect("a 4yz or 5yz code"))` (feature `test-support`), and another production
  `MailSender` returns `NotConfigured` or `TimedOut` (both retried) instead of `Delivery(text)`.
  A permanent refusal from a non-SMTP sender needs a Forge variant once such a sender exists.
- **`DbErr::Conn` and `DbErr::ConnectionAcquire` are retryable connection failures (breaking,
  #288)** — `DbError::from` mapped `sea_orm::DbErr::Conn` (connecting, or a connection the pool
  could not hand out) and `DbErr::ConnectionAcquire` (the pool timed out or was closed) to a
  non-retryable operation error, while the statement-level classifier retried them. No statement
  ran, so both are now the connect stage (`DbError::Driver` at `DriverStage::Connect`, #305), for
  which `DbError::is_retryable()` is `true`, also from `transaction::begin` and
  `transaction::rollback`.
- **`DbError` keeps the driver error inside a redacting `DriverError` (breaking, #305, #261)** —
  `DbError` flattened the driver error to text in five `String` variants
  (`DatabaseConnection`, `DatabaseOperation`, `DatabaseOperationClassified`,
  `CommitOutcomeUnknown { message, kind }`, `NonRetryable`), so its `Display` and `Debug` printed
  driver text (SQL fragments, the value a `MySQL` unique key rejected, connection details), the
  13 store errors deriving `Debug` over it printed it too, and the chain ended there. A driver
  failure is now `DbError::Driver(DriverError)` or `DbError::CommitOutcomeUnknown(DriverError)`.
  `DriverError` holds the `sea_orm::DbErr` and the signals read from it: `stage()`
  (`DriverStage::{Connect, Begin, Operation, Commit, Rollback, Close}`), `kind()`
  (`database_error_kind`) and `code()` (`DriverCode::{SqlState, MySql, Sqlite, Io}`). Its
  `Display` and `Debug` print only those, for example
  `database operation failed (database error, mysql error 1062, unique constraint)`; `source()` is
  `None`; `driver()` (and `into_driver()`) return the raw error and are documented "never log".
  `DbError::from(DbErr)` is `Driver` at the operation stage. A store's inferred conflict (a key
  taken, then its row gone) is `DbError::Inferred { kind, what }` with fixed text, replacing
  `database_operation_classified(text, kind)`. The constructors `database_connection`,
  `database_operation`, `database_operation_classified`, `commit_outcome_unknown` and
  `non_retryable` are gone. Connection errors are no longer redacted by string replacement: no
  driver text reaches `Display`, `Debug` or a log line. `DatabaseErrorKind` implements
  `Display`. Products rewrite their `From<DbError>` by variant (Drive and Yggdrasil
  `src/errors.rs`) and read classification through `is_retryable()`,
  `database_error_kind()` and `commit_outcome_is_unknown()`, never the text.
- **Typed database configuration refusals (breaking, #305)** — `DatabaseConfig::validate`,
  `DatabaseConfigInput::{validate, resolve}` and `Database::open` returned
  `DbError::NonRetryable(text)` for an empty URL, a base URL that cannot take the credentials and
  a zero `pool_size`. They return `DbError::Config(DbConfigProblem::{EmptyUrl, BaseUrl,
  ZeroPoolSize})`; `BaseUrl`'s source says why without echoing the URL. A second
  `DbHandles::attach_reader` is `DbError::ReaderAlreadyAttached`.
- **One retry API (breaking, #305)** — `with_sea_orm_retry`, `with_sea_orm_retry_timeout` and
  `is_retryable_sea_orm_error` (over `DbErr`) disagreed with `with_retry` (over `DbError`) and are
  removed, and so is `DbError::RetryExhausted`. `retry::with_retry(operation, &config,
  attempt_timeout, attempt)` retries exactly what `DbError::is_retryable()` allows; an attempt
  that runs past `attempt_timeout` is retried, and the last one ends in the typed
  `DbError::Timeout { operation, attempt_timeout }` instead of `DbErr::Custom` text. The budget
  spent returns the last attempt's error.
- **Typed migration lock errors (breaking, #305)** — `with_migration_lock` returned `DbErr`,
  with its refusals and `MySQL`'s lock timeout as `DbErr::Custom` text. It returns
  `MigrationLockError`: `InvalidOptions(MigrationLockOptionsProblem::{NamespaceLength,
  NamespaceContainsNul, MysqlTimeoutOutOfRange})`, `UnsupportedBackend { backend }`, `Timeout`
  (another instance held the lock for the whole wait: `MySQL`'s `GET_LOCK`, or `SQLite`'s
  `BEGIN IMMEDIATE` for the busy timeout), `NotHeld`, `UnexpectedResult { step }`,
  `Database(DriverError)` and `Migration(DriverError)` (the callback's error). When the callback
  and the `MySQL` lock release both fail, the callback's error is returned and the release error
  logged (closing the session releases the lock) instead of one concatenated text.
  `ForgeMigrationsError::{History, ForgeEntries, ProductMigrations}` wrap a `DriverError` and
  `Lock` a `MigrationLockError`, and no variant repeats its source in `Display` any more, so a
  product can say "another instance holds the migration lock"
  (`ForgeMigrationsError::Lock(MigrationLockError::Timeout)`). The migration's own message (a
  failed statement's error, a product migration's `DbErr`, a refused legacy import) is in neither
  error's `Display` or `Debug`; `ForgeMigrationsError::operator_detail()` and
  `MigrationLockError::operator_detail()` return the new shared
  `aster_forge_utils::error::OperatorDetail<'_>` (one type for every startup error that has an
  operator view; `OperatorDetail::new(&error).revealing(reveal)` builds it), whose `Display` renders
  the whole chain with it, for the operator at startup only (console or startup log, never a
  client response). The template prints it to stderr when its startup migrations fail and exits
  non-zero. `LegacyImportError::Database`
  wraps a `DriverError`; `From<LegacyImportError> for DbErr` still hands a failed statement's
  driver error back to the migration.
- **Runtime phases return typed errors instead of strings (breaking, #307)** — every startup and
  shutdown phase returned `Result<(), String>`, so each registration flattened its error with
  `to_string()` and the `source()` chain stopped at the phase. A phase now returns
  `Result<(), aster_forge_runtime::PhaseError>`, where `PhaseError` is
  `Box<dyn std::error::Error + Send + Sync + 'static>`: any error converts with `?`, and the
  runtime adds the phase name. Breaking changes:
  - `aster_forge_runtime`: `StartupCoordinator::{required, optional, phase}`,
    `ShutdownCoordinator::phase`, `RuntimeComponentRegistry::{component_startup,
    component_shutdown, component_shutdown_once}`, `RuntimeComponentBuilder::{startup, shutdown,
    shutdown_once}`, `ShutdownResourceComponent::new` and
    `shutdown_resource_component{,_after}` take futures of `Result<(), PhaseError>`.
    `run_optional_startup_phase` takes any `E: Into<PhaseError>` (was `E: Display`).
    `run_required_startup_phase` takes any `E: Into<PhaseError>` too (was `E: Display`, then
    `E: std::error::Error + 'static`, which a `PhaseError` is not) and returns the failure as
    `PhaseError` (was `E`): reach the product's own type with `downcast`.
  - `StartupPhaseStatus::{Failed, SkippedAfterFailure}` and `ShutdownPhaseStatus::Failed` hold
    the phase's error as `Arc<dyn Error + Send + Sync>` (was `String`); `status.error()` returns
    it for `downcast_ref`. A panicking phase records the new `PhasePanicked` (was the strings
    "startup phase panicked" / "shutdown phase panicked"). New `ShutdownPhaseStatus::is_success`.
  - `AsterRuntimeError`, `StartupPhaseStatus`, `StartupPhaseReport`, `StartupReport`,
    `StartupPhaseOutcome`, `ShutdownPhaseStatus`, `ShutdownPhaseReport` and `ShutdownReport` no
    longer implement `PartialEq`/`Eq`; match the variant and inspect `source()` or
    `status.error()` instead. They stay `Clone`.
  - `AsterRuntimeError::Startup` gains `phase` (the failed required phase) and `source`;
    `AsterRuntimeError::Shutdown` gains `phase` (the first failed or timed-out phase) and
    `source` (`None` on a timeout). `Display` is fixed text naming the phase; the phase's error is
    `source()` with its original type. `ComponentGraph` no longer repeats its source in
    `Display`.
  - `RuntimeSignalError::Install` carries the `io::Error` as its source (was `String`), and
    `RuntimeTempDirError::Io` no longer repeats it in `Display`.
  - `aster_forge_audit`: `audit_component`, `shutdown_audit_component`,
    `server_start_audit_component`, `server_shutdown_audit_component`,
    `audit_manager_component` and `audit_component_with_writer` take futures of
    `Result<(), PhaseError>`. The writer's phases fail with the new `AuditWriterPhaseError`
    (`NotStartable`, `DrainTimeoutOutOfRange`, `DrainIncomplete` with counts and failure classes,
    no record contents) instead of formatted strings.
  - `aster_forge_mail`: `mail_outbox_component` takes a drain future of `Result<(), PhaseError>`.

  Product adoption: every phase closure drops `.map_err(|e| e.to_string())` and returns its
  error with `?` (`store.flush().await?; Ok(())`). Tests that compared statuses or runtime errors
  with `assert_eq!` match the variant and check `status.error()` or `source()`, and log
  `AsterRuntimeError` as `error = &e as &dyn std::error::Error` to keep the phase's cause.
- **Forge table and index names are checked at compile time (breaking, follow-up of #287)** —
  `aster_forge_db_migration::ForgeTableName::new` and `ForgeIndex::new` are `const fn`s that
  assert the Forge prefix (`aster_forge_`, `idx_aster_forge_`) and PostgreSQL's 63-byte limit
  (a table counting its `<table>_pkey`, so at most 58 bytes; an index has at least one column,
  each within 63 bytes). `CreateForgeTable::new` and `AddForgeColumns::new` take a
  `ForgeTableName` and a `&'static [ForgeIndex]` instead of `&str` and an index function, so a
  bad name in an entry's `const ENTRY` is a compile error, and `AddForgeColumns::new` refuses a
  unique index the same way. `AddedIndex`, `CreateForgeTable::index_statements` and
  `ddl::index` are removed, with no aliases; `CreateForgeTable::indexes()` and
  `index_statement(&ForgeIndex)` match `AddForgeColumns`. `test_support::assert_forge_identifiers`
  now checks only what the builders produce at run time: column names, `<table>_<column>_seq`,
  `<table>_<column>_key`, and inline indexes and foreign keys. Migration for a domain entry:
  `CreateForgeTable::new(NAME, ForgeTableName::new(names::TABLE), create, &[ForgeIndex::new(
  names::X_INDEX, &[names::X]).unique(), ...])`, and delete its `fn indexes()`. The DDL every
  entry creates is unchanged.

- **`aster_forge_xml::Error` is renamed `XmlError` (breaking, #307)** — the variants
  (`Safety`, `InvalidXml`, `InvalidData`, `Io`) and their behaviour are unchanged, with no alias.
  Products replace `aster_forge_xml::Error` (and imports such as `Error as XmlError`) with
  `aster_forge_xml::XmlError`. The workspace now denies `clippy::error_impl_error`, so no Forge
  error type is named `Error` again.
- **Config, utils, api and tasks errors are typed, without message strings (breaking, #307)** —
  these crates built errors from `format!` text (about 90 sites), echoed refused values (URLs,
  numbers, origins, trusted proxy entries) into `Display`, printed sources twice, and products
  had to parse the text. `Display` is now fixed text naming the key, field or label and the rule
  broken, never the value; a wrapped cause is a typed `source()`. No error or problem enum in
  these crates is `#[non_exhaustive]` any more (`GeneratedSecretsError`, `SystemConfigStoreError`,
  `ScheduledTaskImportError`, `ScheduledTaskNameError`, `ScheduledTaskFieldProblem`,
  `ScheduledTaskStoreError`, `IdempotencyKeyError`, `TimestampProblem`): match them exhaustively.
  - `ConfigCoreError`: `InvalidValue(String)` → `InvalidValue { key, problem: ConfigValueProblem }`
    for Forge's value rules (positive integer, range, boolean, finite number, JSON string array
    with the JSON position or the offending item's index and type, single or set enum
    selection); new `InvalidStorageValue { value_type, problem }` where no key is known
    (`validate_storage_value`, `ConfigValue::to_storage_for_type`, `ConfigValue::from_storage`;
    the registry reports the same refusal as `InvalidValue` with the key); new `RejectedValue {
    key, source }` for a product normalizer's or dependency validator's own error, built with
    `ConfigCoreError::rejected_value(key, error)`; `UnknownKey(String)` → `UnknownKey { key }`
    (not in `Display`: it comes from the request); new `InvalidDefinition { key, problem:
    ConfigDefinitionProblem }` for registry wiring (`EmptyKey`, `DuplicateKey`,
    `UnknownCategory`); new `InvalidSetting { field, problem: ConfigSettingProblem }` for Forge's
    static settings (`config_sync.*`, `cache.*`, `observability.*`); new `InvalidSection {
    section, source }` for a section refused with its own error, built with
    `ConfigCoreError::invalid_section(section, error)` — the `database` bridge wraps
    `aster_forge_db::DbError` and the `logging` bridge `LoggingConfigError` as the source instead
    of their text, and `TaskConsumerConfig` wraps `TaskCoreError`; new `Load(LoaderError)` for
    the `load_config` loader's error, with fixed `Display` ("loading the configuration failed")
    and no `source()`, because a TOML or `config` parse error quotes the refused line, secrets
    included — `LoaderError`'s `Debug` shows only the error's Rust type, and the new
    `ConfigCoreError::operator_detail()` returns the shared `aster_forge_utils::error::OperatorDetail` (revealing the held loader error), whose `Display` is the full
    text with every cause (the loader's line, column and reason), for the operator at startup
    only, never for a client or any user-facing surface; `Store(String)` → `Store(source)`, built with
    `ConfigCoreError::store(error)`; `Json(serde_json::Error)` → `Json(JsonCodecError)` (below)
    and no longer prints its source. The boxed sources are
    `BoxedError` (`Box<dyn Error + Send + Sync>`), so products `downcast_ref` their own error
    back. `ConfigCoreError::invalid_value(message)` is removed, and `store(...)` takes a typed
    error instead of text. `load_config`'s loader error must be `Error + Send + Sync + 'static`
    (was `Display`). `parse_single_string_enum_selection`'s `allowed_values` and the enum-set
    helpers' `item_name` are `&'static str`.
  - `GeneratedSecretsError`: `Io` and `DirectorySync` no longer print their `io::Error` source;
    `InvalidToml { position: String }` → `InvalidToml { span: Option<Range<usize>> }` (the
    `Display` still names the byte range).
  - `UtilsError`: `InvalidValue(String)` and `NumericConversion(String)` → `InvalidUrl { field,
    problem: UrlProblem }`, `InvalidNumber { field, problem: NumberProblem }`,
    `PathOutsideBaseDir`, `UniqueUuidExhausted { field, attempts }` and `ReverseDns(#[from]
    ReverseDnsError)` (a source); `UtilsError::invalid_value` and `numeric_conversion` are
    removed. The label parameters of the `numbers`, `url` and `id::with_unique_uuid` /
    `new_best_effort_uuid` helpers are `field: &'static str`. `url::parse_absolute_url` is
    removed: it duplicated `url::parse_url`. `TrustedProxyError::{InvalidNetwork,
    InvalidAddress}` drop the `entry` field and no longer echo the entry; the position names it.
  - `ApiError` is an enum: `ApiError::InvalidCursor { cursor, problem: CursorProblem }`
    (`Incomplete { components }`, `IdNotPositive`, `Empty { component }`), and the cursor
    helpers' `value_name` is `cursor: &'static str`; `ApiError::new` and `message()` are removed.
    `load_offset_page` is generic over the fetch callback's error type and returns it unchanged.
  - New `aster_forge_utils::json::JsonCodecError` (R4): `serde_json`'s messages quote the data
    they refuse (`invalid type: string "…"`), so a payload or broker message leaked through
    `Display`, `Debug` or a chain renderer. The newtype's `Display` and `Debug` show only the
    direction (`encode`/`decode`), `serde_json`'s category (syntax, data, end-of-input, I/O) and
    the line and column; it has no `source()`, and `serde_error()` returns the raw error, never
    to be logged. Tasks and config wrap every `serde_json::Error` they keep as a source in it.
  - `TaskCoreError` no longer derives `Clone`, `PartialEq` or `Eq`: `Codec(String)` → `Codec {
    step: TaskCodecStep, kind, task_id, source: JsonCodecError }` (the stored payload's values
    stay out of every rendered form); `Io(String)` → `Io { operation, source:
    io::Error }`; `InvalidValue(String)` → `KindMismatch { task_id, kind }`,
    `ProcessingTokenOverflow { task_id }`, `ClaimOverCapacity { claimed, max_claim }`,
    `InvalidClaim { task_id }`, `UnknownStep { key }` and `ShutdownBudgetTooLong { max_hours }`;
    `TaskCoreError::codec`, `invalid_value` and `io` are removed.
    `ScheduledTaskImportError::InvalidTaskName` keeps `task_id` as a field but no longer prints it.

  Product adoption (Drive and Yggdrasil): print `error.operator_detail()` (stderr or the
  startup log) when `load_config` fails at startup instead of `{error}`, and never map a
  `ConfigCoreError` into a client response through it; rewrite the `From<ConfigCoreError>` mapping arms
  (`InvalidValue { problem, .. }` and `InvalidStorageValue` → validation, `RejectedValue` →
  downcast the source to the product error, `UnknownKey { key }`, `Store(_)`, plus the new
  variants) and the `From<TaskCoreError>` arms (`Codec(_) | InvalidValue(_) | Io(_)` → the new
  variants); replace `ConfigCoreError::invalid_value(error.message())` in normalizers and
  sections with `rejected_value(key, error)` / `invalid_section(section, error)` (Drive 10
  sites, Yggdrasil 11) and `ConfigCoreError::store(error.to_string())` with `store(error)`
  (Drive 5, Yggdrasil 1); Drive's `UtilsError::numeric_conversion(format!(…))` uses
  `numbers::usize_to_u32`; code that matched `TaskCoreError::Codec` or `ConfigCoreError::Json`
  and read the `serde_json::Error` now gets a `JsonCodecError` (its `category()`, `line()` and
  `column()`; `serde_error()` only where the product's redaction policy allows), and anything
  that logged their text no longer sees payload values; labels passed through a runtime `&str` (Drive's upload plan
  `context`, archive scan `value_name`) become `&'static str`; Drive deletes its own
  `api::pagination::load_offset_page` copy for Forge's generic one; Yggdrasil's task tests build
  typed `TaskCoreError` variants instead of `InvalidValue`/`Codec`/`Io` text. Wildcard arms over
  the formerly `#[non_exhaustive]` enums become unreachable and can go.
- **One convention for Forge error types (#307)** — the root `AGENTS.md` section "Error types"
  defines R1–R8: fixed lowercase `Display` text without input or driver text, typed sources that
  `Display` does not repeat, no message `String` fields, raw driver and provider errors only
  behind a redacting newtype with a never-log accessor, one fact-stating classifier per crate,
  errors logged as `&dyn Error`, no `#[non_exhaustive]` on error enums before 1.0, and boxed
  runtime phase errors. Rust CI's "Format and workspace policies" job runs the new
  `scripts/ci/check-error-types.py` for R2, R3, R4, R6 and R7 with no exceptions (the 154
  violations it started with are fixed). It also fails a `.operator_detail()` call outside the
  startup paths it lists (the service template's entrypoint and migration report) and outside an
  `operator_detail` accessor (R4). `clippy.toml` disallows `anyhow::Error` and `eyre::Report` in
  Forge crates. No API changes beyond the `XmlError` rename; products are not affected by the
  guard.
- **The last message strings and `#[non_exhaustive]` error enums are gone (breaking, #307)** —
  - `aster_forge_mail::MailConfigError` was a message string (`new(message)`, `message()`), which
    named Drive's and Yggdrasil's config keys and printed the email validator's text. It is now
    `MailConfigError { field: MailConfigField, problem: MailConfigProblem }` (`Copy`): the field
    is the normalizer's setting (`SmtpHost`, `SmtpPort`, `FromAddress`, `FromName`, `Security`,
    `TemplateSubject`, `TemplateBody`, `as_str()` gives the snake-case label), the problem is
    `Empty`, `ContainsWhitespace`, `MultipleLines`, `TooLong { max_bytes }`, `NotAPort`,
    `NotABoolean` or `InvalidEmail(ValidationErrorKind)`. `Display` is
    "invalid mail setting <field>: <rule>". `normalize_mail_template_subject_config_value` and
    `normalize_mail_template_body_config_value` drop their `key` parameter: the product attaches
    the error to its key (`ConfigCoreError::rejected_value(key, error)`). New
    `MAIL_FROM_NAME_MAX_LEN` (128 bytes; the limit counted bytes before too).
  - `aster_forge_cache::bloom::BloomError::InvalidConfiguration(String)` is replaced by
    `InvalidFalsePositiveRate` and `SeedUnavailable`. A false-positive rate outside (0, 1) or NaN
    used to panic inside `bloomfilter`; it is now refused with `InvalidFalsePositiveRate`.
  - `aster_forge_runtime::RuntimeTempDirError::InvalidScope { scope: String }` →
    `InvalidScope { problem: RuntimeTempScopeProblem }` (`Empty`, `InvalidCharacter`); the
    refused scope is no longer echoed. `RuntimeComponentGraphError::Cycle { cycle: String }` →
    `Cycle { cycle: Vec<&'static str> }`, the component names in order (same `Display`).
  - `aster_forge_db_migration::ForgeMigrationsAssemblyError::DuplicateEntry(String)` →
    `DuplicateEntry { domain, entry }`, like `InvalidEntryName`.
  - `aster_forge_db::testing::interleave::InterleaveError::TaskPanicked` drops `message`: the panic hook
    already prints the message and location, as `aster_forge_runtime::PhasePanicked` does.
  - No longer `#[non_exhaustive]` (R7): `AuditRecordError`, `AuditLogFieldProblem`,
    `AuditLogStoreError`, `GcraLimitError`, `GcraError`, `InterleaveError`,
    `aster_forge_db::lock::StampError`, `HttpClientBuildError`, `MailOutboxFieldProblem`,
    `MailSendTimeoutError` and `MailOutboxStoreError`: match them exhaustively.
  - `dispatch_mail_outbox` logs the product's deliver error at debug level with its whole chain,
    each link escaped as a string literal, instead of only its escaped `Display` (R6; the
    product's text could otherwise forge log records).

  Product adoption: Drive and Yggdrasil call the template normalizers without `key` and map
  `MailConfigError` by its field and problem (or wrap it with `rejected_value(key, error)`)
  instead of its text. No other changed type is used by Drive, Yggdrasil or ACME; Drive's
  `create_runtime_temp_dir_guard` call needs no change.
- **Domain helpers move to the crates that own them; cross-crate forwarders removed (breaking,
  #183)** — no behaviour change, only paths. Removed, with their replacements:
  - `aster_forge_utils::paths::temp_file_path(temp_dir, name)` →
    `aster_forge_utils::paths::join_path(temp_dir, name)`: it was a one-line alias.
  - `aster_forge_utils::paths::render_runtime_relative_path` is no longer public (it is
    `pub(crate)`, used only by `resolve_config_relative_path`); no replacement is needed.
  - `aster_forge_utils::paths::upload_temp_dir`, `upload_chunk_path` and
    `upload_assembled_path`: removed without replacement. They encoded one product's
    multipart-upload layout; the product builds it with `aster_forge_utils::paths::join_path`.
  - `aster_forge_utils::paths::task_temp_dir(temp_root, task_id)` →
    `aster_forge_tasks::task_temp_dir(temp_root, task_id)`, and
    `aster_forge_utils::paths::task_token_temp_dir(temp_root, task_id, processing_token)` →
    `aster_forge_tasks::task_token_temp_dir(temp_root, lease: TaskLease)`. The task temp layout
    now lives next to the prepare/cleanup helpers in `aster_forge_tasks`.
  - `aster_forge_tasks::cleanup_temp_dir` → `aster_forge_utils::fs::cleanup_temp_dir`, and
    `aster_forge_tasks::cleanup_runtime_temp_root` →
    `aster_forge_utils::fs::cleanup_runtime_temp_root`.
  - `aster_forge_mail::escape_html` (`template::escape_html`) →
    `aster_forge_utils::html::escape_html`.
  - The module `aster_forge_config::avatar` is removed: `DEFAULT_GRAVATAR_BASE_URL`,
    `normalize_gravatar_base_url_config_value` and `gravatar_base_url_or_default` →
    `aster_forge_utils::avatar::{DEFAULT_GRAVATAR_BASE_URL,
    normalize_gravatar_base_url_config_value, gravatar_base_url_or_default}`.
    `normalize_gravatar_base_url_config_value` now returns `UtilsError::InvalidValue` (same
    message) instead of `ConfigCoreError::InvalidValue`; the product maps it where it registers
    its config key, as it already does for
    `aster_forge_utils::url::normalize_public_site_origins_config_value`.
- **No direct system clock reads: `Clock` in tasks, runtime, config and audit, and a clippy ban
  on `Utc::now`, `Local::now` and `SystemTime::now` (breaking, #273)** — tasks, runtime and
  config still read the system clock directly, and a few unique names came from it:
  `Utc::now()` panics on a clock before 1970, carries nanoseconds that `SQLite` stores and the
  other backends drop, and can't be injected. Every
  reading now goes through `aster_forge_utils::time::Clock` (#219): stores read the `StoreClock`
  of their `ForgeReady` (#286), services take the product's clock at their boundary, tests use
  `ManualClock`. Breaking signatures:
  - `aster_forge_runtime`: `RuntimeLeaseStore` takes no time; the store reads its own clock.
    `RuntimeLeaseClaim` is `{ lease_id, owner_id, ttl: Duration }` (`now` and `expires_at`
    removed), `renew(&fence, ttl: Duration)`, `release(&fence)`. New
    `runtime_lease_expires_at(now, ttl)`: `now + ttl` with the TTL rounded up to whole
    microseconds (a positive TTL never expires at the reading itself), held at `LATEST_STORABLE`
    (it was `DateTime::MAX_UTC`, which no backend stores). `RuntimeLeaseDbStore` reads its
    `StoreClock` once per write, before its one statement (`WaitBound::RowLocksOf` a fenced
    transaction), and returns `RuntimeLeaseStoreError::Clock` from any method for an
    unstorable reading. The supervisor reads no wall clock.
  - `aster_forge_tasks`, scheduled tasks: `ScheduledTaskCatalogEntry::first_run_at`,
    `ScheduledTaskClaimRequest::now` and `ScheduledTaskClaimRenewal::now` are removed and
    `ScheduledTaskStore::release_scheduled_task_claim(&claim)` loses `now`: the store reads its
    own clock (a new catalog row is due at the store's reading). `ScheduledTaskDbStore` reads its
    `StoreClock` (new `ScheduledTaskStoreError::Clock`), rounds a claim TTL up to whole
    microseconds (a sub-microsecond TTL no longer yields a claim that has already expired), and
    a claim expiring after `LATEST_STORABLE` is `ClaimExpiryOverflow`. `ScheduledPeriodicTask` gains
    `clock: Arc<dyn Clock>` and `LeasedScheduledRuntimeConfig::new` takes
    `clock: Arc<dyn Clock>` after `schedule_store`: it dates each body's start and finish (the
    outcome hook's times, the completion's `finished_at` and `next_run_at`).
  - `aster_forge_tasks`, other services: `PeriodicTask` gains `clock: Arc<dyn Clock>`;
    `ClaimedTaskExecutionConfig` gains `clock: Arc<dyn Clock>` (heartbeats, retry times,
    permanent failures) and is `Clone` with a hand-written `Debug`, no longer `Copy`;
    `claim_due_for_lane(.., clock: &dyn Clock)`, `run_recorded_task_iteration(.., clock: &dyn
    Clock)`, `run_task_heartbeat_loop(.., clock: Arc<dyn Clock>)`,
    `spawn_task_heartbeat_with_interval(.., clock: Arc<dyn Clock>)`, and the step helpers
    `initial_task_steps_from_specs`, `set_task_step_active`, `set_task_step_succeeded`,
    `set_task_step_skipped` and `mark_active_step_failed` take a trailing `clock: &dyn Clock`.
  - `aster_forge_config`: `SystemConfigStore::ensure_system_value_if_missing` inserts with
    `insert_locked` in its own transaction and dates the row after the insert, like every other
    inserted row (#286); a failed stamp is `SystemConfigStoreError::AfterInsert` and rolls back.
  - `aster_forge_audit`: no API change; `created_at` stays the product's, read from its clock.
  - Unique names no longer come from the clock: the generated-secrets temporary file, the
    `aster_forge_test` temporary directory and the `WebDAV` multipart boundary carry a random
    UUID. The OTLP exporter's `last_success_unix_seconds` reads `SystemClock`. The panic hook's
    default timestamp keeps `SystemTime::now` under `#[expect]` (products inject theirs with
    `PanicHookConfig::with_timestamp`).
  - `clippy.toml`: the shared aster-automation contract (AsterCommunity/aster-automation#28)
    adds `chrono::Utc::now`, `chrono::Local::now` and `std::time::SystemTime::now`, gated on
    `aster_forge_utils` `0.1.0-beta.1`. In Forge only `SystemClock::now` (and the test that
    compares it with the system clock) and the panic hook's default timestamp opt out.
  - Migration for products: pass the clock you set with `ForgeReady::with_clock` to the task
    services above; drop `now`/`expires_at`/`first_run_at` from the lease and scheduled task
    requests; a custom `RuntimeLeaseStore` or `ScheduledTaskStore` reads its own clock and dates
    a lease with `runtime_lease_expires_at`. Products get the clippy entries through the sync
    once they lock `aster_forge_utils >= 0.1.0-beta.1` (AsterDrive#823, AsterYggdrasil#145,
    AsterACME#69).
- **Database backends are selected per feature (breaking, #293, RFC 0003 "Database
  backends")** — `aster_forge_db` and `aster_forge_db_migration` have one feature per backend,
  `sqlite`, `postgres` and `mysql` (MySQL only; MariaDB stays unsupported), all three in
  `default` next to `rustls-aws-lc-rs`; a build compiles only the drivers it selects. A product
  selects them once: on `aster_forge_db_migration` if it depends on it (it forwards them to
  `aster_forge_db` and to sea-orm-migration), otherwise on `aster_forge_db`. A backend selected on
  `aster_forge_db` but not on `aster_forge_db_migration` fails the build with an error naming the
  feature (`aster_forge_db` now declares `links = "aster_forge_db"`, whose metadata
  `aster_forge_db_migration`'s new build script reads). No backend still builds; a URL naming a
  backend the build lacks fails `DatabaseConfig::validate` (configuration load), `resolve` and
  `Database::open` before any connection with the new non-retryable
  `DbError::BackendNotCompiled { backend, feature }`. The TLS features reach sqlx only through
  `postgres` or `mysql`, so a SQLite-only build compiles no database TLS; `native-tls` now enables
  sqlx's `tls-native-tls` directly instead of sea-orm's `runtime-tokio-native-tls` (the same sqlx
  feature). `database-container-tests` implies `postgres` and `mysql`. `database_error_kind` is
  `#[must_use]`. The workspace `sea-orm` and `sea-orm-migration` entries carry no driver feature,
  domain crates select backends only in their dev-dependencies, and
  `check-db-tls-selection.py` / `check-db-runtime-isolation.py` enforce both. Measured on a
  one-query program: 7.36 MB with all three backends, 3.16 MB with SQLite alone, 4.73 MB with
  PostgreSQL and rustls. Known upstream limitation, not patched: sea-orm-migration 2.0.4 enables
  sea-orm's default features (14 extra crates, +0.18 to 0.39 MB per binary). Migration: a
  product that depends on both crates with their defaults needs no change for the backends.
  Remove `sqlx-mysql`, `sqlx-postgres` and `sqlx-sqlite` from your own sea-orm and
  sea-orm-migration features (AsterDrive, AsterYggdrasil and the service template had them) and
  select the backends on `aster_forge_db_migration` (or on `aster_forge_db` without it). A
  product that depends on `aster_forge_db_migration` with `default-features = false` must name
  its backends there, or every URL fails with `BackendNotCompiled`; one that selects backends on
  `aster_forge_db` (its defaults included) while depending on `aster_forge_db_migration` without
  them gets the build error above.
- **SQLite takes sea-orm's `RETURNING` path in every build (breaking, #293)** — `aster_forge_db`'s
  `sqlite` feature enables sea-orm's `sqlite-use-returning-for-3_35` itself. On SQLite, `Insert::exec` runs one
  `INSERT … RETURNING` and `ActiveModel::update` one `UPDATE … RETURNING`, and connecting refuses
  a SQLite older than 3.35 (the bundled libsqlite3 is newer). Every build with
  `aster_forge_db_migration` already had it, through sea-orm-migration's dependency on sea-orm's
  default features; a build of `aster_forge_db` without migrations (its own tests, runtime-only
  consumers of a domain `store`) now takes the same path. Results are unchanged (a conflicting
  insert is still `RecordNotInserted`, an update of a missing row fails as before); the update
  returns the row as the statement wrote it, without later changes an `AFTER UPDATE` trigger
  makes. Migration: none.
- **An invalid `trusted_proxies` entry refuses startup (breaking, #296)** — an entry that was
  neither an IP address nor a CIDR network used to be skipped after a warning, and the service
  started without that proxy in its trusted set, so every client behind it resolved to the
  proxy's address (one rate-limit bucket, one audit IP). `aster_forge_utils::net` now holds the
  validated list `TrustedProxies`: `TrustedProxies::parse(&entries)` refuses the whole list at
  the first empty or invalid entry with the new `TrustedProxyError`
  (`Empty`, `InvalidNetwork`, `InvalidAddress`, each with the entry's position from 1 and its
  text), and with the `serde` feature it deserializes from a list of strings, so a product whose
  configuration field is `TrustedProxies` fails at configuration load. `contains(ip)` replaces
  `is_trusted_proxy`; `parse_trusted_proxies` and `is_trusted_proxy` are removed, and
  `real_ip_from_forwarded_for` takes `&TrustedProxies`. In `aster_forge_middleware` every
  trusted-proxy entry point takes the parsed list and the raw-string variants are gone: Actix
  `TrustedProxyIpKeyExtractor::new(TrustedProxies)` (`from_trusted` removed),
  `build_ip_rate_limit_config{,_with_rejection_response}(limit, TrustedProxies, ..)`,
  `client_ip::real_ip_from_headers(headers, peer, &TrustedProxies)` (`real_ip_from_trusted_headers`
  removed, in both Actix and Axum), Axum `client_ip(request, &TrustedProxies)` and
  `IpRateLimitConfig::{new, with_clock}(.., TrustedProxies, ..)`. Migration: declare the
  configuration field as `TrustedProxies` (enable `aster_forge_utils/serde`), or call
  `TrustedProxies::parse` once at startup and fail on its error; pass the list where the
  `&[String]` or `Vec<IpNet>` went.
- **Store clocks read only after a lock: lock witnesses and `StoreClock` (breaking, #286, #256)**
  — a store method that locks a row and then checks time (an expiry, a cooldown, a claim
  deadline) must read the clock after the lock ("D1"), or a wait for the lock is missing from the
  reading. That was a convention, and it slipped three times; it is now in the types, in
  `aster_forge_db`:
  - `lock::LockingSelect::one_for_update` / `all_for_update` take `&impl InTransaction` (a pool
    no longer compiles, #256) and return lock witnesses that borrow the transaction:
    `LockedOne::{Found(Locked<'t, M>), Absent}` and `Vec<Locked<'t, M>>` (`row()`,
    `into_row()`). `Absent` is no witness (`FOR UPDATE` that matches nothing locks nothing on
    `PostgreSQL`). New: `lock::insert_locked(txn, row) -> Option<Inserted<'t, E>>` (`None`: a
    unique key was taken, nothing written, the transaction goes on), whose
    `Inserted::stamp(&clock, [(column, offset); N])` is the one clock read for an inserted row,
    written in the transaction the witness keeps (no transaction to pass, so never a same-key row
    elsewhere), and fails with its own `lock::StampError` ("a row was written: roll back";
    `RowGone` when the transaction deleted or rekeyed the row first); `lock::ensure_locked`
    (an upsert placeholder that changes no existing row, then the row read under its lock, as
    `Locked`; a placeholder that takes another unique key is refused on every backend);
    `lock::touch_one_for_update` (locks with a no-op `UPDATE` on `SQLite`, also in a `DEFERRED`
    transaction). `Locked` implements the sealed `lock::Held`.
  - `clock::StoreClock` is the only clock a store holds: `now(&held)` needs a `Held` witness,
    `now_unlocked(WaitBound)` names what an unlocked reading may wait for
    (`WaitBound::NoLock`, `RowLocksOf("…")`); both return the stored form
    (`Result<DateTime<Utc>, TimestampProblem>`). It has no public constructor, no `Deref` and no
    accessor for the clock inside: a reading moved above its lock no longer compiles.
  - Stores get it once: `ForgeReady` carries the product's clock (`SystemClock` unless
    `ForgeReady::with_clock(Arc<dyn Clock>)` sets another; `ForgeReady` is now `Clone`), and
    `Verified::into_parts()` returns `(DatabaseConnection, StoreClock)`;
    `Verified::into_connection` is removed. Test support: `clock::LockAwareClock` (feature
    `test-support`) for lock-wait interleavings.
  - The per-call clock parameters are removed: `MfaStore::{stage_totp_in, confirm_totp_in,
    verify_totp_in, replace_recovery_codes_in, use_recovery_code_in, adopt_totp_secret_in}`,
    `VerificationTokenStore::{issue_link_in, issue_code_in, find_link, consume_link_in,
    consume_code_in, find_pending, revoke_in, delete_expired}`,
    `CooldownStore::{try_start_in, delete_expired}`, `MailOutboxStore::dispatch_due` and
    `RuntimeLeaseDbStore::current_holder` (which loses `now`). New errors:
    `SystemConfigStoreError::{Clock, AfterInsert}`, `ExternalAuthStoreError::AfterInsert`,
    `RuntimeLeaseStoreError::Clock`.
  - Fixed reads before an insert: `SystemConfigStore::upsert_in` / `upsert` dated a new key's row
    before its insert, and `ensure_defaults` dated every seed with one reading before its loop, so
    a row whose insert waited for another transaction was dated before the wait; MFA's first
    enrolment (no factor row yet) read the clock before inserting the row. MFA writes that need
    the time and find no factor row now lock an empty one (no secret, no enrolment), so an account
    that only ever had recovery codes has one, and `MfaRemoval::totp_factor` reports whether a
    secret or a staged enrolment was removed. For the same reason `adopt_totp_secret_in` refuses
    a `last_used_step` after the current window with the new
    `MfaStoreError::AdoptedStepAfterTheWindow`, returned after that lock (roll back; committed
    anyway, only the empty row stays), instead of `InvalidEntry { AdoptedLastUsedStep,
    AfterTheWindow }`; `MfaField::AdoptedLastUsedStep` and `MfaFieldProblem::AfterTheWindow` are
    removed, and `InvalidEntry` still means nothing was written.
  - Migration for products: start stores from the `ForgeReady` as before (add
    `.with_clock(clock)` where tests inject one), and drop the clock argument from the calls
    above; repository code that called `one_for_update` / `all_for_update` on a generic
    `C: ConnectionTrait` takes `&impl InTransaction` and matches `LockedOne` (AsterDrive's
    repositories). A `ForgeStore` implementation calls `proof.into_parts()`.

- **Cloud files: `IdempotencyKey` is renamed `RemoteIdempotencyKey` (breaking, #281)** —
  `aster_forge_cloud_files_core::IdempotencyKey` is removed, with no alias, in favour of
  `RemoteIdempotencyKey`, next to `RemoteReconciliationKey`. Its rules are unchanged: any
  non-empty string, kept exactly as given, in the remote backend's format; it is never stored in a
  Forge-owned table. The rename separates it from `aster_forge_utils::idempotency_key::IdempotencyKey`
  (#236), the key of Forge-owned tables, so a product that uses cloud files and the mail outbox or
  audit no longer has two types of the same name. The accessors follow:
  `MutationIntent::remote_idempotency_key()` and `ContentUploadIntent::remote_idempotency_key()`
  replace `idempotency_key()`, and the constructors' parameter is `remote_idempotency_key`. The
  empty-value error names the field `"remote idempotency key"`. The Linux example memory cloud
  drive writes the key as `remote_idempotency_key` in its `writeback.json` and `remote.json`, so
  its state directories from earlier builds don't load. Migration: rename the type and the
  accessor calls; backends that read the key are unchanged otherwise.
- **The runtime lease fence check is a store method; `current_holder` added (breaking, #280)** —
  `aster_forge_runtime::check_runtime_lease_fence(txn, &fence)` is removed, with no alias, in
  favour of `RuntimeLeaseDbStore::check_fence_in(&self, txn: &impl InTransaction, &fence)`; it
  was the last public free function over `aster_forge_runtime_leases` (#172 D10b). Semantics are
  unchanged: `SELECT ... FOR UPDATE` on the lease row in the caller's transaction (the writer
  lock from `BEGIN IMMEDIATE` on `SQLite`), owner and generation must both match, expiry is not
  checked, `RuntimeLeaseFenceError::Superseded { held, current }` otherwise. It is an inherent
  method, not part of the backend-neutral `RuntimeLeaseStore` trait, because the transaction type
  belongs to `aster_forge_db`. New: `RuntimeLeaseDbStore::current_holder(lease_id)` returns
  who holds the lease now, by the store's clock (#286), as `Option<RuntimeLeaseOwner>`: `None`
  without a row, and `None` once `expires_at <= now` (the takeover boundary, so also for a
  released lease), otherwise the
  stored owner, generation and expiry. It is a plain read on the store's pool: no lock, no wait
  for a guarded transaction, not a fence. `RuntimeLeaseOwner` gains `generation` (the
  acquisition's generation), which standby results now carry too. Migration: call
  `lease_store.check_fence_in(txn, &fence)` on the store built at startup; custom
  `RuntimeLeaseStore` implementations set `generation` when they report a standby owner; products
  that read the lease table to find the holder (AsterDrive's tunnel owner directory,
  AsterDrive#817) call `current_holder` instead.
- **`aster_forge_db_migration::run_migrator_with_lock` is removed (breaking)** — it ran one
  migrator under the migration lock without the Forge migrations and without returning the
  `ForgeReady` proof, a near-duplicate of `run_product_migrations` that let a product skip both.
  Products migrate through `run_product_migrations`. The advanced path that coordinates its own
  migrations calls `with_migration_lock` with a callback that runs the Forge migrations first.
- **`aster_forge_db` rejects unsupported database URL schemes at validation (breaking, #278)** —
  `DatabaseConfig::validate`, `DatabaseConfigInput::validate` (so `aster_forge_config`'s
  configuration load) and `resolve`, and therefore `Database::open`, accept only `sqlite:`,
  `postgres://`, `postgresql://` and `mysql://` URLs (scheme case-insensitive). Anything else,
  including `mariadb://` (MariaDB is not supported, #174), fails before any connection with the
  new non-retryable `DbError::UnsupportedUrlScheme { scheme }`, whose message names the supported
  schemes; `scheme` is `None` when the URL has no `scheme://` prefix. Such URLs previously reached
  SeaORM, which has no driver for them, and failed as a retryable connection error on every
  attempt. `mariadb://` no longer counts as a URL that requires TLS. Migration: use a `mysql://`
  URL.
- **GCRA `retry_after` is at most one period (#219)** — a wall clock that stepped back (or a
  stored TAT from a clock that ran ahead) still limits the bucket, but
  `GcraDecision::Limited::retry_after` is clamped to the period, in the memory backend and the
  Redis script alike, instead of growing by the step.
- **Task retries never panic on the product's delay (#219)** — the automatic retry time is
  `now + retry_delay_secs` computed with checked arithmetic: a negative delay retries at once and
  a delay past chrono's range saturates, instead of panicking inside chrono's `+`.
- **`SQLite` write transactions begin `IMMEDIATE` (behaviour change)** —
  `aster_forge_db::transaction::begin`, and so `with_transaction`, `with_transaction_retry`,
  `with_effects` and `with_effects_retry`, start every top-level `SQLite` transaction with
  `BEGIN IMMEDIATE`: it takes the database's writer lock at BEGIN and holds it to the end. A
  deferred transaction that read and then wrote after another writer (a second pool or process on
  the same file) had committed failed with `SQLITE_BUSY_SNAPSHOT`, without a busy wait; now the
  second writer waits at its own BEGIN for up to the busy timeout (15 s on Forge connections) and
  fails there as `DatabaseErrorKind::LockTimeout` if the lock stays held. Within one process
  nothing changes in practice, since Forge's `SQLite` writer pool already has one connection.
  Behaviour change: a `with_transaction` that only reads now holds the writer lock until it ends
  (read through `with_read_snapshot`, which is unchanged and takes no writer lock), and a write
  transaction on the read-only `SQLite` reader handle fails at BEGIN. `PostgreSQL` and `MySQL`
  ignore the mode; nested calls are still savepoints. On `SQLite`,
  `RuntimeLeaseDbStore::check_fence_in` now holds off a takeover from another process until the guarded
  transaction ends, as `FOR UPDATE` does on the other backends.
- **`InTransaction`: one parameter type for every `_in` method (breaking)** —
  `aster_forge_db::transaction::InTransaction` is a sealed `ConnectionTrait` implemented for
  `sea_orm::DatabaseTransaction` and the new `TransactionRef<'t>`, which lends a transaction for
  statements only (no savepoint, commit, rollback or access to the raw transaction). A pool or
  `DatabaseConnection` does not implement it, so an `_in` call outside a transaction does not
  compile. `AuditLogStore::create_in` / `create_many_in`, `MailOutboxStore::create_in` and
  `aster_forge_runtime::RuntimeLeaseDbStore::check_fence_in` take `txn: &impl InTransaction` instead of `&DatabaseTransaction`,
  and `aster_forge_auth`'s `AuthTxn::transaction()` returns `&TransactionRef<'t>` instead of an
  opaque `&impl ConnectionTrait`, so other domains' `_in` methods run inside
  an auth transaction. Migration: pass `&txn` for a transaction you own (`let txn =
  transaction::begin(..)`), and `txn` itself inside a `with_transaction` / `with_effects`
  callback, where it is already `&DatabaseTransaction`: `&txn` there is `&&DatabaseTransaction`,
  which the old concrete parameter accepted by deref coercion but `&impl InTransaction` does not
  (a reference to an `InTransaction` cannot be one, since sea-orm has no `ConnectionTrait` for
  references and the orphan rule forbids adding it). In an auth transaction pass
  `auth.transaction()` as is. A product
  helper that should accept both takes `&impl InTransaction`; a function pointer cannot use
  `impl Trait`, so one that named `&DatabaseTransaction` keeps that concrete type and the generic
  method is instantiated for it by inference.

- **`aster_forge_http` chooses its TLS backend at compile time (breaking, RFC 0003, #166)** —
  exactly one of `rustls-aws-lc-rs` (now the **default**), `rustls-ring` or `native-tls`
  (`native-tls-vendored` implies `native-tls`); two are a `compile_error!`, none means plaintext
  only. Removed: `TlsBackend`, `HttpClientBuilder::tls_backend`, `resolved_tls_backend`,
  `HttpClientSettings::tls_backend`, `HttpClientBuildError::TlsBackendNotChosen` and the
  provider-less `rustls` feature. `build()` names the compiled backend to reqwest. Products
  install no provider: under `rustls-ring`, reqwest's `rustls-no-provider` reads only an
  installed default and panics without one, so `build()` / `build_blocking()` first call
  `rustls::ClientConfig::builder()`, which makes rustls derive its default from its features (the
  path redis-rs takes).
  **Intermediate crates choose nothing:** `aster_forge_external_auth` and `aster_forge_metrics`
  lose their `rustls-aws-lc-rs`, `rustls-ring`, `native-tls` and `native-tls-vendored` features
  (and the default one), `MetricError::TlsBackendNotChosen` and external_auth's "both backends"
  configuration error are removed, and the workspace declares `aster_forge_http` with
  `default-features = false`. New `aster_forge_http::require_tls(what)` tells a component at
  construction whether `https` is possible in this build (`TlsNotCompiled` otherwise);
  `OtlpMetricsConfig::validate` uses it, so an `https` endpoint without a TLS backend fails at
  startup with the new `MetricError::Tls(TlsNotCompiled)` instead of at every export, and
  `ExternalAuthProviderRegistry::validate_provider_config` uses it, so a provider with an `https`
  endpoint fails there with the new `ExternalAuthError::Tls(TlsNotCompiled)` instead of at its
  first request. `check-db-tls-selection.py` now also fails an intermediate crate
  that enables an HTTP backend (directly, by forwarding, or through http's default features) or a
  rustls provider. Migration: delete every `.tls_backend(TlsBackend::…)` call (AsterACME:
  `crates/aster_acme/src/http_client.rs:21`, `crates/aster_acme_dns_http/src/lib.rs:81`); choose
  the backend on `aster_forge_http` only (`aster_forge_http = { …, features = [...] }` keeps
  `rustls-aws-lc-rs`; `default-features = false, features = ["native-tls"]` for native TLS);
  remove `rustls-*` / `native-tls*` from `aster_forge_external_auth` and `aster_forge_metrics`
  dependencies (enable them on `aster_forge_http` instead); match
  `HttpClientBuildError` as a whole (opaque since #389); add arms for `MetricError::Tls` and `ExternalAuthError::Tls`; drop any application
  provider installation (keeping it is harmless: an installed provider wins over the derived
  one). A crate of the product that depends on
  `aster_forge_http` with default features while another selects `native-tls` now fails to
  compile: set `default-features = false` there.

- **Mail outbox: no takeover while the claimant may still be sending; a stable `Message-ID`
  (breaking, #239)** — the takeover window (`processing_stale_secs`) and the SMTP send timeout
  were configured independently, so with a slow relay a second dispatcher could take over a row
  the first was still sending and both delivered it. Now the send timeout exists once and the
  sender owns it: the new validated `MailSendTimeout` (`MailSendTimeout::new(Duration)` refuses
  zero and anything past `MailSendTimeout::MAX`, one hour, with
  `MailSendTimeoutError::{Zero, TooLong}`; `MailSendTimeout::DEFAULT` is 15 s), and `MailSender`
  gains the required `fn send_timeout(&self) -> MailSendTimeout`. `SmtpMailSender::new(provider,
  timeout)` is its only constructor and `smtp_sender(provider, timeout)` takes it too;
  `MemoryMailSender` reports the default. The dispatcher takes the sender
  (`dispatch_mail_outbox(config, sender, ...)`,
  `MailOutboxStore::dispatch_due(clock, config, sender, deliver, on_sent, on_failed)`) and
  abandons a `deliver` that outlives the sender's timeout (a failed attempt,
  `mail delivery timed out after <n> ms`). `processing_stale(send_timeout)` derives the window:
  send timeout + the `mark_sent` retry delays + `MAIL_OUTBOX_TAKEOVER_MARGIN` (60 s). Each claim
  records its own deadline in the new column `claim_stale_at` (claim time + the claiming
  dispatcher's window; `MailOutboxEntry::claim_stale_at`), and a processing row is claimable
  only once that deadline has passed, so the claimant's window decides: a dispatcher with a
  one-second send timeout no longer takes over, after about a minute, a row another dispatcher
  with a one-hour timeout is still sending. A processing row imported from the legacy table has
  no deadline and is claimable at once (its dispatcher stopped before the hard cutover). The
  generic dispatcher's callbacks change with it: `list_claimable(batch_size)` and
  `try_claim(row, window)`, which records the deadline. `MailOutboxDispatchConfig` keeps no time
  value: `MailOutboxDispatchConfig::new(batch_size, drain_max_rounds, retry_policy)` is an
  infallible `const fn` again. Delivery stays at least once, and duplicates need no crash: the
  SMTP server may accept a message whose local send then fails or times out (RFC 5321
  §4.5.3.2.6), and the retry sends it again; a crash or a lost `mark_sent` after the acceptance
  lets a takeover send it again. Every message of an outbox row carries a stable `Message-ID`:
  `MailMessage` gains `idempotency_key: Option<IdempotencyKey>`, `MailMessage::message_id()`
  derives `<sha256(tag, from address, key)@from-domain>`, and `SmtpMailSender` sets it, so every
  redelivery of a row carries one id **while the from address is unchanged** (settings are read
  per send; a changed from address gives a different id); direct sends without a key set none,
  as before. Clients that collapse duplicates by `Message-ID` may show one message; that does not
  make a duplicate harmless. The id differs per full from address, so two products that send
  as the same mailbox need keys that can never coincide (a per-product key prefix). Sending
  goes through the row's delivery: `deliver` receives a `MailOutboxDelivery<R>` (`row()` to
  render from, and `send(&settings, rendered)`, which sends to the row's recipient with the
  row's key, from the settings' address and name; only the dispatcher creates one, it is not
  `Clone`, and `send` consumes it) and returns `Result<(), E>`, whose `Ok` means nothing by
  itself. The dispatcher creates a fresh slot per claim and keeps the only other handle; the
  delivery's successful `send` fills it, and that slot is the only basis of success, so no value
  a `deliver` returns or keeps can forge it: a `deliver` that returns `Ok(())` without sending is
  a failed attempt (`mail outbox delivery returned without sending the mail`). When the attempt
  ends (however `deliver` ended), the dispatcher closes the slot in the same step it reads it
  (and when the pass is cancelled or unwinds while `deliver` runs, its handle closes it on drop),
  and a delivery whose claim ended can no longer start a send: one stashed for a later row, or
  moved into a spawned task that sends after the send timeout, gets the new
  `MailDeliveryError::ClaimEnded` and sends nothing, so it neither duplicates a row already due
  again nor fills another claim's slot. A send that already started cannot be recalled: if it
  completes after the dispatcher gave up, the mail went out while the attempt counts as failed,
  and the retry sends it again. No row is marked sent unless its own mail,
  with its `Message-ID`, went out; and once `send` succeeded
  the attempt counts as sent even if `deliver` then fails or runs past the timeout, so work
  after the send never schedules a retry that sends the mail again. The sent subject reaches
  `on_sent`. `MailOutboxDispatchRow` gains the required
  `fn idempotency_key(&self) -> &IdempotencyKey`. A claim takes its time after the row lock: `try_claim` (on the
  store) locks the listed row in a transaction (`FOR UPDATE` on PostgreSQL and MySQL; `BEGIN
  IMMEDIATE` on SQLite) and reads the clock only then, so a claim delayed by a lock wait or a
  wait for a pooled connection records `processing_started_at` and `claim_stale_at` from when it
  took effect, not from before the wait, which ended the window early and let another
  dispatcher take over a row still being sent. `MailOutboxClaim` gains the required
  `window_left: Duration`, the claim's deadline minus a clock reading after the claim took
  effect (zero once passed); when it cannot cover the whole send timeout, the dispatcher does
  not start `deliver` and releases the claim unsent (a retry mark due at once with the attempt
  count unchanged, counted in `retried`; its reason is stored through the retry policy's
  error cap).
  The outbox records `claimed_by`, the `RuntimeId` of the last claimant, for operators
  (`MailOutboxEntry::claimed_by`); it is never part of a fence. `MailOutboxStore` is built with
  `connect_with(&ready, instance)` (`ForgeStore::Config = RuntimeId`). Migration: replace
  `MailOutboxDispatchConfig::new(batch, stale_secs, rounds, policy)` with
  `MailOutboxDispatchConfig::new(batch, rounds, policy)` and read
  `config.processing_stale(sender.send_timeout())` instead of the field; build the SMTP sender
  with `smtp_sender(provider, MailSendTimeout::DEFAULT)` (or `SmtpMailSender::new(provider,
  timeout)` with your own validated `MailSendTimeout`; `SmtpMailSender::with_timeout` and
  `DEFAULT_SMTP_SEND_TIMEOUT_SECS` are removed); implement `send_timeout` on your own
  `MailSender` types; pass the sender as `dispatch_due`'s third argument
  (`dispatch_due(clock, config, sender, deliver, ...)`); in `deliver`, render from
  `delivery.row()`, call `delivery.send(&settings, rendered).await?` and return `Ok(())`
  instead of calling `send_rendered_with` and returning the subject;
  `send_rendered_with(sender, settings, to, rendered)` keeps its four parameters for direct
  sends; implement `idempotency_key` for a custom `MailOutboxDispatchRow`; a custom
  `dispatch_mail_outbox` integration takes `list_claimable(batch_size)` and
  `try_claim(row, window)`, stores the claim's deadline from a clock reading taken after the row
  lock, and returns `window_left` (the deadline minus a clock reading after the claim took
  effect); add an arm for `MailDeliveryError::ClaimEnded`; set `idempotency_key` in
  `MailMessage` literals; build the store with `MailOutboxStore::connect_with(&ready, instance)`
  where `instance` is the process's `RuntimeId::generate()`, the same value the runtime lease
  uses. Tests: the send-timeout bounds, the window boundaries and saturation, a delivery
  abandoned exactly at the sender's timeout on paused time, a delivery that sent and then failed
  or ran past the timeout counted as sent (fails when the dispatcher ignores the slot), a
  `deliver` returning `Ok(())` without sending retried, never sent (fails when that counts as
  sent), a stashed delivery sent while delivering another row refused with `ClaimEnded`,
  sending nothing and marking neither row sent, a delivery moved into a spawned task that sends
  after the timeout refused and the row retried, never sent (fails when the slot is not closed),
  a delivery spawned by a pass that is then cancelled refused (fails when only a completed pass
  closes the slot),
  a claim whose window left covers the send timeout exactly delivered and one a nanosecond short
  released unsent, the pinned `Message-ID` and its header, and on SQLite, PostgreSQL and MySQL: a
  claim paused after its row lock, behind another connection's lock, while the clock moves on,
  recording its claim time and deadline from after the lock (fails when the clock is read
  before the lock); a claim whose window left falls a tick short of the send timeout after it
  committed released unsent with the attempt count unchanged, and delivered by the next pass at
  exactly the send timeout (fails without the guard); a row
  whose `deliver` did not send left for a retry with its payload; a delivery and its
  redelivery after a send the server accepted but the client saw fail carrying the row's key and
  one `Message-ID` (fails when `send` drops the key); a one-second dispatcher that cannot take
  over a one-hour claimant's row at its own window or a tick before the claimant's deadline, and
  can at it (fails when the claim records another window); a row due again exactly at its claim
  deadline; an imported processing row claimed at once; and a takeover by another instance
  overwriting `claimed_by` while the version fence alone refuses the first claim.
- **One runtime id per process (breaking, #239)** — a process had separate generated ids for
  its lease owner (`aster_forge_runtime::new_runtime_lease_owner_id()`), the leased scheduled
  task runtime (which generated its own internally) and the mail outbox's `claimed_by`. Now
  `RuntimeId::generate()` is the one generator; `aster_forge_utils::id::new_runtime_id()` and
  `aster_forge_runtime::new_runtime_lease_owner_id()` are removed. `RuntimeLeaseConfig::new(lease_id,
  owner_id: RuntimeId)`, `RuntimeLeaseClaim::owner_id: &RuntimeId` and
  `RuntimeLeaseFence::owner_id: RuntimeId` (`RuntimeLeaseOwner::owner_id` stays the stored text,
  which a row imported from the legacy table may carry in another format);
  `ScheduledTaskClaimRequest::owner_id: &RuntimeId`, `ScheduledTaskClaim::owner_id: RuntimeId`
  and `ScheduledPeriodicTask::owner_id: RuntimeId`, so `ScheduledTaskField::OwnerId` (an empty
  or too long owner id) is gone; `LeasedScheduledRuntimeConfig::new(namespace, lease_id,
  owner_id, lease_store, ...)` takes the process's id instead of generating one. Stored columns
  are unchanged. Migration: call `let instance = RuntimeId::generate();` once at startup and
  pass it (cloned) to `RuntimeLeaseConfig::new`, `LeasedScheduledRuntimeConfig::new`,
  `MailOutboxStore::connect_with` and, as text, to
  `build_config_sync_runtime_with_runtime_id`; replace `RuntimeId::parse(&owner_id)?` with that
  value; drop arms for `ScheduledTaskField::OwnerId`.
- **Audit creates are idempotent with a required key; `CursorSlice::from_overfetch` is
  infallible (breaking, #232)** — a lost response to the audit `INSERT` (a dropped connection
  after the server committed) left the caller unable to tell whether the entry was stored, and a
  retry wrote a second audit entry for one action. `AuditLogCreate` now requires
  `idempotency_key: IdempotencyKey` (`aster_forge_utils::idempotency_key`), stored in a unique
  byte-wise column, and the row stores `request_digest`, a SHA-256 over a versioned tag and every
  content field (no `created_at`), fixed at insert. `create_in` runs one
  `INSERT ... ON CONFLICT (idempotency_key) DO NOTHING` (`ON DUPLICATE KEY UPDATE id = id` on
  MySQL, never `INSERT IGNORE`) and returns `AuditLogCreateOutcome`: `Created(entry)` (built
  without a read-back, as before), or, when the key is taken, the stored row read with a locking
  read: `AlreadyPresent(entry)` when its digest equals the request's (the stored row keeps the
  first `created_at`), the new `AuditLogStoreError::IdempotencyConflict` when it differs.
  `create_many` and `create_many_in` are idempotent too: repeated keys inside the batch fold into
  one entry (or conflict when their content differs) before any write, then the entries are
  split by the new `aster_forge_db::bind_limit` (each backend's bind-parameter limit: SQLite
  32,766, PostgreSQL and MySQL 65,535; `max_bind_parameters`, `items_per_statement`) into chunks
  of one multi-row insert with the same conflict clause and one locking read of every key's
  digest, so a replay of a writer's full recovery queue (up to 4,096 records, about 45,000
  values) no longer fails on SQLite. `create_many` commits each chunk on its own: a failed chunk
  stops the batch (a conflict undoes only the failing chunk), the chunks before it stay stored,
  and the new `AuditLogBatchError { error, unconfirmed }` lists the requests left to write
  again; its `Debug`, like its `Display`, shows no values, keys or driver text. A key repeated
  with different content inside one batch refuses the whole batch before any write: separate
  such requests before a replay. The writer stays all-or-none (one transaction per writer
  chunk). `create_many_in` takes `&impl InTransaction` and runs the chunks directly in it, with
  no savepoint (a lent `TransactionRef` can't begin one): after any error but an invalid request
  or a key repeated inside the batch, rows of the batch may be in the product's transaction,
  which the product rolls back. That follows the two audit semantics decided in #272: products
  record **best-effort** through `AuditWriter` (the default; outside the business transaction,
  failures logged, retained and replayed with `create_many`, never rolling the business back),
  or **atomic** through `create_in` / `create_many_in` in the business transaction (for changes
  that must not happen without their entry), where any audit failure, an `IdempotencyConflict`
  included, rolls the business back by design. There is no third mode that writes on the
  caller's connection and swallows the error; the crate docs open with a "which entry point"
  table. **`AuditLogStore::create` is removed** (#272, one entry point per semantics): a single
  entry on the store's own connection was neither best-effort (no queue, no replay) nor atomic
  (no business transaction). Both batch calls return
  `AuditLogBatchOutcome { entries }` instead of `()`. Inside a PostgreSQL repeatable-read
  transaction whose snapshot predates the row, a retry is a retryable serialization failure
  (MySQL's repeatable read finds the row through the locking read).
  Records written again with their keys are stored once while their original row exists; a
  record whose row retention (`delete_before`) purged is created again. `IdempotencyConflict`
  is a `Permanent` write failure (`WriteFailureCause::Persistence` keeps the original
  `AuditLogStoreError`; only its `Database` variant holds a `DbError`), and the recovery file of
  `preserve_unconfirmed` is `version: 2` with each record's `idempotency_key`. `AuditLogEntry`
  gains `idempotency_key`. The two `_in` methods take `&impl InTransaction` (#255). The columns
  are in the unreleased create entry `m20261204_000001_audit_logs`; `legacy::import()` derives
  the key `legacy:<id>` (checked before any write, so a `legacy:<id>` a product row already took
  is refused with `LegacyImportError::Conflicts`) and the digest through
  `LegacyImport::derived_columns`, never altering the legacy table. **Cursor slice:**
  `AuditLogCursorSlice` is replaced by `aster_forge_api::CursorSlice<AuditLogEntry>` (same
  fields), and `CursorSlice::from_overfetch(items, total, limit)` no longer returns a `Result`:
  its conversions saturate, so the error it could return was impossible (`CursorSlice` also
  derives `PartialEq` and `Eq` now). Migration: mint `idempotency_key` once per audited event,
  before the first attempt, and reuse it for every retry of that event (an id the product keeps
  for the event, or a UUID generated with it), never a fresh value per attempt;
  `<action>:<request id>` is valid only when a request records at most one entry per action,
  and covers only retries inside that request; don't use the `legacy:` key prefix; record
  ordinary operations through `AuditWriter` and use `create_in` / `create_many_in` only for
  atomic audit, rolling the business transaction back on their errors (#272); replace
  `store.create(request)` with `AuditWriter::record(request)` for best-effort audit, or with
  `store.create_in(txn, request)` inside the product's transaction for atomic audit; match the
  outcome of `create_in` (or call `.into_entry()`) and of `create_many`, and on
  `AuditLogBatchError` write `unconfirmed` again; handle `IdempotencyConflict` as a product bug (one key
  for two entries); match `CursorSlice<AuditLogEntry>` instead of `AuditLogCursorSlice`; drop the
  `?` after `CursorSlice::from_overfetch`; `aster_forge_config`'s
  `SystemConfigStoreError::Page`, which only wrapped that impossible error, is removed. Tests on SQLite, PostgreSQL and MySQL: the same
  request twice (also rebuilt with other `created_at` values and inside a transaction), a
  different content per field (alone and in a batch), case-distinct keys, a retry after a create
  cancelled right after its insert, a retry in an older snapshot, eight concurrent creates of one
  request, retried, overlapping and in-batch repeated batches, conflicting batches rolled back
  (in a product transaction lent as a `TransactionRef`, the product rolls back), concurrent
  batches, a 6,000-request
  batch above every backend's limit (chunked, in a transaction, replayed), a failed chunk
  keeping the chunks before it with exactly the rest unconfirmed, the writer storing replayed
  records once and a 6,000-record chunk, the legacy key derivation and collision, and
  `bind_limit` binding exactly each limit and refusing one value more on all three backends.
- **Mail outbox creates are idempotent: one `create_in` with a required key (breaking, #232)**
  — a lost response to the outbox `INSERT` (a dropped connection after the server committed)
  left the caller unable to tell whether the mail was queued, and a retry queued, and sent, it
  twice. `MailOutboxCreate` now requires `idempotency_key: IdempotencyKey`
  (`aster_forge_utils::idempotency_key`), stored in a unique byte-wise column, and the row stores
  `request_digest`, a SHA-256 over the mail's content only (template code, recipient address and
  name, payload; no time), fixed at insert. The create is one
  `INSERT ... ON CONFLICT (idempotency_key) DO NOTHING` (`ON DUPLICATE KEY UPDATE id = id` on
  MySQL, never `INSERT IGNORE`) and returns `MailOutboxCreateOutcome`: `Created(entry)` (built
  without a read-back, as before), or, when the key is taken, the stored row read with a locking
  read: `AlreadyPresent(entry)` when its digest equals the request's (whatever the row's state,
  sent and cleared included), the new `MailOutboxStoreError::IdempotencyConflict` when it
  differs. Retrying the same request with the same key is now safe. `MailOutboxEntry` gains
  `idempotency_key`. **One entry point:** `MailOutboxStore::create(request)` is removed;
  `create_in(txn: &impl InTransaction, request)` (#255) is the only way to enqueue, so a mail is
  always queued in a transaction. Every production enqueue in AsterDrive (9 call sites) and
  AsterYggdrasil already passes the product's transaction, because each mail belongs to a
  business write (token issue, email change, invitation); a standalone `create` would only invite
  splitting the mail from its write into two transactions. Audit is different: ordinary
  audit entries go through the best-effort `AuditWriter`, which never joins a business
  transaction, and atomic audit uses `create_in` (#272); mail has no best-effort path, because
  every enqueue belongs to a business write. The columns are in the
  unreleased create entry `m20261204_000001_mail_outbox`. `legacy::import()` derives both for
  legacy rows without altering the legacy table, through the new `LegacyImport::derived_columns`
  of `aster_forge_db_migration` (`DerivedColumn`, `DerivedValue::PrefixedText` computed by the
  database, `DerivedValue::ComputedBytes` computed by Forge inside the copy transaction): the key
  `legacy:<id>`, checked before any write, so a `legacy:<id>` a product row already took is
  refused with `LegacyImportError::Conflicts` and nothing changes; and the digest of the row's
  content as stored (Forge computes it since SQLite has no SHA-256). Migration: replace
  `store.create(request)` with `store.create_in(txn, request)` in the product's existing
  transaction, or wrap the call in one
  (`transaction::with_transaction(&db, async |txn| store.create_in(txn, request).await)`), and
  match the outcome (or call `.into_entry()`); set `idempotency_key` to a value derived from what makes the mail unique (for
  example `password_reset:<request id>`), not a fresh random value per attempt; a retry may
  rebuild the request at a later time: with the same key and content it returns `AlreadyPresent`
  and the stored row keeps the first create's `next_attempt_at`; don't use the `legacy:` key
  prefix; handle `IdempotencyConflict` as a product bug (one key for two mails). Tests on SQLite, PostgreSQL and MySQL: the same request
  twice (before and after sending), a request rebuilt with other times (`AlreadyPresent`, first
  schedule kept), a different content per field, case-distinct keys, a retry
  after a create cancelled right after its insert in a transaction that then commits, eight
  concurrent creates of one request each in its own transaction, the transaction callback (passed
  as is and lent through `TransactionRef`), and the legacy key derivation and collision.
- **Products supply their own mail template codes (breaking, #181)** — `aster_forge_mail` no
  longer enumerates product account flows: the closed `MailTemplateCode` enum (eight account
  mails) becomes a validated newtype over the product's code, used by `MailOutboxCreate`,
  `MailOutboxEntry`, the outbox column and `MailTemplateDefinition::code`, so the outbox carries
  any mail a product registers. A code is 1 to 64 bytes (`MailTemplateCode::MAX_BYTES`, the column
  width), a lowercase ASCII letter followed by `[a-z0-9_]`: ASCII keeps the byte limit exact on
  `varchar(64)`, lowercase keeps codes distinct under MySQL's case-insensitive collation, and the
  stored value stays readable and safe as a log field or metric label. `MailTemplateCode::new`
  validates a literal at compile time; `MailTemplateCode::parse` validates runtime input and
  returns a `MailOutboxFieldProblem` (`Empty`, `TooLong`, and the new `InvalidStart` and
  `InvalidCharacter`), which now lives in `outbox` and is available without `store`. Stored rows
  are read through the same rules, so a value written outside the store fails the listing with a
  `Database` error. Removed: the enum variants, `MailOutboxField::TemplateCode` and
  `MailTemplateRegistryError::EmptyTemplateCode` (both unreachable now); the registry errors carry
  the `MailTemplateCode`. Migration: no data migration, every code Drive and Yggdrasil store today
  is valid. Products define their codes as `const` items
  (`const PASSWORD_RESET: MailTemplateCode = MailTemplateCode::new("password_reset");`) or map
  their own enum to them, pass them in `MailOutboxCreate::template_code` and
  `MailTemplateDefinition::new`, and match on `entry.template_code.as_str()` (or compare with their
  constants) instead of the enum. A single `MailTemplateDefinition` passed as
  `register(&DEFINITION)` must be a `static`, since the code's `Cow` keeps a `const` from being
  promoted to `&'static`; definitions in a `const` slice are unchanged.
- **`aster_forge_mail` chooses its SMTP TLS backend at compile time and builds without one
  (breaking, RFC 0003, #166, #163)** — exactly one of `rustls-aws-lc-rs` (the new **default**),
  `rustls-ring` or `native-tls`; two are a `compile_error!`. The rustls features map to lettre's
  `tokio1-rustls` with its `aws-lc-rs` or `ring` provider and `webpki-roots`, never
  `tokio1-rustls-tls`, which always brought ring into the product; each also chooses the
  product-wide provider in `aster_forge_tls`, so http on ring and mail on aws-lc-rs fail to
  compile. The rustls root store is `CertificateStore::WebpkiRoots` by name, the store the old
  `rustls` feature used. TLS parameters are built explicitly with the compiled backend instead of
  lettre's `relay` / `starttls_relay`: implicit TLS on port 465, required STARTTLS elsewhere, as
  before. With no backend the crate now compiles (#163, it failed before) and delivers in
  plaintext. Settings with `encryption_enabled` then fail before connecting with the new
  `MailDeliveryError::Tls(TlsNotCompiled)`, whose fixed `Display` hides the hint and whose
  `source()` names the features. `MailDeliveryError` now implements `source()`. Nothing installs
  a rustls provider: lettre uses the one its feature selected. Migration: rename the `rustls`
  feature to `rustls-aws-lc-rs` (or `rustls-ring`); a product that set `default-features = false`
  must name a backend, or SMTP is plaintext only; add an arm for `MailDeliveryError::Tls` (a
  configuration error) to the product's error mapping.
- **Forge-owned HMAC JWTs (breaking, #269)** — `aster_forge_auth` replaces `jsonwebtoken` with
  `aster_forge_crypto` HMAC. HS256, HS384, HS512, and existing sessions remain compatible: the
  issued bytes are unchanged. The protected header must be exactly `{"typ":"JWT","alg":…}`, as
  Forge always issued it; a header with any other field (`crit`, `b64`, `kid`, an extension), a
  missing or other `typ`, or a header or payload that is not a JSON object is `InvalidToken`.
  `jwt` is now the default feature; the `aws-lc-rs` and `rust-crypto` features are removed. Replace explicit `aws-lc-rs` or `rust-crypto` auth features
  with `jwt` and remove any calls to `initialize_jwt_crypto_provider()` or matches on its two
  provider error variants.
  `aster_forge_crypto` gains one typed HMAC API behind a single feature `hmac`, which replaces
  `hmac-sha256`: `HmacAlgorithm::{Sha256, Sha384, Sha512}`, `hmac_sign` returning an `HmacTag`
  (`as_bytes()`), and `hmac_verify`, which returns the new `CryptoError::MacMismatch` for a wrong
  or truncated tag instead of a boolean. `hmac_sha256_hex` stays. Migration: rename the
  `hmac-sha256` feature to `hmac` (AsterDrive: `Cargo.toml:294`); `CryptoError` gains the
  `MacMismatch` variant.

- **`aster_forge_db` and `aster_forge_redis` choose their TLS backend at compile time; ring
  leaves the default database build (breaking, RFC 0003, closes #166)** — each takes exactly one
  of `rustls-aws-lc-rs` (the **default**), `rustls-ring` or `native-tls` (two are a
  `compile_error!` naming the edge to find with `cargo tree -e features -i <crate>`), or none.
  Each rustls feature also chooses the product-wide provider in `aster_forge_tls`.
  - `aster_forge_db`: the `rustls` feature is replaced by `rustls-aws-lc-rs` / `rustls-ring`
    (`aster_forge_db_migration` forwards all three). sea-orm 2.0.4's `runtime-tokio-rustls`
    always maps to sqlx's ring, so the crate enables sea-orm's TLS-free `runtime-tokio` in every
    build (a build without a backend now connects in plaintext; before it had no runtime) and the
    rustls features select sqlx's `tls-rustls-aws-lc-rs` / `tls-rustls-ring-webpki` directly
    (webpki roots, as before); the default build no longer contains ring. Without a backend, a database URL that
    requires TLS (`sslmode=require`, `verify-ca`, `verify-full` on PostgreSQL;
    `ssl-mode=REQUIRED`, `VERIFY_CA`, `VERIFY_IDENTITY` on MySQL) fails in `Database::open`
    before any connection with the new `DbError::Tls(TlsNotCompiled)` (not retryable) instead of a
    driver error on every retry.
  - `aster_forge_redis`: `rustls` becomes `rustls-aws-lc-rs` / `rustls-ring`. Removed:
    `RedisTlsBackend`, `tls_backend()` and `RedisClientError::TlsBackendNotCompiled`; a
    `rediss://` / `valkeys://` endpoint without a backend is now `RedisClientError::Tls`, whose
    fixed `Display` hides the hint and whose source, `TlsNotCompiled`, names the features.
    Nothing installs a rustls provider: redis-rs builds its config with
    `rustls::ClientConfig::builder()`, which uses the default rustls derives from its single
    provider, so `rediss://` no longer panics when the product has one provider (a new test
    completes a `rediss://` handshake with no provider installed). `aster_forge_config`'s Redis
    notifier errors name the missing feature (only that shared error is appended, never driver
    details that may quote URL values).
  - Intermediate and test crates: `aster_forge_config`'s `store` and `migrations` choose no
    database TLS backend and no runtime; `aster_forge_test`'s `postgres-native-tls` /
    `mysql-native-tls` are removed and `postgres` / `mysql` use sea-orm's TLS-free runtime (the
    containers speak plaintext); the
    workspace declares `sqlx` without default features and `testcontainers` without its default
    `ring` (bollard's provider-less rustls then uses the test build's single provider); the
    domain crates' tests connect in plaintext and choose no database TLS backend.
  - Migration: rename `rustls` to `rustls-aws-lc-rs` (or `rustls-ring`) on `aster_forge_db`,
    `aster_forge_db_migration` and `aster_forge_redis`; a product that depends on
    `aster_forge_db` with `default-features = false` (AsterYggdrasil) must now name a backend, or
    its database connections are plaintext only; if a product depends on sea-orm directly, use
    `runtime-tokio` there, never `runtime-tokio-rustls` (which
    brings ring and now fails the provider probe); replace matches on
    `RedisClientError::TlsBackendNotCompiled` with `RedisClientError::Tls` and add an arm for
    `DbError::Tls`; delete calls to `aster_forge_redis::tls_backend()`.
- **One shared idempotency key: `aster_forge_utils::idempotency_key::IdempotencyKey` replaces
  `TaskDedupeKey` (breaking, #232)** — the caller-supplied identity of one logical create now has
  a single type for every store that dedupes inserts (task enqueueing today; the mail outbox
  next). A key is 1 to 191 bytes (`IdempotencyKey::MAX_BYTES`, the longest `utf8mb4` value a
  MySQL unique index covers) of printable ASCII without space: ASCII keeps the byte limit equal to
  the `varchar` character limit, and no whitespace or control characters means no NUL (which
  PostgreSQL text cannot store) and no trailing space a padding collation would ignore.
  `IdempotencyKey::parse` returns the typed `IdempotencyKeyError` (`Empty`, `TooLong`,
  `InvalidCharacter`), never echoing the input; with utils' `serde` feature it (de)serializes as
  its string and validates on input. Tables store it with `ddl::binary_key`, compared byte for
  byte. Removed: `aster_forge_tasks::TaskDedupeKey` and `TASK_DEDUPE_KEY_MAX_LEN`.
  `scheduled_task_dedupe_key` now returns `Result<IdempotencyKey, IdempotencyKeyError>` instead of
  `aster_forge_tasks::Result<TaskDedupeKey>`. Migration: replace `TaskDedupeKey::new(value)` with
  `IdempotencyKey::parse(&value)` and `TASK_DEDUPE_KEY_MAX_LEN` with `IdempotencyKey::MAX_BYTES`;
  map `IdempotencyKeyError` where `TaskCoreError` was matched. A key that `TaskDedupeKey` accepted
  but contains a space, a control character or non-ASCII is now refused; the keys
  `scheduled_task_dedupe_key` builds from ASCII names without spaces are unchanged. A product
  `dedupe_key` column under a case-insensitive MySQL collation should move to
  `ddl::binary_key` (`utf8mb4_0900_bin`).
- **The JWT subject is the account's public id, `AccountPublicId` (breaking, #227)** —
  `aster_forge_auth::AccountPublicId` is a random UUID v4 the product keeps in its own account
  column (`AccountPublicId::generate()`, unique, never changed) and resolves to its internal
  `AccountId`; nothing converts between the two. It is the only JWT subject:
  `JwtSigner::issue`, `TokenClaims::sub`, `RefreshSession::subject` and
  `RefreshRotationRequest::subject` take it. `Subject` is removed without replacement, so an
  integer or any other string can no longer be a subject. Its only text form is the canonical
  lowercase hyphenated one (`FromStr`; `TryFrom<Uuid>` for a UUID column), and both accept only
  version 4 of the RFC 9562 variant (`AccountPublicIdError::{NotCanonical, NotVersion4}`). A token
  whose `sub` is anything else fails verification with `InvalidToken`. **Every session ends at
  upgrade:** tokens issued before carry the integer id as `sub`, are rejected, and the user signs
  in again; there is no compatibility path. The upgrade must also delete (or revoke) every stored
  refresh session, since all were issued with the integer subject, and build
  `RefreshSession::subject` from the public-id column instead of the internal id; rejecting the
  tokens alone leaves those sessions listed until they expire. Adoption: AsterDrive adds the column
  (AsterCommunity/AsterDrive#749) and AsterYggdrasil uses its existing `public_uuid`, both
  server-generated v4, canonical lowercase, unique and immutable; both stop writing the integer id
  into `sub`. `uuid` is now a required dependency of `aster_forge_auth`.
- **`aster_forge_redis`: the one place that selects Redis TLS (breaking, #166 follow-up)** — a
  new L0 crate owns Redis client construction (`RedisEndpoint`, `client()`,
  `connection_manager()` with an explicit `RedisConnectionPolicy`, the typed `RedisClientError`)
  and the Redis TLS backend: `rustls` (default) or `native-tls`, a compile error when both are on,
  and neither allowed (`rediss://` / `valkeys://` then fail at construction with
  `RedisClientError::TlsBackendNotCompiled`, which names the features). Cargo unifies every
  crate's `redis` features, so per-crate guards could not see a mix such as
  `aster_forge_cache/redis-native-tls` with `aster_forge_events/redis`; now there is one choice.
  `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` select no Redis TLS and
  build their clients through it. Removed without aliases: `redis-native-tls` and `redis-core` of
  `aster_forge_cache`, `aster_forge_events` and `aster_forge_test`; `redis-pubsub-core` and
  `redis-pubsub-native-tls` of `aster_forge_config`; the cache and events `compile_error!` guards.
  `CacheError` gains `RedisClient(RedisClientError)` for construction failures (an invalid URL was
  `RedisConnection(String)`); `RedisEventBusError::Open` now carries the `RedisClientError` as its
  source instead of a string. `check-db-tls-selection.py` checks both families: only
  `aster_forge_db` / `aster_forge_db_migration` select database TLS and only
  `aster_forge_redis` selects Redis TLS. Migration: products that use Redis add
  `aster_forge_redis` (default features for rustls, or `default-features = false, features =
  ["native-tls"]`) and drop any `redis-native-tls` / `redis-pubsub-native-tls`; without a
  backend, `rediss://` endpoints fail at startup with the error above. Match
  `CacheError::RedisClient` and `RedisEventBusError::Open(RedisClientError)` where the old string
  variants were matched.
- **TLS backends: rustls by default, native-tls only by explicit choice, and both compiled in
  means you must choose (breaking, #166)** — measured on the locked versions: with both backends
  compiled in, sqlx 0.9.1 silently uses native-tls, redis 1.8.3 silently uses rustls, and reqwest
  0.13.5 defaults to native-tls unless a client picks one.
  - `aster_forge_db` (`rustls` + `native-tls`) and `aster_forge_redis` (see its entry above)
    reject both together with a `compile_error!` naming both features and
    `cargo tree -e features -i <crate>`. sqlx and redis-rs cannot choose per connection, so
    there is nothing to fall back to. Migration: enable exactly one; the error names the edge to
    remove.
  - `aster_forge_http` keeps both as a legal build, because reqwest chooses per client. With both
    compiled in, `HttpClientBuilder::build()` / `build_blocking()` without `.tls_backend(..)` now
    fail with `HttpClientBuildError::TlsBackendNotChosen` instead of silently using native-tls.
    Both return `Result<_, HttpClientBuildError>` (was `reqwest::Error`), an opaque error with
    the reqwest error as its source (#389). `TlsBackend` and
    `tls_backend()` always exist (no variants without a TLS feature). New: `HttpClientBuilder`
    is `Clone`; `resolved_tls_backend()`; `settings()` → `HttpClientSettings` /
    `HttpProxySetting`. Migration: map the new error type; products that compile both backends
    call `.tls_backend(..)` on every builder.
  - `aster_forge_metrics`: `OtlpMetricsConfig` gains `outbound_http:
    Option<aster_forge_http::HttpClientBuilder>`, the product's TLS backend, proxy, roots and
    user agent. The exporter overrides only `timeout` and `connect_timeout` (both set to
    `OtlpMetricsConfig::timeout`). `None` keeps the previous behaviour (direct connection, the only
    compiled backend), and with both backends compiled it fails with the new
    `MetricError::TlsBackendNotChosen` at exporter construction. `ObservabilityConfigSource` gains a
    provided `otlp_outbound_http()` (default `None`). Migration: add `outbound_http: None` to
    `OtlpMetricsConfig` literals, or pass the product's builder.
  - `aster_forge_external_auth`: with both backends compiled in, a provider without
    `outbound_http_client` fails to build its fallback client with `ExternalAuthError::Config`
    naming both backends and the fix (inject a client with a chosen backend).
  - CI: each guarded or forwarding crate declares `exclusive-features`, so the generic
    all-compatible-features Clippy enables one backend; new `tls-both-rejected`
    (`expect = "compile-error"`), `tls-native`, `tls-none` and `tls-both` sets cover the rest.
    Regular CI and Full Validation test compatible feature configurations in the crate test plans'
    `feature-tests` set (#195). `scripts/check-native-tls.py` now checks each crate separately: default
    features reach no native TLS, and each `*native-tls*` feature alone reaches no rustls.
  - Mail is the last crate left: its rule (choose per transport, like http) lands with the mail
    table move and #163.

- **`aster_forge_file_classification`'s `sea-orm` feature no longer selects a database TLS
  backend (breaking)** — `sea-orm = ["dep:sea-orm"]` now only enables the `FileCategory`
  `ActiveEnum` derive; it no longer turns on `sea-orm/runtime-tokio-rustls`. `sea-orm-core` and
  `sea-orm-native-tls` are removed without aliases. Products keep `features = ["sea-orm"]` (AsterDrive
  does) and get their sqlx runtime and TLS backend from `aster_forge_db` as before; a product
  that enabled `sea-orm-native-tls` switches to `sea-orm` and selects `native-tls` on
  `aster_forge_db`. A new Rust CI guard, `scripts/ci/check-db-tls-selection.py`, fails when any
  crate other than `aster_forge_db` and `aster_forge_db_migration` selects a sea-orm, sqlx or
  `aster_forge_db` runtime or TLS feature (RFC 0001 open question 1); its temporary exceptions,
  `aster_forge_audit` and `aster_forge_config`, went with #202 and #172. (#182)

- **`aster_forge_audit` owns the audit log table (breaking, RFC 0001 phase 2)** —
  the `aster_forge_audit_logs` entity, store, Forge migrations and legacy import
  move from `aster_forge_db` and `aster_forge_db_migration` into
  `aster_forge_audit`, as the template for the other domains. Behavior is
  unchanged; the API changes:
  - Features: `store` (the table through `AuditLogStore` and the buffered
    `AuditWriter`; no `aster_forge_db_migration` in the tree) and `migrations`
    (implies `store`; `aster_forge_audit::migrations()` and
    `aster_forge_audit::legacy`). Neither selects a database TLS backend: select
    it on `aster_forge_db`. Removed: `db-writer`, `db-writer-native-tls`,
    `mail-outbox-dependency`; `aster_forge_db`'s and
    `aster_forge_db_migration`'s `audit-log` features.
  - `AuditLogStore` (was `aster_forge_db::AuditLogDbStore`) is a `ForgeStore`:
    build it once with `AuditLogStore::connect(&ready)` from the `ForgeReady` of
    `run_product_migrations` (with `aster_forge_audit::migrations()` extended) or
    of a `SchemaPreflight`. The entity is crate-private; reads return
    `AuditLogEntry`. The free functions over any connection
    (`create_audit_log_row`, `create_audit_log_requests`, `create_audit_log_rows`,
    `count_audit_logs_*`, `delete_audit_logs_before`,
    `find_audit_logs_with_filters_cursor`) are store methods now; writes that
    commit with product data use `create_in(txn, ..)` / `create_many_in(txn, ..)`.
    `create_many` takes `AuditLogCreate`s (the `ActiveModel` variant and
    `create_many_requests` are gone). `AuditLogCreate`, `AuditLogQuery` and
    `AuditLogCursorSlice` move to `aster_forge_audit`.
  - `AuditWriter::new` / `with_config` take the `AuditLogStore` instead of a
    `DatabaseConnection`.
  - Typed errors: the store returns `AuditLogStoreError` instead of
    `aster_forge_db::DbError`. Validation failures, previously
    `DbError::non_retryable` text, are
    `InvalidEntry { field: AuditLogField, problem: AuditLogFieldProblem }`
    (`Empty`, `TooLong { max_bytes }`, `Negative`, `ContainsNul`, `OutOfRange`); database failures are
    `Database(DbError)`, whose `Display` no longer shows driver text (the
    `DbError` is the variant and the `source()`). `AuditLogCreate::validate`
    returns it too. `AuditRecordError::Invalid` is now `Invalid { field, problem }`,
    and the writer's `flush`, `stop`, `snapshot` and `WriteFailure` carry
    `AuditLogStoreError`. Migration: match the variants instead of the text; reach
    the driver classification through `AuditLogStoreError::Database(error)`.
  - **Behavior change:** `details` is limited to 65,535 bytes (MySQL's `TEXT`),
    validated before any write on every backend: a longer value is
    `InvalidEntry { field: Details, problem: TooLong { max_bytes: 65_535 } }`.
    PostgreSQL and SQLite used to accept longer values; MySQL refused them (strict
    mode) or truncated them (non-strict). Products that store larger payloads must
    shorten them or keep them elsewhere. The column stays `TEXT`.
  - **Behavior change:** a NUL character in any stored string (`action`,
    `entity_type`, `entity_name`, `details`, `ip_address`, `user_agent`) is
    `InvalidEntry { field, problem: ContainsNul }` before any write, on every
    backend. PostgreSQL already refused it (as a database error); SQLite and MySQL
    used to store it.
  - **Behavior change:** `created_at` must lie between 1000-01-01T00:00:00Z and
    9999-12-31T23:59:59.999999Z (MySQL's `datetime(6)` range), checked before any
    write on every backend; outside it is
    `InvalidEntry { field: CreatedAt, problem: OutOfRange }`. MySQL refused such
    values (as a database error); PostgreSQL and SQLite stored them.
  - `find_with_filters_cursor` reads the total and the page in one read-only
    snapshot (`with_read_snapshot`), so `total`, `items` and `has_more` come from
    one committed state; before, the two independent statements
    could disagree.
  - Shutdown order is explicit: every constructor takes
    `shutdown_dependencies` (pass `&[aster_forge_mail::MAIL_OUTBOX_COMPONENT]`
    where mail drains first, `&[]` when nothing does). The `*_after` variants
    take the base names (`audit_component`, `audit_component_infallible`,
    `shutdown_audit_component`, `server_shutdown_audit_component`,
    `audit_component_with_writer`); the default-dependency constructors are
    removed, so a dropped feature cannot silently lose the mail ordering.
    `aster_forge_audit` no longer depends on `aster_forge_mail`.
  - Migration entry `com.astercosm.forge.audit/m20261202_000103_audit_logs` is
    renamed `com.astercosm.forge.audit/m20261204_000001_audit_logs` (entries
    since #170 are unreleased); `audit_log_migrations()` is replaced by
    `aster_forge_audit::migrations()`.
  - The frozen legacy `audit_logs` builders and constants move from
    `aster_forge_db_migration::legacy` to `aster_forge_audit::legacy`, unchanged;
    `LegacyImport::audit_logs()` becomes `aster_forge_audit::legacy::import()`.

  Migration for products: depend on `aster_forge_audit` with `store` (runtime)
  and `migrations` (migration crate); replace `audit_log_migrations()` with
  `aster_forge_audit::migrations()`; build `AuditLogStore` from the `ForgeReady`
  and pass it to `AuditWriter::new`; pass the mail component explicitly; replace
  the `_after` names and the free functions as above. (#202, #178)
- **Mechanism for domain crates that own tables** — `aster_forge_db_migration`
  exposes `CreateForgeTable` (a create-table entry from frozen DDL, replacing the
  crate-private entry type), the frozen `ddl::{timestamp, binary_key, index}`
  helpers, a public `LegacyImport::new(legacy_table, target, columns, key)` with
  `optional_columns`, `unique_keys` and `serial`, and a test-only
  `test-support` feature with `test_support::assert_forge_identifiers` and
  `test_support::{EntityTable, assert_schema_equals_entities}` (the
  schema-equals-entity check every domain runs on SQLite, PostgreSQL and
  MySQL). Compared with the check it replaces in `tests/forge_schema.rs`, it also
  catches a `::` inside a string default, a different composite primary key
  order (SQLite), a partial index passing for a full one (SQLite, PostgreSQL), a
  different timestamp precision (PostgreSQL), a prefix index passing for a full
  one (MySQL), an expression index key (PostgreSQL), an extra generated column
  (SQLite), `AUTOINCREMENT` only where SQL reads it as a keyword (SQLite), and a
  migrated plain `timestamp` where the entity needs `datetime(6)` (MySQL); the
  identifier check reads names from the statement builders, including indexes
  and foreign keys declared inside the create statement, and checks the
  sequence PostgreSQL derives from the real auto-increment column.
  `aster_forge_db_migration` is now a workspace dependency with
  `default-features = false`. (#202)
- **One database opening API; `aster_forge_db` owns its metrics hook (breaking)** —
  `aster_forge_db` (L0) no longer depends on `aster_forge_metrics` (L1), as RFC 0001
  requires.
  - `connect`, `connect_with_metrics`, `connect_reader_for_writer` and
    `connect_reader_for_writer_with_metrics` are replaced by
    `Database::connect(&cfg).metrics(recorder).open() -> DbHandles`. `.metrics(..)` is
    optional, and without it the handles record no DB metrics. `open()` runs the new
    `DatabaseConfig::validate()` first (empty URL, bad credentials, `pool_size == 0` fail
    non-retryably), then connects the writer.
  - The reader is the writer until `DbHandles::attach_reader()`, which the product calls
    after its migrations (a fresh SQLite read-only reader cannot open before the schema
    exists). It opens the split SQLite reader pool with the same recorder, keeps reading
    through the writer otherwise, and errors when called twice.
  - `DbHandles` keeps its recorder: `record_pool_metrics(identity)` takes no recorder and
    is a no-op without one.
  - `DbMetricsRecorder`, `DbQueryMetric`, `DbMetricBackend`, `DbQueryKind` and
    `SharedDbMetricsRecorder` move to `aster_forge_db`, without `as_label()` /
    `status_label()`. The trait gains `record_db_pool(&DbPoolMetric)` (default no-op).
    `NoopDbMetrics` is removed.
  - `aster_forge_metrics` gains `DbClientMetrics::new(&provider)` behind the new `db`
    feature. It implements `DbMetricsRecorder` and records the `db.client.*` instruments
    under the same names and labels. `InfrastructureMetricsRecorder` no longer records DB
    metrics or registers those instruments.
  - `MetricsRecorder` is no longer a subtrait of `DbMetricsRecorder`: `enabled()` becomes
    its own required method and `db_pool` is removed.

  Before and after:

  ```rust
  // before
  let writer = aster_forge_db::connect_with_metrics(&cfg, metrics.clone()).await?;
  run_migrations(&writer).await?;
  let db = aster_forge_db::connect_reader_for_writer_with_metrics(&cfg, writer, metrics.clone()).await?;
  db.record_pool_metrics("main", metrics.as_ref());

  // after: aster_forge_metrics = { ..., features = ["db"] }
  let mut db = aster_forge_db::Database::connect(&cfg)
      .metrics(Arc::new(aster_forge_metrics::DbClientMetrics::new(&provider)?))
      .open()
      .await?;
  run_migrations(db.writer()).await?;
  db.attach_reader().await?;
  db.record_pool_metrics("main");
  ```

  (#178)
- **Metrics profile namespaces are validated reverse-DNS identifiers (breaking)** —
  `MetricsIdentity::profile_namespace` is checked with `ReverseDns::parse` instead of "contains a
  dot and no surrounding whitespace", so values such as `a.`, `..` or `Com.astercosm.drive` are
  rejected; the error names the broken rule, not the value. (#184)
- **JWT support is an optional feature of `aster_forge_auth` (breaking for
  `default-features = false` users of JWT)** — the JWT, session-id and
  refresh-rotation modules sit behind the new `jwt` feature, which brings in
  `jsonwebtoken` (plus `serde`, `async-trait`, `tokio-util` and `uuid`). Each
  backend enables it: `aws-lc-rs = ["jwt", ...]`, `rust-crypto = ["jwt", ...]`.
  Exactly one backend is still required when `jwt` is on (`jwt` alone or both
  backends fail with `compile_error!`); without `jwt`, no backend is needed and
  no JWT code is compiled. `default` stays `["aws-lc-rs"]`, so default users
  are unchanged. Consumers that only need `password` or `login-backoff` use
  `default-features = false` and no longer inherit or forward a JWT backend;
  `aster_forge_middleware`'s `metrics-auth` now depends on auth with `password`
  only. For `default-features = false` consumers, JWT items now exist only
  with `jwt`: a crate that uses them names a backend feature itself instead of
  relying on another crate's feature unification. `--all-features` on auth
  still enables both backends and fails, so auth keeps its own CI matrix.
- **`NormalizedEmail` is the one email normalization (breaking)** —
  `aster_forge_validation::email::{normalize_email, email_domain}` are
  removed. `NormalizedEmail::parse` applies the specification frozen in
  #157: reject control and format characters, trim, NFC, lowercase ASCII
  letters only, NFC again, reject compatibility characters (fullwidth,
  ligatures, superscripts) in the local part, map the domain with UTS46 and
  keep its Unicode form. Non-ASCII letters keep their case. The 254-byte
  limit counts the normalized value. Format characters are detected by
  Unicode general category (`unicode-properties`), not a hand-written list.
  Email policy entries and the mail sender address use it. Products adopting
  it should first scan stored addresses for values that no longer parse or
  change (decomposed spellings, compatibility characters, uppercase non-ASCII
  domains) and resolve them before switching lookups. (#157)
- **Login backoff keys use the canonical identifier (breaking)** —
  `LoginBackoffKey::new(&LoginIdentifier, source)` hashes
  `LoginIdentifier::canonical()` exactly as given; the key no longer trims or
  lowercases anything, and a raw string can no longer reach it. Spellings
  that parse to one identifier share a bucket. Bucket keys change once on
  upgrade and state under the old keys is simply abandoned: old failure
  counters expire within two windows of their last write, and an old backoff
  deadline within the delay it set (at most `max_delay_seconds`). (#157)

- **Rust CI builds every crate's rustdoc as docs.rs does** —
  `scripts/ci/docs-rs-rustdoc.py` runs `cargo doc --no-deps` with each crate's
  `[package.metadata.docs.rs]` features and target and `-D warnings`, as part of
  `Required Rust CI` for the selected crates and for all crates in full
  validation. The `aster_forge_tasks` ensure contract (state matrix and dedupe-key
  lifecycle) moves from the private module docs onto `ensure_active_task`, where
  docs.rs shows it; `EnsuredTask::DedupeKeyHeld` no longer links to a private
  item. (#160)
- **PR-time documentation check** — `Docs Check` builds the documentation site
  (links and routes) on pull requests touching `docs/**`, the Cargo manifests or
  the docs workflows, and PR Gate waits for it.
- **API reference moves to docs.rs** — the documentation site no longer
  builds or hosts its own rustdoc; the crate overview
  (`https://forge.docs.astercosm.com/crates/`) and every crate guide link to
  `https://docs.rs/<crate>`, which documents the version a product actually
  depends on. Old `/crates/rustdoc/...` links redirect to docs.rs. Crates whose
  API sits behind features declare `[package.metadata.docs.rs]`, so docs.rs
  shows the feature-gated API from their next release: `all-features` where the
  features are compatible, one JWT backend for `aster_forge_auth` and
  `aster_forge_middleware`'s `metrics-auth`, one TLS backend for
  `aster_forge_mail` and the other rustls/native-tls crates, and the Windows
  target for `aster_forge_cloud_files_windows`. (#160)
- **Documentation site moves from VitePress to Astro Starlight** — same
  domain and page paths (now with a trailing slash; old extensionless and
  `.html` links still resolve), with Pagefind search, both locales, and a build
  that validates links and routes.
- **The service template migrates through Forge** — the generated migration
  crate no longer has a foundation migration that builds the Forge tables; its
  Migrator lists only the service's migrations, the four table features are
  enabled, and startup and tests call `{crate}_migration::run`, which wraps
  `run_product_migrations` with the service's lock namespace. The migration
  CLI's `status` lists both histories. (#139)
- **CI lints feature-gated code** — the per-crate job also runs stable Clippy
  with `--all-features` (except `aster_forge_auth`, whose exclusive backends
  `rust-auth.yml` lints one by one), and `aster_forge_db_migration` runs its
  feature-gated table migration tests. Code that compiled only with
  non-default features was previously linted weekly at best. (#130)

- **Log-safe validation errors (breaking, error text)** —
  `aster_forge_validation::ValidationError` no longer embeds the validated
  input: email-policy domain errors drop the domain/email text, filename
  errors drop the forbidden character, and display-text limits now say
  "bytes". Errors carry a closed, serializable `ValidationErrorKind`
  (`empty`, `too_short`, `too_long`, `control_char`, `whitespace`,
  `non_ascii`, `forbidden_char`, `reserved_name`, `malformed`) through
  `kind()` and a field label through `field()`. `ValidationError::new` now
  takes the kind and field. Raw input is attached only explicitly with
  `with_input()` and read through the UI-only `input()`; `Display` and
  `Debug` never show it. `EmailPolicyList::from_items` attaches the rejected
  item that way. Products that matched message text (AsterYggdrasil's
  `local_email_policy` classifier) switch to `kind()`.
- **Log-safe config value parsing (breaking, error text)** —
  `parse_string_array_config_value`, `ConfigValue::from_storage` (and so the
  `from_storage_lossy` read, presentation and audit paths), the legacy-array branch of
  `parse_single_string_enum_selection` and `parse_string_enum_set_selection`
  no longer wrap `serde_json` messages or quote entries. They report the key
  and the shape problem: invalid JSON with its line and column, the JSON type
  found instead of an array, the index and type of the first non-string
  element, or the index of an unknown or duplicate enum entry.
- **Validation and config release intent** — Advance `aster_forge_validation`
  from `0.1.0-alpha.1` to `0.1.0-alpha.2` and `aster_forge_config` from
  `0.1.0-alpha.4` to `0.1.0-alpha.5`, and sync the workspace pins.
- **Cache crate release intent** — Advance `aster_forge_cache` from
  `0.1.0-alpha.4` to `0.1.0-alpha.5` for `CacheBackend::increment` and sync the
  workspace pin. `aster_forge_auth`'s `login-backoff` feature depends on it.
- **Auth crate release intent** — Advance `aster_forge_auth` from
  `0.1.0-alpha.5` to `0.1.0-alpha.6` for the new `login-backoff` feature and
  its optional `aster_forge_cache` dependency, now pinned in
  `[workspace.dependencies]` without default features. The `password`
  feature enables `aster_forge_crypto/password` itself, so `login-backoff`
  does not pull in Argon2. The workspace pin moves to `=0.1.0-alpha.6`;
  `aster_forge_middleware`'s `metrics-auth` feature inherits it and uses no
  login-backoff API.

- **Forge-owned migrations** — `aster_forge_db_migration` now owns the
  migrations of Forge's own infrastructure tables (see **Forge-owned tables in
  their own history**). It depends on `aster_forge_db` (`runtime-lease`) for
  the table schemas.
- **Scheduled task store contract (breaking)** — `ScheduledTaskStore` gains
  `release_scheduled_task_claim(&claim, now)`, which clears an unstarted claim
  under the completion ownership predicate (task id, owner id, claim
  timestamp) and keeps `next_run_at`; `ScheduledTaskDbStore` implements it as
  `release_claim`. Custom stores must implement it.
- **Runtime lease store contract (breaking)** — `RuntimeLeaseAcquire::Acquired`
  carries `{ generation }`; `RuntimeLeaseStore::renew` and `release` take the
  acquisition's `&RuntimeLeaseFence` (plus `now` for release) and must match
  its generation. `RuntimeLeaseConfig` gains the public `safety_margin` field.
  The supervisor's and `run_leased_background_tasks`'s start closures take
  `(CancellationToken, RuntimeLeaseFence)`. `RuntimeLeaseDbStore::release` now
  marks the row released (`expires_at` at the Unix epoch) instead of deleting
  it: the generation survives, any claimant takes over at once whatever its
  clock, and a renewal arriving after the release cannot revive it. Never
  delete `aster_forge_runtime_leases` rows by hand. `RuntimeLeaseDbStore`'s error type is
  now `RuntimeLeaseStoreError` (`SchemaOutdated` or `Database(DbError)`). Products that match
  `RuntimeLeaseAcquire::Acquired` directly (AsterDrive's tunnel owner) add
  `{ .. }`.
- **Runtime lease release intent** — Advance `aster_forge_runtime`
  `0.1.0-alpha.4` → `0.1.0-alpha.5` and `aster_forge_db_migration`
  `0.1.0-alpha.3` → `0.1.0-alpha.4` (Forge-owned migrations), plus the
  runtime/metrics exact-pin consumers so products never mix two runtime
  versions: `aster_forge_mail` `0.1.0-alpha.4` → `0.1.0-alpha.5`,
  `aster_forge_metrics` `0.1.0-alpha.5` → `0.1.0-alpha.6` and
  `aster_forge_observability` `0.1.0-alpha.5` → `0.1.0-alpha.6`. The lease
  changes in `aster_forge_db`, `aster_forge_audit`, `aster_forge_tasks`,
  `aster_forge_middleware`, `aster_forge_cache` and `aster_forge_auth` ship in
  the alpha.7 / alpha.7 / alpha.5 / alpha.7 / alpha.5 / alpha.6 versions those
  crates already advance to in this batch. Workspace pins and `Cargo.lock` synced with
  `forge-release sync`.
- **Dependencies** — Update `curve25519-dalek` to 5.1.0 (RUSTSEC-2026-0620,
  AVX-512 backend scalar multiplication bug, reached through
  `openidconnect`), raise `ipnet` to 2.12.3 and the release tool's
  `toml_edit` to 0.25.21, and refresh both lock files to the newest
  compatible versions. `generic-array` and `matchit` stay behind because of
  the MSRV and axum's exact pin.
- **Commit outcome classification (behavior)** — `transaction::commit` and
  `with_transaction` now report a commit failure that is not known to have
  rolled back as `DbError::CommitOutcomeUnknown`, like `with_transaction_retry`
  already did; previously they returned a plain database error, so callers
  could not tell a possibly committed transaction apart. Only deadlocks and
  serialization failures stay classified database errors.
- **DB crate release intent** — Advance `aster_forge_db` from `0.1.0-alpha.5`
  to `0.1.0-alpha.6` and its only runtime dependent `aster_forge_audit` from
  `0.1.0-alpha.5` to `0.1.0-alpha.6` (it pins the database crate exactly), and
  sync the workspace pin and `Cargo.lock`. No other in-workspace crate depends
  on either.
- **DB crate release intent (alpha.7)** — Advance `aster_forge_db` from
  `0.1.0-alpha.6` to `0.1.0-alpha.7` for the removal of the system config
  store (moved to `aster_forge_config`) and for pause points with the
  interleaving scenario API,
  and `aster_forge_audit` from `0.1.0-alpha.6` to `0.1.0-alpha.7` because it
  pins the database crate exactly, so products never mix two `aster_forge_db`
  versions. Pins and `Cargo.lock` are synced with `forge-release sync`.
- **Actix rate limiting (breaking)** — Replace the GPL-licensed `actix-governor`
  adapter with Forge's `governor`-backed `RateLimitKeyExtractor`, shared
  `RateLimiterConfig` and Actix middleware. Migrate callers to the new helper
  names and `.wrap(RateLimit::new(&config))`; old `GovernorConfig` helpers are
  removed. The middleware supports body-transforming services, exposes
  `retain_recent()` for product maintenance, and preserves configured outer
  middleware behavior on rejection. Upgrade workspace `process-wrap` to 11,
  `syn` to 3 and Redis to 1.8.3.
- **Middleware crate release intent** — Advance `aster_forge_middleware` from
  `0.1.0-alpha.5` to `0.1.0-alpha.6`; no other in-workspace crate depends on it.
- **Observability validation** — `ObservabilityConfig::validate` checks that an
  enabled `prometheus.basic_auth` requires the Prometheus endpoint in one
  place instead of two; the rule and its message are unchanged.
- **Tasks crate release intent** — Advance `aster_forge_tasks` from
  `0.1.0-alpha.4` to `0.1.0-alpha.5` for `ensure_active_task`.
- **Middleware crate release intent** — Advance `aster_forge_middleware` from
  `0.1.0-alpha.6` to `0.1.0-alpha.7` for automatic rate-limit bucket cleanup
  and the scrape Basic auth feature; no other in-workspace crate depends on it
  at runtime.
- **Mail security and runtime CORS policy take enums, not bools (breaking, `aster_forge_mail`,
  `aster_forge_middleware`, #956)** — the field-level bools left from #687 are gone:
  - `aster_forge_mail`: `MailRuntimeSettings::encryption_enabled: bool` is `security: MailSecurity`
    (`Plaintext` or `Auto`: implicit TLS on port 465, required STARTTLS on every other port), and
    `DEFAULT_MAIL_SECURITY` is `MailSecurity::Auto`; `MailSecurity::encrypts()` answers whether the
    policy encrypts. The product's `mail_security` toggle stays a boolean in configuration
    (`Switch`); map it once where runtime settings are built. `MailDeliveryError::Tls`'s
    `TlsNotCompiled::what` now names the `mail_security` setting.
  - `aster_forge_middleware`: `RuntimeCorsPolicy`'s `enabled`, `allowed_origins` and
    `allow_credentials` fields are one `grant: CorsGrant` (`Disabled`, `Wildcard`, or
    `List { origins, credentials: CorsCredentials }`), so a wildcard cannot carry credentials.
    `RuntimeCorsPolicy::validate` and `sends_wildcard_origin` are gone, and `CorsAllowedOrigins`
    is only the product's parsed origins value. Build the grant where configuration is parsed
    with `CorsGrant::new(origins, credentials)`, which refuses `CorsAllowedOrigins::Any` with
    `CorsCredentials::Allowed` (the `InvalidPolicy` error and text are unchanged) and maps
    `CorsAllowedOrigins::None` to `CorsGrant::Disabled`. `CorsMiddlewareErrorKind::InvalidPolicy`
    is now returned only by `CorsGrant::new`; a middleware `map_error` only sees `InvalidRequest`
    and `InvalidResponse`. `RuntimeCorsPolicy::default()` remains the disabled policy.
    Product adoption: AsterDrive `src/config/mail.rs` and `src/config/definitions.rs` map the
    `mail_security` boolean to `MailSecurity` (default from `DEFAULT_MAIL_SECURITY.encrypts()`);
    its `src/config/cors.rs`, `src/api/middleware/cors/mod.rs` tests and `src/config/cors.rs`
    tests build `CorsGrant::new` / `CorsGrant` literals instead of the removed policy fields.
    AsterYggdrasil `src/config/mail.rs` maps `MAIL_SECURITY.get()` to `MailSecurity`;
    `src/config/cors.rs` builds `CorsGrant::new` in `build_cors_policy` and the write checks, and
    its tests assert `policy.grant`. AsterGate `src/services/system_settings/mail.rs` maps
    `SmtpSecurity::LoopbackPlaintext` to `MailSecurity::Plaintext` and the TLS variants to
    `MailSecurity::Auto`.
- **`HmacSha256Key` accepts any non-empty key length and verifies tags (breaking,
  `aster_forge_crypto`, #977)** — the length cap is gone: `HmacSha256Key::new` accepts any
  non-empty secret (any key longer than SHA-256's 64-byte block is hashed with SHA-256 first,
  shorter keys are zero-padded, per RFC 2104 §2; empty is still refused), and
  `HmacSha256Key::verify(parts, tag)` checks a tag in constant time, returning
  `CryptoError::MacMismatch` for a wrong, truncated or extended tag. `MIN_BYTES` is 1 and the
  `MAX_BYTES` constant is removed. Product adoption: AsterDrive #850 can use `HmacSha256Key::new`
  with its configured secrets of any length and `verify` at its sign/verify sites; existing
  Forge callers only used `derive`, which is unchanged.

### Fixed

- **Local review follow-ups** — `set_bytes_if_absent` while a delete is pending now claims locally before Redis NX so concurrent callers have one winner; `lock_key_in` takes the shared dependency lock first for validated keys; a start-workload panic cancels the workload token; the audit not-running recovery logs only after an accepted record; logging checks the global subscriber from a fresh thread (scoped `with_default` does not block init) and runs failed-rotation retention at most once a minute; docs for lease timeouts, cancellation discipline and rate-limit key normalization corrected (#506).
- **`aster_forge_cache` pending byte-key deletes and reservations** — `set_bytes_if_absent` replays kept deletes and consults the local shadow so a stale Redis value cannot answer `NotClaimed` (M06-1); an empty pending snapshot sends no `DEL`; batch eviction counts every evicted key in `ByteDeletesEvicted`; memory `set_bytes` clears a committed reservation (#506).
- **`aster_forge_audit` reports startup admission refusals on the failure edge** — the first `NotRunning` admission logs WARN, repeats DEBUG, and recovery INFO; batch deadlock notes now cover PostgreSQL as well as MySQL (#506).
- **`aster_forge_metrics` OTLP failure visibility** — oversized requests record `last_request_bytes` and log an edge WARN with the bytes and cap; repeated export failures escalate after ten consecutive failures; Prometheus label escaping for newlines/quotes/backslashes is pinned by a test (#506).
- **`aster_forge_db` SQLite URL and write-probe diagnostics** — a new `sqlite://` URL missing `mode=rwc` logs a DEBUG `sqlite_url_missing_mode_rwc` hint; write-probe logs include the pool `role`; `delete_in_batches` head-held behavior is pinned by a pause-point test (#506).
- **`aster_forge_db_migration` contention wording** — the migration-lock INFO names another instance or another writer in this process (#506).
- **`aster_forge_storage_core` S3 bucket validation** — malformed S3 bucket names are refused with `S3ConfigError::InvalidBucket` and the endpoint docs warn about the SSRF/trust boundary (#506).
- **`run_runtime_lease_supervisor` isolates panics from product workload closures** — a panicking `start_workload` logs an ERROR with fixed text and no panic payload, releases the just-acquired lease (bounded, best effort) and retries after the standby interval; a panicking `stop_workload` logs an ERROR and still follows the existing release rule. The supervisor contract documents the isolation (`aster_forge_runtime`, #506).
- **`RedisEventBus::run_subscription` isolates panics from the payload handler** — a panicking product callback (future or closure call) no longer ends the subscription: the first panic of a failure run logs a fixed WARN without the panic payload, repeats log DEBUG, the first completed delivery after a panic logs recovery at INFO, and later payloads keep arriving (`aster_forge_events`, #506).
- **`SystemConfigStore` serializes and re-validates dependency-validator keys on every upsert** — a registered key with a dependency validator locks the shared dependency row in `aster_forge_system_config_lock` (created on first use, held to the end of the transaction) before locking its own row, then the store's registry checks the value again against the rows of the writing transaction. Concurrent writes to two dependency-validated keys serialize on that lock, so neither a stale snapshot nor a concurrent other validated-key write can commit a forbidden combination; a key whose change can invalidate another key's rule must declare its own validator, since a key without one takes no dependency lock and is not re-checked when it changes. A refusal is `SystemConfigStoreError::RefusedValue` and rolls the transaction back. Startup seeding, repair and `ensure_system_value_if_missing` take the same lock for dependency-validator keys. The caller-side check in `ConfigRegistry::normalize_value` remains an early check (`aster_forge_config`, #506).
- **The config reload subscription recovers when its event subscription supervisor ends unexpectedly** — `ConfigReloadSubscription::run` logs the unexpected end once at WARN (repeats DEBUG, recovery INFO) and restarts supervision over the same notifier source after a bounded, jittered, shutdown-aware backoff instead of returning `Ok(())` and leaving reload plus the periodic check stopped until restart; shutdown still exits immediately (`aster_forge_config`, #506).
- **A same-second configuration backup no longer collides** — a second migration write in the same UTC second now uses `<file>.bak-<timestamp>-1`, `-2`, ... instead of failing with `AlreadyExists`.
- **A replaced `SQLite` writer connection keeps its PRAGMAs, and a permanent setup failure is immediate** — `busy_timeout`, `synchronous=NORMAL` and `foreign_keys=ON` now run in `after_connect` for every writer connection, not only the first one created at startup, so a reconnect cannot fall back to SQLite's defaults. A one-off preflight connection runs the full startup setup first, so an unreadable/non-database file returns its driver cause on the statement stage instead of being retried by SQLx's `after_connect` until `PoolTimedOut`.
- **`RedisEventBus::from_client` refuses a TLS client on a build without a Redis TLS backend** — it applies `aster_forge_redis::validate_client_tls` at construction instead of leaving the failure to the first connection.
- **A dropped concurrent panic still writes a fixed stderr line for `PanicOutput::Human`** — when another report holds the hook's gate, the skipped panic writes one fixed summary line without runtime input; `Silent` and `Sink` stay quiet.
- **Redis byte-key deletes that did not land are replayed instead of resurfacing stale values
  (`aster_forge_cache`, #923, #927, #928)** — a `delete` / `delete_many` whose `DEL` Redis did
  not confirm, and a `take_bytes` whose pop was not confirmed (it may have run), are kept
  (bounded at 1,024 keys). `get_bytes`, `take_bytes`, `set_bytes_if_absent`, `delete` and
  `delete_many` attempt replay; reads of a pending key use the local shadow. Each instance
  runs at most one replay at a time. It skips records pinned by writers, and only writers
  for keys in the active batch wait for it. A successful Redis write of the same key
  (`set_bytes`, a successful Redis NX, or an `increment` that wrote a value) cancels
  the kept delete only when it was recorded before the write began, so the replay cannot land
  after the newer write and hide it; a delete recorded while the write was in flight is newer
  and keeps its replay. An `increment` Redis rejected (a null reply, nothing written) leaves
  the kept delete in place. Past the bound
  the oldest key is evicted, `CacheEvent::ByteDeletesEvicted` is counted (metric
  `aster.cache.byte.delete.evictions`), and the next eviction warns again once the backlog
  has drained. Oversized batches reuse the failed command's key buffer and no longer grow
  the pending table to the input size. An evicted key's staleness window falls back to its
  Redis TTL; other instances can still read an old value until that TTL expires. The cache
  crate page documents the mechanism.
- **Overflowing `u64` data points no longer stop the whole OTLP export (`aster_forge_metrics`,
  #905)** — one `u64` sum data point above `i64::MAX` made the exporter fail the entire
  snapshot with `MetricError::InvalidValue`; a cumulative counter never drops back below that
  bound, so push stayed dead until restart (one edge `WARN`, repeats at `DEBUG`) while the
  Prometheus pull stayed healthy. Only the overflowing data points are now skipped from the
  request (a metric left with none is omitted) and the rest of the snapshot exports;
  `OtlpExportSnapshot` gains `dropped_data_points`, also published as
  `aster.telemetry.export.dropped_data_points`
  (`aster_telemetry_export_dropped_data_points_total`, label `exporter="otlp"`), with its own
  edge-triggered `WARN`/`DEBUG`/recovery `INFO` logs. `MetricError::InvalidValue` remains for
  observation validation.
- **Process cleanup shares one deadline with the direct-child re-wait (`aster_forge_process`,
  #906)** — after cancellation or a timeout, `run` re-waits the direct child and then waits
  for the owned tree; only the tree barrier was bounded (2s on Unix), so a child stuck in
  uninterruptible sleep (for example IO on a hung NFS/FUSE mount, where SIGKILL cannot
  complete) left `run` blocked forever after the caller already cancelled. Both steps now
  share one 2s budget on Unix and Windows: when it expires, `cleanup_error` reports `TimedOut`
  and `run` returns; the direct child may still be unreaped when `run` returns (init or the
  nearest subreaper reaps it after the parent exits). The Windows Job Object barrier gains the
  same bound.
- **An email change is bound to the confirmed address it was asked from (`aster_forge_auth`,
  #885)** — the change's link carried only its target address, so once the account's confirmed
  address moved by another path, confirming the link still moved the address to the link's
  target and resending still mailed a fresh link for the old one. The link now carries a
  binding — the confirmed address at issue time (`VerificationTarget::with_binding`, as the
  other flows' targets already do) — and `confirm_email_change` and `resend_email_change`
  compare it with the account's confirmed address under the account's lock: a moved address
  refuses the confirmation (`EmailChangeConfirmation::LinkNotValid`, the link stays live and
  unconsumed). A resend reads the binding off the stored link record, live or expired: still
  bound, the change is mailed again (the same link within half its lifetime, a fresh one
  within the allowance past it); moved or unbound, it answers
  `EmailChangeRequest::NothingPending`, nothing written. The administrator's address change
  already ends a pending change and its links in the same transaction; the binding guards
  every other path. A link with no recorded binding is refused like a moved one: no released
  product signed any in, so none exist to grandfather. Existing answers' serialized forms are
  unchanged.
- **On `MySQL` an open account creation no longer holds up unrelated ones (`aster_forge_auth`,
  #663)** — an account insert refused for a taken name or address locked that key's unique index
  entry and the gap before it (`InnoDB` takes next-key locks for duplicate checks even at
  `READ COMMITTED`) until its transaction ended. The external sign-in tries its next name in the
  same transaction, so while it ran, every creation whose name or address sorted into that gap
  waited for it, up to the lock wait timeout. A creation now reads whether its name or address
  is taken (shared locks on the rows it finds, no gap) and inserts only when neither is; the
  insert still decides between concurrent creations of one key. Two narrow `InnoDB` cases still
  lock a gap: a key another transaction commits between the read and the insert, and a key equal
  to an index entry deleted or changed moments ago and not purged yet.
- **A held row no longer ends an upkeep step early (`aster_forge_tasks`, #820)** — the first
  `UpkeepSteps::drain` (#824) stopped a step at a call that came back short of its limit. A store
  that selects the oldest rows and skips the held ones (the audit log, the mail outbox, sessions,
  verification links, allowance slots, scheduled task events, external flows) ends a call short
  whenever a row at the head of its selection is held, so one held row stopped every run at its
  first call (9,999 of 10,299 rows in the audit catch-up test on PostgreSQL and MySQL). A step now
  goes on while a call deletes anything and stops at a call that deletes nothing, or at the time
  budget.
- **`MissingRequestOrigin` names both client-address middlewares (`aster_forge_middleware`,
  #826)** — its message named only Actix's `ClientAddressMiddleware`; it now names Axum's
  `client_address` too.

- **On `SQLite` an idle task claim takes no writer lock (`aster_forge_tasks`, #809)** — a write
  transaction on `SQLite` begins `IMMEDIATE`, so every idle poll of a lane and of the
  cancellations took the database's writer lock and held back the writers of every other
  connection and process for one empty transaction. Both claims now first read, outside any transaction, whether a task they could
  take exists (the same selection, quarantined rows excluded), and begin the claim's transaction
  only when one does; the locked claim still decides. A lane's row is then created by a claim
  only once a task is due. `PostgreSQL` and `MySQL` are unchanged.

- **Client address resolution reads IPv4-mapped peers and hops as IPv4 (`aster_forge_utils`,
  breaking, #748)** — on a dual-stack listener an IPv4 proxy arrives as `::ffff:10.0.0.5`, which
  did not match a `10.0.0.0/8` entry: its `X-Forwarded-For` chain was ignored and every client
  behind it resolved to the proxy, sharing one rate-limit bucket and backoff source.
  `TrustedProxies::client_address` and `contains` now compare the peer and every hop with
  `IpAddr::to_canonical()`, and `ClientAddress` always holds the canonical form. An entry inside
  `::ffff:0:0/96` could then never match, so `TrustedProxies::parse` refuses it with the new
  `TrustedProxyError::Ipv4Mapped { position }`: write it as IPv4. Nothing untrusted gained trust
  before (the failure was closed).

- **`aster_forge_webdav`: the actix body readers classify a transport overflow like the Axum
  adapter (#688)** — `ensure_empty_body` reported actix's `PayloadError::Overflow` as `ReadFailed`
  and now reports `BodyNotAllowed` (that limit only trips on body data);
  `collect_bounded_body` reported `ReadFailed` and now reports `BodyTooLarge`, as `body_stream`
  already did. Every other payload error stays `ReadFailed`.

- **Opening a database is a `Send` future (#688)** — `DatabaseOpen::open`,
  `DbWriter::attach_reader` and the reader connects held a `&dyn Error` across the retry backoff,
  so a product could not open its database inside a task a multi-threaded runtime spawns.

- **A huge poll interval no longer panics the task consumer runner (#688)** — the runner added
  `TaskConsumer::poll_interval` to the current instant, which panics on overflow; the delay is
  capped at 30 years (tokio's own far-future bound), so such an interval means the timer poll
  never comes.

- **`CursorPage`'s `next_cursor` is inline and nullable in `OpenAPI`** — it referred to its cursor
  type by name. `ApiResponse` renders a page without its generic arguments, so a `String` cursor
  became an unresolved `#/components/schemas/String` (AsterDrive's audit-log lists), and a named
  cursor such as `IdCursor` resolved only if the product registered it. Where utoipa composed the
  page itself, it inlined the cursor and dropped `null`. Now every cursor type is rendered inline
  as `cursor | null`; generated clients see a structural type in place of the cursor's name.

- **`aster_forge_db_migration` finds Forge's PostgreSQL tables in the schema `CREATE` targets
  (#376)** — `run_product_migrations`, `inspect_forge_history` and
  `verify_forge_migrations_applied` looked for `aster_forge_migrations` along the whole
  `search_path`, while the table is created in `current_schema()`. A role with its own schema
  (`search_path = "$user", public`) found another role's `public.aster_forge_migrations` and
  failed with "permission denied" instead of creating and using its own. The check now looks
  only in `current_schema()`, like sea-orm-migration's probes; `test_support::capture_schema`
  captures the table there too. MySQL (`DATABASE()`) and SQLite (`main`) already looked in the
  one schema they create in. Single-schema deployments see no change.
- **The migration run is boxed once (#486)** — `run_product_migrations` nested its whole run,
  down to sqlx, into the caller's future, and a product's startup could exceed the compiler's
  depth limit on Rust 1.95.0 ("queries overflow the depth limit!"). A product's startup future no
  longer depends on how deep Forge and sqlx nest. No API change.
- **`aster_forge_validation` refuses oversized input before normalizing it (#482)** —
  `NormalizedEmail::parse`, `LoginIdentifier::parse`, `UsernamePolicy::parse` and `ascii_domain`
  answer `TooLong` for input over the new `MAX_INPUT_BYTES` (2048) without reading it, and
  `UsernamePolicy::derive` answers `None`. Before, any length was scanned, composed and mapped
  first. The limit is on the submitted spelling and leaves room for the longest spelling of a
  deliverable address; the normalized address still has at most 254 bytes. `validate_email`
  checks its length first. A `UsernamePolicy` whose `max_len` is over the limit does not compile
  in a `const`. `LoginIdentifier` reports the `identifier` field for oversized input.
- **`aster_forge_webdav` protocol fixes against RFC 4918, RFC 3253 and RFC 9110 (#337)** — no
  API changes; what products observe:
  - `execute_recursive_mutation` reports a step that committed with its real status (RFC 4918
    §9.6, §13). If cancellation arrived while the last step's commit was in flight, a DELETE
    that succeeded used to come back as a 207 listing the deleted resource with 503. The
    executor now takes the next step before checking cancellation, so cancellation only stops
    steps that have not run.
  - A file replacing a collection (`Overwrite: T`, RFC 4918 §9.8.4, §9.9.3) gets
    `DavMutationCommand::destination` set to the member's non-collection path (`/to`, not
    `/to/`, and `/dst/same`, not `/dst/same/`). Replacing the mount root with a file stops with
    `DavMutationStop::Backend` before any step runs.
  - `DAV:supported-report-set` and `DAV:supported-live-property-set` list only what the
    capability snapshot allows (RFC 3253 §3.1.4, §3.1.5): a Versionable resource no longer
    advertises `version-tree` or `checked-in`. The same snapshot gate now applies to the
    extension properties PROPFIND `propname` lists.
  - `live_property_requirements` no longer asks for lock records for `DAV:supportedlock`,
    which the snapshot's locking capability decides (RFC 4918 §15.10). Products stop loading
    locks for a PROPFIND that asks only for it.
  - `If-Range` with an HTTP-date always evaluates false (RFC 9110 §13.1.5 with §8.8.2.2): the
    planner knows only the modification time, never that the representation did not change
    twice within that second, so the date is weak and the full `200` representation is sent.
    A matching date used to return `206`. Strong entity-tags behave as before.
  - `DAV:expand-property` with nested `DAV:property` elements replaces every `DAV:href` in a
    structured value with a `DAV:response` and keeps the rest of the value (RFC 3253 §3.8). It
    used to answer such a property with `403` and no value.
  - The `multipart/byteranges` stream yields (`Pending`, after waking itself) on an empty part
    chunk instead of polling the part again within the same poll.
  - `DavCapabilitySnapshot::{methods, supported_methods, supports, dispatches}` and
    `DavCapabilityDeclaration::methods` now document what each set contains.

- **`aster_forge_xml` rejects four documents XML 1.0 and Namespaces in XML forbid (breaking,
  #338)** — the scanner (`validate_xml_input`, `xml_root_local_name`), the documents
  (`BorrowedDocument`, `OwnedDocument`, `ValidatedXml`) and `XmlStreamReader` accepted them all.
  Each rejection is `XmlError::InvalidXml` with a new `XmlSyntaxProblem` naming the rule; the
  scanner still reports `XmlSafetyError::Malformed`.
  - `DuplicateAttribute` (Namespaces §6.3, XML §3.1): two attributes with one expanded name,
    including `a:x` and `b:x` with `a` and `b` bound to one namespace name (compared after
    attribute-value normalization). quick-xml's same-qualified-name duplicate, formerly
    `Attribute`, is this variant too.
  - `ContentOutsideRoot` (XML §2.1 `document`, §2.8 `Misc`): CDATA, a character or entity
    reference, or any character other than the four `S` whitespace characters before or after
    the root. Text outside the root used to be judged by `char::is_whitespace`, so U+00A0 or
    U+2003 passed; non-whitespace text there was `XmlSafetyError::Malformed` and is now this
    variant.
  - `MisplacedDeclaration` (XML §2.8 `prolog`): an XML declaration that is not the first thing in
    the document (after an optional byte order mark), so also a second one. One inside or after
    the root, formerly `XmlSafetyError::Malformed`, is this variant too.
  - `CommentDoubleHyphen` (XML §2.5 `Comment`): a comment containing `--` or ending with `-`.
  Migration: products that match `XmlSyntaxProblem` exhaustively add the four arms; products that
  matched `XmlSafetyError::Malformed` from a document or the stream reader for text outside the
  root match `ContentOutsideRoot`. `ElementRef::descendants` is unchanged; its docs now say it
  yields the element itself first.

- **`aster_forge_xml` applies one namespace-binding rule on every path (breaking, #352)** —
  `XmlStreamReader` checked only what quick-xml's resolver checks (on the raw value), so it
  accepted `xmlns:p=""`, a default namespace of `http://www.w3.org/XML/1998/namespace` or
  `http://www.w3.org/2000/xmlns/`, a reserved namespace name spelled with a character reference,
  and a value that is not a URI reference; the scanner and the documents rejected them. The
  scanner, the documents, the stream reader and `XmlStreamWriter` now call one rule (Namespaces in
  XML 1.0 §3 and §5 on the normalized value) and share one `NCName` character table (XML 1.0
  §2.3); the writer's copies are gone.
  - New `XmlNamespaceBindingProblem` names the rule: `XmlnsPrefixDeclared`, `XmlPrefixRebound`,
    `XmlNamespaceBound`, `XmlnsNamespaceBound`, `PrefixUndeclared`, `InvalidNamespaceName`.
    `xmlns=""` and `xmlns:xml` bound to its own namespace name stay legal.
  - The documents and the stream reader report `XmlError::InvalidXml` with the new
    `XmlSyntaxProblem::NamespaceBinding(problem)`. The documents used to report
    `XmlSafetyError::Malformed`; the stream reader reported quick-xml's four verdicts as
    `XmlSyntaxProblem::Namespace`, which now covers only quick-xml's other namespace errors. The
    scanner still reports `XmlSafetyError::Malformed`.
  - `XmlDataProblem::InvalidNamespaceBinding` carries the problem:
    `InvalidNamespaceBinding(XmlNamespaceBindingProblem)`.
  - The stream reader checks an element's declarations before it resolves the element's and
    attributes' prefixes, so `<p:a xmlns:p=""/>` is `PrefixUndeclared`, as in the documents,
    rather than an unknown prefix.
  Migration: products that match `XmlSyntaxProblem` exhaustively add the `NamespaceBinding` arm;
  products that matched `XmlSafetyError::Malformed` from a document, or
  `XmlSyntaxProblem::Namespace` from the stream reader, for a binding violation match
  `NamespaceBinding`; `XmlDataProblem::InvalidNamespaceBinding` patterns take a field (`(_)`).

- **`aster_forge_xml` stream reader matches the documents on names and namespace names
  (breaking, #354)** — `XmlStreamReader` and the documents (`BorrowedDocument`, `OwnedDocument`,
  `ValidatedXml`) accepted different documents and reported different namespace names:
  - Names: the stream reader now checks every element, attribute and declaration name with the
    scanner's and documents' `QName` rule (XML 1.0 §2.3, Namespaces in XML 1.0 §4, §7). It used to
    accept `<1a/>`, `<a:b:c xmlns:a="urn:a"/>`, `<r xmlns:="urn:x"/>` and similar.
  - Namespace names: every path binds a prefix to the declaration's normalized value (Namespaces
    in XML 1.0 §2.3). `StreamName::namespace()` returns `DAV:` for `xmlns:D="DA&#x56;:"` (it
    returned `DA&#x56;:`), `xmlns:xml` bound to its own namespace name spelled with a character
    reference is accepted on the stream path (it was `XmlPrefixRebound`), and `capture_current`
    declares the normalized namespace names the subtree inherits. The stream reader keeps its own
    scope on quick-xml's `NamespaceResolver` instead of `NsReader`; `XmlStreamReader`'s API is
    unchanged.
  - One problem per rule on every path: `XmlSyntaxProblem::InvalidName` for a name that is not a
    `QName`, and `XmlSyntaxProblem::UnboundPrefix` for an element or attribute prefix with no
    binding in scope, including an element with the `xmlns` prefix (Namespaces §3, §5), which the
    stream reader used to accept. The documents reported both as `XmlSafetyError::Malformed`;
    `XmlSyntaxProblem::UnknownPrefix { of }`, which the stream reader reported, is removed. The
    scanner still reports `XmlSafetyError::Malformed`.
  Migration: products that matched `XmlSyntaxProblem::UnknownPrefix { .. }` match
  `UnboundPrefix`; products that match `XmlSyntaxProblem` exhaustively add `InvalidName` and
  `UnboundPrefix`; products that matched `XmlSafetyError::Malformed` from a document for a bad
  name or an unbound prefix match the new problems. `aster_forge_webdav` maps both to
  `DavXmlError::Malformed` as before.

- **`aster_forge_mail` keeps the SMTP password and mail content out of `Debug` output (#307)** —
  `MailRuntimeSettings` now writes its `Debug` by hand: `smtp_password` shows as
  `Some(<redacted>)` when a password is set (by the same trim rule as `is_ready_for_delivery`)
  and `None` otherwise; every other field is unchanged. `MailMessage` shows its envelope and
  idempotency key with the subject and both bodies as `<redacted>`, `RenderedMail` shows all
  three as `<redacted>`, and `TemplatePlaceholderSet` lists its keys with each value as
  `<redacted>`, since rendered mail can carry one-time codes and links. No API change; only the
  `Debug` text differs.

- **Test containers of a deleted checkout are removed (breaking for `aster_forge_test`, #298)**
  — every reusable suite container now records its checkout directory and suite in the
  `com.astercosm.forge.test.checkout` and `com.astercosm.forge.test.suite` labels, and each
  shared container's `start` first removes, with their anonymous volumes, the labelled
  `aster-test-*` containers whose checkout no longer exists (one Docker list call; containers
  without the label, checkouts that exist or can't be checked are never touched; concurrent
  suites treat an already removed container as removed). Deleted worktrees used to leave their
  containers running until the Docker VM ran out of memory (#288). New:
  `TestContainerSuite::reusable_container` (name, reuse and labels for a product's own image),
  `TestContainerSuite::checkout` and `reap::reap_orphaned_containers`. Migration: remove the
  unlabelled containers of older versions once with the command in the `aster_forge_test`
  documentation; until then `start` panics in a checkout that still has one, naming it, because
  its labelled replacement needs the same name.
- **Scheduled tasks are identified by a validated `ScheduledTaskKey` with an unambiguous id
  (breaking, #223)** — the persisted id was `format!("{namespace}:{task_name}")` over two
  unchecked strings, so `("a:b", "c")` and `("a", "b:c")` shared one row, and an over-long
  namespace or name (64 + 1 + 128 bytes allowed a 193-byte id for a 191-byte column) failed as a
  store error on every claim instead of at startup. Now `aster_forge_tasks::ScheduledTaskKey {
  namespace: ReverseDns, name: ScheduledTaskName }` names a task: `ScheduledTaskName` is one
  reverse-DNS segment of at most 62 bytes (`SCHEDULED_TASK_NAME_MAX_LEN`), neither part can
  contain `:`, and 128 + 1 + 62 = 191 (`SCHEDULED_TASK_ID_MAX_LEN`), so every key's `id()` is
  unambiguous and fits. `ScheduledTaskName::new` and `ScheduledTaskKey::new` are `const fn`s: a
  malformed literal fails to compile; `ScheduledTaskName::parse` checks runtime values.
  `ScheduledTaskCatalogEntry`, `ScheduledTaskClaimRequest` and `ScheduledPeriodicTask` take a
  `key` instead of `namespace`/`task_name`; `ScheduledTaskClaim` carries `key` instead of
  `task_id`/`namespace`/`task_name`. `LeasedScheduledRuntimeConfig::new` takes the namespace and
  the runtime lease id as `ReverseDns` (for example `com.astercosm.drive` and
  `com.astercosm.drive.background-tasks`). A runtime task kind's wire value is now a validated
  name: `RegisteredRuntimeTaskKind::as_str` is replaced by `wire_value(self) -> &'static
  ScheduledTaskName`, and `runtime_task_registry!` generates `wire_value(kind)` (replacing
  `as_str(kind)`; use `wire_value(kind).as_str()` for the string) whose values are built in
  `static`s, so a wire value that is not a valid name fails to compile.
  `ScheduledRuntimeTaskGroup::scheduled` builds the key from it and returns `()`: registration
  cannot fail, so a service can never start without one of its scheduled tasks.
  `ScheduledTaskField` loses `Namespace`, `TaskName` and `TaskId`. The unreleased entry `com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks` changes in
  place: `namespace` widens to 128 bytes and `task_name` narrows to 62.
  `aster_forge_tasks::legacy::import` takes the product's `NamespaceRename`s (`aster_drive` →
  `com.astercosm.drive`) and returns a `ScheduledTaskImport`: it checks every legacy row first and
  reports unmapped namespaces, invalid names and rows that would share a key
  (`ScheduledTaskImportError`) without changing anything, never merging; then it renames the rows
  and copies them. Migration: declare the namespace and lease id as `ReverseDns` constants, implement
  `RegisteredRuntimeTaskKind::wire_value` by delegating to the registry module's `wire_value`
  (call sites of the module's `as_str(kind)` use `wire_value(kind).as_str()`), drop any handling
  of a `scheduled(...)` result, and pass the namespace renames to `legacy::import`. Tested on
  SQLite, PostgreSQL and MySQL: limits at and one over, compile-fail literals and registry wire
  values (mutation-checked), distinct keys
  as distinct rows, the longest key filling the id column, and every import refusal leaving the
  legacy rows unchanged.
- **The shared MySQL test container drops databases left by exited test processes (breaking for
  `aster_forge_test`)** — `MysqlTestContainer::start` now drops the per-test databases that
  processes of earlier runs registered and never dropped (never a live process's, never a
  suite-scoped fixture), then forgets them, as the PostgreSQL container already did. They used to
  stay registered and on the server; `MysqlTestContainer::stale_resources()` is removed, since
  nothing is left for a product to clean up.

- **Runtime lease owner ids compare byte for byte on MySQL** — `aster_forge_runtime_leases.owner_id`
  was a plain `varchar(191)`, so under MySQL's default case-insensitive collation the takeover's
  compare-and-set matched an owner id differing only in case: a claimant `NODE-A` that had read
  `node-a`'s expired lease took it over even after `node-a` renewed it. The column now uses the
  binary key type of `lease_id` (`utf8mb4_0900_bin`), so the takeover and the fence conditions
  compare exactly, as the store's own checks always did. The entry
  `com.astercosm.forge.runtime/m20261204_000001_runtime_leases` is unreleased and changed in place.
  A test pauses the takeover between its read and its compare-and-set while the holder renews, on
  SQLite, PostgreSQL and MySQL.

- **A first runtime lease acquisition can no longer skip a generation or fail while holding the
  lease (#211; timestamp precision changes)** — `RuntimeLeaseDbStore::try_acquire` inserted a new
  lease row with `ActiveModel::insert`, which on backends without `RETURNING` (MySQL, and SQLite
  unless sea-orm's `sqlite-use-returning-for-3_35` was unified in) inserts and then reads the row
  back. Any insert error, including a failed read-back after the insert had committed, sent the
  claim into the takeover path: it found the claimant's own row and bumped its generation to 2,
  skipping a fence value, and when that read failed too the claimant got an error while holding
  the lease. The first acquisition is now one `INSERT` and returns generation 1 with nothing after
  it touching the database; only a duplicate key takes the takeover path, and any other insert
  error is returned as it is. Every timestamp the store writes or compares (`now`, `expires_at`
  of acquire, renew and release) is now truncated to microseconds, so all three backends store,
  compare and return the same values: SQLite used to keep nanoseconds. A test pauses the
  acquisition after its insert while readers are locked out, on SQLite, PostgreSQL and MySQL, and
  checks the stored row against a fresh read.

- **An audit create can no longer report a stored row as failed (#211; `created_at` precision
  changes)** — `AuditLogStore::create` and `create_in` used `ActiveModel::insert`, which on
  backends without `RETURNING` (MySQL, and SQLite unless sea-orm's `sqlite-use-returning-for-3_35`
  was unified in) inserts and then reads the row back. When the insert had committed and the
  read-back failed (lock timeout, dropped connection), the caller got a retryable
  `Database(..)` and a retry stored the entry twice. The create is now one `INSERT`; the returned
  `AuditLogEntry` is built from the request and the id the insert reported, and nothing after the
  insert can fail. `created_at` is now truncated to microseconds before every write (`create`,
  `create_many`, the writer), so all three backends store and return the same value: SQLite used
  to keep nanoseconds, and PostgreSQL's driver rounded pre-2000 sub-microsecond times up. A test
  pauses the create after its insert while readers are locked out, on SQLite, PostgreSQL and
  MySQL, and checks the returned entries against a fresh read.
- **Memory cache writes no longer lose to a racing increment** — `MemoryCache::delete`,
  `delete_many`, `take_bytes`, `set_bytes` and `invalidate_prefix` used moka's plain `remove` and
  `insert`, which do not take the per-key lock `increment` computes under, so an increment that
  read a counter before the write stored its sum afterwards and undid the write. A login-backoff
  reset racing a failure could keep every earlier failure. All byte-cache writes now go through
  the same per-key compute, and the increment contract (memory and Redis) checks that delete,
  take and set racing an increment end in one of the two sequential orders. Each value is built
  under the key lock, so a write that waited for it keeps its full TTL, and the stored bytes are
  shared, so moka's clone of the value on each write and read no longer copies the payload.
- **A mail outbox create can no longer report a queued mail as failed (#211; timestamp
  precision changes)** — `MailOutboxStore::create` and `create_in` used `ActiveModel::insert`,
  which on backends without `RETURNING` (MySQL, and SQLite unless sea-orm's
  `sqlite-use-returning-for-3_35` was unified in) inserts and then reads the row back. When the
  insert had committed and the read-back failed (lock timeout, dropped connection), the caller got
  a retryable `Database(..)`, and a retry queued the same mail again, so it was sent twice. The
  create is now one `INSERT`; the returned `MailOutboxEntry` is built from the request and the id
  the insert reported, and nothing after the insert can fail. `next_attempt_at` and `now` are now
  truncated to microseconds before they are written, and so is every clock reading
  `dispatch_due` writes, so all three backends store and return the same value and the claimed
  row `deliver` receives equals a fresh read (SQLite used to keep nanoseconds; MySQL rounds and
  PostgreSQL's driver truncates toward 2000-01-01). A timestamp inside a leap second (chrono's
  `23:59:60`) is never written, because the backends store it differently (SQLite keeps it,
  PostgreSQL stores the next second, MySQL refuses it): a request whose `next_attempt_at` or
  `now` falls inside one is refused with the new `InvalidEntry { field:
  MailOutboxField::NextAttemptAt | Now, problem: MailOutboxFieldProblem::Timestamp(LeapSecond) }`
  and writes nothing, and a `dispatch_due` clock reading never falls inside one (the
  `aster_forge_utils::time::Clock` contract, #219). A lost response to the insert itself still
  leaves the outcome unknown
  (#232 makes a retry with the same idempotency key safe). Migration: none at call sites; code
  that compared a returned entry or delivered row with a sub-microsecond input now sees the
  truncated value. A test pauses the create after its insert and deletes the row in the same
  transaction, so a read-back would fail, on SQLite, PostgreSQL and MySQL, and returned and
  claimed rows are checked against a fresh read; another checks leap-second requests and clock
  readings on all three.
- **A scheduled task ensure can no longer report a catalogued task as failed (#211)** —
  `ScheduledTaskDbStore::ensure_scheduled_task` inserted a new catalog row with
  `ActiveModel::insert`, which on backends without `RETURNING` (MySQL, and SQLite unless sea-orm's
  `sqlite-use-returning-for-3_35` was unified in) inserts and then reads the row back. When the
  insert had committed and the read-back failed (lock timeout, dropped connection), the ensure
  returned `Database(..)` and the scheduled runtime skipped that tick with a warning. The first
  ensure is now one `INSERT` with nothing after it touching the database; an existing task is
  still read once and updated only when its display name changed (its schedule is kept), and that
  update is no longer read back either. Nothing returned the row: the trait method returns `()`.
  Tests pause the ensure after its insert while readers are locked out and record that the first
  ensure is exactly one `INSERT`, on SQLite, PostgreSQL and MySQL.

- **Mail outbox completion is fenced on the claim, and dispatch delivers the claimed row
  (breaking, #204)** — `MailOutboxStore::dispatch_due` claimed a listed row by `id` and then
  delivered the listed snapshot, so a row retried by another dispatcher in between was delivered
  with a stale `attempt_count` and could exceed `max_attempts`; and `mark_sent` / `mark_retry` /
  `mark_failed` matched only `id` and `status = Processing`, so a claimant whose row had gone
  stale and been taken over could overwrite the takeover (a stale `mark_failed` even cleared the
  payload the takeover was delivering). Every claim and mark now moves the row's new
  `state_version` on in the same conditional `UPDATE`: a claim succeeds only if the row still
  carries the version it was listed with, and each mark, every `mark_sent` retry included, writes
  only while the row carries the claim's version. A version rather than `processing_started_at`,
  because an integer compare is exact on every backend and needs no clock monotonicity, timestamp
  precision or `processing_stale_secs > 0`. A lost claim writes nothing, the takeover's outcome
  stands, and the pass counts it in the new `DispatchStats::claims_lost` without calling
  `on_sent` or `on_failed`. The generic dispatcher changes with it: `dispatch_mail_outbox`'s claim
  callback takes the listed row and returns `Option<MailOutboxClaim<R, F>>` (the claimed row and
  its fence, new); the mark callbacks take the fence instead of the id and return
  `MailOutboxMark` (`Applied` / `ClaimLost`, new) instead of `bool`, as does `retry_mark_sent`,
  which stops at `ClaimLost`. The table gains `state_version` (`NOT NULL DEFAULT 0`) in its
  unreleased create entry, so imported rows start at version 0. Migration: products on
  `dispatch_due` add `claims_lost: _` where they destructure `DispatchStats`; products with
  their own outbox table add a fence to their claim and marks and adapt the callbacks. Tested on
  SQLite, PostgreSQL and MySQL with injected-clock interleavings of two dispatch passes.
- **Raw credentials containing `%` round-trip exactly** —
  `aster_forge_utils::url::url_with_credentials` escapes `%` before setting the userinfo, so a raw
  password such as `raw%2F` reaches the consumer (Redis, a database URL) as `raw%2F` instead of
  being decoded to `raw/`. Affects every `Credentials` endpoint of cache, events and config.
- **Choosing native TLS no longer also compiles rustls (#166)** — `redis-native-tls` in
  `aster_forge_events`, `aster_forge_cache` and `aster_forge_test` forwarded
  `redis/tokio-native-tls-comp` next to a crate feature named `redis`, so Cargo enabled that rustls
  feature too and redis-rs used rustls; those features are now gone, replaced by the choice on
  `aster_forge_redis`. `aster_forge_config`'s `sea-orm-native-tls` did the same with its `sea-orm`
  feature, which compiled both sqlx stacks; both features are removed with the system config
  table move (#172).

- **Email policy domains match Unicode domains** —
  `normalized_email_and_domain` returns the domain in its ASCII (punycode)
  form, the form policy domains must be written in, so `user@bücher.example`
  now matches a `xn--bcher-kva.example` entry instead of never matching.
  `validate_email` also rejects empty domain labels (`example.com.`,
  `.example.com`, `example..com`), which previously let a trailing dot
  escape an exact `example.com` entry and register a second spelling of one
  address. (#157)

- **Axum WebDAV body limits classified by type (breaking for `axum` users)** —
  `aster_forge_webdav::transport::axum::prepare_request_body` no longer decides between
  `BodyTooLarge` and `ReadFailed` by searching the read error's text for
  "length limit", so a reworded axum or http-body-util message can no longer
  turn an oversized body (413) into a read failure (400), and a read error
  that merely mentions a length limit stays a read failure. The adapter
  enforces its own limit while the body streams in, like the Actix adapter:
  exactly `maximum` bytes are accepted and the chunk that crosses it ends the
  read. A limit applied upstream (`http_body_util::Limited`, as installed by
  axum's `with_limited_body` under `DefaultBodyLimit` or by tower-http's
  `RequestBodyLimitLayer`) is recognised by finding `LengthLimitError` in
  the error's source chain. Under the `Empty` policy, a body longer than one
  byte now returns `BodyNotAllowed` (415) as documented, not `ReadFailed`.
  The adapter's duplicate `axum::DavBodyError` is removed: it returns the
  crate's `DavBodyError`, which `body_error_response` maps to 400/413/415.
  Rust CI now runs the crate's Actix and Axum adapter tests, which the
  default-feature run skipped. (#137)
- **Stable Clippy with all features** — `assert_is_empty` in middleware,
  metrics and audit tests, the needless `async` on the OTLP exporter's
  `export` (now a ready future: the blocking send already runs on the
  periodic reader's thread). (#130)
- **Audit writer rejections carry no record (breaking)** — `AuditWriter::record`
  returns `AuditRecordError` (`Invalid(DbError)`, `NotRunning`, `Full`,
  `DirectFailed(WriteFailure<DbError>)`) instead of the generic
  `RecordError<AuditLogCreate, DbError>`, which handed the ~230-byte record back
  by value. No caller used the returned record, and logging the old error
  Debug-printed the whole request, details included. The rejected record is
  dropped; callers must not retry or write it another way (after
  `DirectFailed` the writer may still persist it). The error stays small
  (asserted), so stable Clippy's `result_large_err` no longer fires.
  `aster_forge_runtime::RecordError` is unchanged. (#130)
- **Master CI runs no longer cancel each other** — `cloud-files.yml` and
  `template.yml` keyed their concurrency group on the caller's workflow and
  ref, so a newer master push cancelled the previous push's Cloud Files job
  and failed its Required Rust CI gate. Push runs now key on the commit, like
  `rust.yml`. (#117)

- **Rate-limit memory growth (security)** — Keyed rate limiters no longer keep
  one bucket per key forever unless the product remembers to sweep them. The
  Actix `RateLimiterConfig`, the Axum `IpRateLimitConfig` and
  `KeyedRateLimitConfig`, and `NormalizedStringRateLimiter` now sweep expired
  buckets on the check path: the last sweep time lives in an atomic and, once
  the quota's replenish period (at least one second, `sweep_interval`) has
  passed, one caller wins a compare-exchange and runs `retain_recent`. No
  runtime or task is involved, live buckets keep their remaining quota, and
  rotating client IPs or usernames now hold at most a few periods' worth of
  keys. `retain_recent()` stays public for explicit control but products no
  longer need to call it. There is deliberately no hard key cap (governor's
  store has no cheap capacity API and the over-capacity policy is a product
  availability choice); the crate docs explain why. `IpRateLimitConfig`,
  `KeyedRateLimitConfig` and `NormalizedStringRateLimiter` gain a defaulted
  clock parameter and `with_clock` constructors for deterministic tests;
  existing `new(...)` and `from_fn_with_state(config, ip_rate_limit)` call
  sites compile unchanged.
  Downstream: AsterDrive can delete its manual WebDAV `retain_recent` sweep;
  AsterYggdrasil needs no wiring.

### Security

- **ecdsa 0.17.1 (RUSTSEC-2026-0675).** The lock moves `ecdsa` from 0.17.0 to the patched 0.17.1.
  It reaches Forge only through `openidconnect`'s P-256 and P-384 (`aster_forge_external_auth`,
  feature `oidc`). Forge has no P-521 signing path, so it was not affected.

- **cookie 0.16 and h2 0.3 leave Forge's dependency graph.** The workspace `actix-web` dependency
  enables no default features, and each crate names what it uses. `aster_forge_middleware`'s
  `actix` feature reads the CSRF cookie through actix-web 4.21's `cookies-0_18` (cookie 0.18.3)
  instead of the default `cookies` (cookie 0.16, RUSTSEC-2026-0594); the cookie is still
  percent-decoded and the double-submit check is unchanged. Forge no longer compiles actix-web's
  `cookies`, `http2` (h2 0.3, RUSTSEC-2026-0258), `compress-*`, `compat` or `ws` for a product:
  a product that uses them enables them on its own `actix-web` dependency. Products should switch
  their own cookie handling to `cookies-0_18` as well, or cookie 0.16 stays in their graph. The
  service template now lists its actix-web features (compression and macros, without `cookies`,
  `http2`, `compat` or `ws`: generated services speak HTTP/1.1 behind the gateway or CDN that
  terminates HTTP/2), so h2 0.3 leaves it too and its audit exception is removed; it also moves
  to `tikv-jemallocator` 0.8 to match Forge's `tikv-jemalloc-ctl` 0.8. The two cargo-deny exceptions are removed; the rsa exception
  (RUSTSEC-2023-0071) is rescoped to openidconnect 4.1.

## [2026-11-23 batch] - 2026-11-23

Changes since `da09ee6b6ae57baba3a423438305e927ea51e475`. This batch selects
28 changed crates, including their affected internal consumers. Each advances
by one alpha version; the other seven crates retain their published versions.

### Added

- **Audit recovery files** — Preserve stopped writers' unconfirmed audit records in
  versioned private JSON for database reconciliation. Shutdown helpers retain the
  service failure and report incomplete drain even when preservation succeeds;
  records are never replayed automatically.
- **Reusable schema fixtures** — PostgreSQL/MySQL test containers reuse migrated
  template databases by schema fingerprint and producer version, with locked
  rebuilds, bounded connection probes and interrupted-build cleanup. Products retain
  migration, seed, naming and fingerprint ownership.

### Changed

- **TLS backend selection** — Keep rustls as the default for SMTP, Redis and
  SeaORM consumers while exposing explicit `native-tls` features alongside the
  existing HTTP, external-auth and OTLP choices. The workspace default graph
  now fails CI if `native-tls` is pulled in accidentally.
- **Metrics profile identity** — Use `astercosm-metrics/v1` as the shared
  schema token and document reverse-DNS product namespaces such as
  `com.astercosm.drive`; the product still supplies its own namespace through
  `with_profile`.
- **Configuration validation (breaking)** — Add an unconditional section-validation
  derive and a shared `load_config` pipeline. Forge-owned sections and product
  sections must implement `ValidatableConfig`; root configurations retain an
  explicit cross-section `validate` step.
- **Observability configuration (breaking)** — Provide reusable metrics identity,
  Prometheus/OTLP settings, bounded validation, and validated provider/recorder
  assembly for downstream products. `MetricsIdentity` implements `ValidatableConfig`;
  `MetricError::InvalidConfiguration(String)` retains field and constraint diagnostics
  across loader and direct-provider entrypoints and is no longer a Copy/unit variant.
- **Public API documentation** — Complete API rustdoc and enable the workspace
  `missing_docs` lint; clarify password verification timing contracts.

### Fixed

- **Panic filesystem side effects** — Linux private report writers require existing
  ancestor directories, so installing the default hook cannot create `data/`.
  Explicit bootstrap may create that directory before installing a new writer.
  Filesystem behavior is checked on Linux, macOS and Windows before release gates.

## [2026-11-21 batch] - 2026-11-21

The 31-crate release recorded by `da09ee6b6ae57baba3a423438305e927ea51e475`.

### Added

- **Release automation** — Detect manually versioned, unpublished crates and
  open a release PR containing format-preserving dependency pin updates and an
  explicit release plan. Validate committed lock contents, affected consumers,
  normalized archives and versioned development dependency ordering;
  archive verification compiles each normalized package without relying on
  unarchived sibling test fixtures. Dispatch publication through a crates.io-supported event only after both
  exact-merge CI workflows pass, repeating review and CI gates before requesting
  credentials. Interrupted publication
  can resume without re-uploading existing versions. Downstream package versions
  and security release scope remain maintainer-owned.

### Changed

- **Panic timestamp dependency** — Generate the default UTC millisecond panic
  timestamp with workspace-owned `time`; out-of-range system clocks report an
  unavailable marker without panicking inside the hook. Public APIs, task/runtime
  timestamps, database entities and encodings, WebDAV and the service template
  retain chrono. Track the broader migration in #75 and explicitly accept the
  unmaintained advisory RUSTSEC-2026-0543 until direct/upstream adoption is ready.
- **Dependency refresh** — Run `cargo upgrade --incompatible allow --pinned allow`
  and `cargo update`, including Actix Web 4.20, fuser 0.19, SQLx 0.9.1 and
  libsqlite3-sys 0.40. Linux FUSE accepts the new callback parameters and rejects
  ownership/privilege requests the fixed mount policy cannot represent.
  Remove unused dependency declarations and enable optional logging/HTTP
  dependencies only through their owning features.
- **Affected package versions** — Increment each of the 31 affected publishable
  crates by one alpha release and synchronize exact workspace dependency pins.
  Macros, API-doc macros and validation retain their versions. Versions record
  release intent; publication remains a separate reviewed step.
- **Daily security audit** — Run at 09:17 UTC every day instead of every Monday;
  manual dispatch remains available.

### Security

- **SMTP dependency fixes** — Require lettre >=0.11.24 to address
  RUSTSEC-2026-0560 through RUSTSEC-2026-0565 (STARTTLS response injection,
  dot-stuffing, whitespace EHLO panic, quoted-recipient routing, display-name
  panic and unbounded SMTP reply buffering). Add message/recipient, EHLO, bounded-response, STARTTLS-injection and
  bare-newline/chunk-boundary dot-stuffing regression tests.
- **Audit exceptions** — Remove the resolved libsqlite3-sys and crypto-bigint
  exceptions after dependency updates. Retain the scoped RSA, h2, paste and
  testcontainers tar exceptions with current dependency evidence, and record a
  scoped chrono maintenance exception linked to #75; this is accepted risk,
  not remediation.

### Fixed

- **Concurrent private lock creation on macOS** — Retry one transient ENOENT
  from descriptor-relative O_CREAT|O_NOFOLLOW before applying the same file
  identity/ownership checks, preventing false container-lock failures.

## [2026-11-17 batch] - 2026-11-17

Cumulative package changes since the first bulk release. This batch publishes
17 crate versions; the other 17 retain their already-published versions. Crates
continue to own their versions independently.

### Added

- **Bounded process execution** — Add `aster_forge_process` for direct child execution with bounded pipe capture, optional stdin/environment control, cancellation and deadlines, and owned Unix process-group / Windows Job Object cleanup. Product adapters retain retry, error-mapping, logging, and side-effect policy.

### Fixed

- **Process-tree completion** — Separate direct-child exit from tree cleanup, terminate descendants before waiting on inherited output pipes, and reap children before confirming Unix process groups or Windows Jobs are empty. Windows completion uses the Job's active-process count and closes setup handles on every exit path. Cleanup failures are explicit in `ProcessOutcome`.

### Changed

- **Published crate versions** — Publish `0.1.0-alpha.3` for auth, external-auth,
  middleware, observability, test-support, audit, database and metrics, and
  `0.1.0-alpha.2` for cache, config, events, tasks, utils, WebDAV, runtime, XML and
  mail. The eleven direct updates include JWT 12 error handling, Redis 1.8.2 /
  rand 0.10.4 / Actix Web 4.19 dependency requirements, and the PostgreSQL-only
  test-support cleanup gate. Runtime, XML, mail, metrics, database and audit are
  explicitly republished to align exact internal dependencies and avoid old/new
  utils resolution conflicts; their public APIs are unchanged. Other package
  versions stay unchanged. All 17 versions are available on crates.io.

- **Dependency refresh** — Upgrade compatible workspace dependencies and move the JWT backend to `jsonwebtoken` 12.0.0. The auth adapter now handles the upstream fallible signing-key constructors while preserving the existing token contract and backend isolation.

- **CI selection** — Validate changed crates and their transitive workspace dependents on pushes and PRs, with separate reusable workflows for panic, process, authentication, HTTP/crypto, XML fuzzing and native Cloud Files. Keep a stable aggregate check; run workspace coverage and the complete regression suite weekly or manually. Generated service checks use the current Forge checkout.

- **Workspace dependencies** — Centralize member dependency versions while preserving per-consumer features and default-feature boundaries. Upgrade Actix Web to 4.19.0 / Actix HTTP to 3.21.0 and refresh Rust 1.95-compatible locked dependencies.

- **Panic reporting (breaking)** — Separate sensitive reports from public human/silent/custom diagnostics; inject product report writers, JSON sinks and timestamp policy. Default timestamps are UTC RFC3339; failed writes never expose raw reports on stderr. Linux private files reject symlinks, unsafe permissions and hard links; other platforms, including macOS where ACLs are not validated, require a product writer. Installation now happens once without chaining prior hooks or replacing later host hooks. Public config literals/trait derives and the install return type change; callbacks must not panic or block.

- **HTTP and crypto features (breaking; ten affected crates advance to alpha.2)** — HTTP consumers explicitly select request encodings, streaming, blocking, HTTP/2, charset, system proxy and TLS backends. Rustls supports AWS-LC, ring or an application-installed provider; async/blocking TLS selection preserves certificate and hostname verification. Bounded reads no longer require streaming or futures executors. Crypto consumers select Argon2 password hashing, SHA-256, HMAC-SHA256 and the existing secret-envelope format independently. Update consumer features instead of relying on workspace unification; authentication and OTLP retain an explicit, replaceable rustls/AWS-LC default.

## [0.1.0-alpha.1] - 2026-11-11

### Added

- First crates.io alpha release of all 33 AsterForge workspace crates. Each crate owns its version independently; this release uses `0.1.0-alpha.1` throughout, explicit internal dependency versions, and package README metadata.

- Product-neutral `aster_forge_macros::wire_enum!` generates string protocol enums with exact known-value mapping, lossless unknown strings, Serde support, and compile-time rejection of duplicate wire values. Consumers retain protocol and execution policy.

- Correlated local task/transaction diagnostics with consumer instance, trigger, capacity, claim sequence and timing, task lease identity, real transaction caller, phase timing and safe outcomes. Spawned work preserves context; idle polling stays at TRACE and raw handler/callback errors are omitted.

- Framework-neutral typed REST envelopes in `aster_forge_api::response`, preserving omitted data, explicit null, empty-object responses and optional typed error diagnostics. Product-defined codes are checked against success/error state during construction and deserialization; OpenAPI supports multiple codes/DTOs and nested references.
- Complete Axum HTTP middleware adapters for CSRF, runtime CORS, trusted-proxy client IPs, and IP/keyed rate limits. Actix/Axum CORS supports typed policy-rejection response factories, preserving product responses and required Vary fields while removing stale CORS grants; default empty 403 responses and request/response error classifications remain unchanged. Framework-neutral CSRF and keyed rate limiting are available under `aster_forge_middleware::shared` without enabling Actix. Compilable Actix and Axum examples demonstrate product policy and error boundaries.

### Changed

- **Outbound HTTP transport (breaking)** — Centralize async and blocking reqwest construction in `aster_forge_http`, with redirect/retry rejection, explicit proxy/TLS/timeouts and request observation through response headers. External-auth runtime configs add an optional product-owned HTTP client; update config literals and inject product transport policy. OTLP and Mailpit use the same factory.

- **Task consumers (breaking)** — Separate continuously replenished, capacity-bounded durable consumers from singleton scheduling. Replace the claim-store API with one atomic quota/selection/fenced-claim transaction, remove `fast_continue`, and rename singleton `.worker()` to `.singleton_worker()`. Named lifecycle groups expose per-runner liveness/readiness. Claim, release and handler tasks progress independently, retain bounded polling backoff, and are aborted and joined after drain/cooperative cancellation deadlines; unknown claims and uncooperative work retain leases until expiry. Typed heartbeat cancellation and renewal deadlines wake pending I/O; execution retains heartbeat renewal through result/control I/O, acknowledges reclaimed canceled work without invoking handlers, and confirms the persisted success/token fence before reporting success. Products must implement `confirm_task_succeeded` and atomically fence retry/failure/release writes against persisted cancellation when migrating execution stores. Products own cancellation permissions, states, and committed-output checkpoints. Add bounded queue-age and lease-takeover metrics. Consumers now implement `wakeup()` with instance-owned broadcast `TaskWakeup` subscriptions instead of competing notification futures; enqueue/config changes reach every subscribed lane and remain pending through in-flight claims. Migrate stores, execution adapters, handlers, components and downstreams together.

- **Aster Metrics v1 (breaking)** — Adopt OTel HTTP/DB/process instruments, seconds-based cumulative CPU, native memory/pool snapshots, versioned resource identity with independent product-defined node mode (`aster.node.mode` / `aster_node_mode`) and process role, standard Prometheus translation and `target_info`. HTTP adapters observe response-body completion/cancellation, complete HEAD without false cancellation, omit unmatched routes, and retain integer status attributes in OTLP. Pool sampling requires an application-unique static identity; registration rejects both OTel and translated Prometheus name collisions. Shared extensions move to `aster.*`; update dashboards/rules with the application revision. No legacy series aliases or duplicate instrumentation.
- Authentication key-length failures now return `AuthError::KeyTooShort` instead of `InvalidPolicy` for HMAC construction and algorithm-specific issuance/verification. Products can use the public `JwtAlgorithm::minimum_key_bytes()` to validate configuration at startup; exhaustive error mappings must handle the new variant.
- Trusted-proxy middleware documentation and adapter tests now match the existing right-to-left `X-Forwarded-For` trust walk, stopping at the first untrusted hop rather than accepting a spoofable leftmost value.
- Upgrade system sampling to `sysinfo` 0.40, retaining Rust 1.95 as the minimum. Failed system initialization retries on the next sampling interval while uptime, allocator, and exporter diagnostics continue to update.
- Move the documentation site and Rust API reference to `https://forge.docs.astercosm.com/`; `https://forge.astercosm.com/` is the product landing page. Existing documentation paths are retained.

- Upgrade `parking_lot` to 0.13.0. It retains Rust 1.95 as its minimum and removes automatic eventual fairness; fair unlocking is now explicit through the fair-unlock APIs.
- The Actix service template uses the shared `{code,msg,data?,error?}` envelope for API 404 responses. HTTP status and health probe payloads stay product-owned; generated OpenAPI/SDK artifacts describe the new template contract. Its HTTP client preserves typed-envelope JSON and reports non-JSON HTTP failures with their original status.
- System configuration persistence now uses `upsert_prevalidated` on bindings, stores, and free functions to make caller validation explicit. Rename existing `upsert` calls accordingly; validate logical values before any secret encoding. `ConfigRegistry::validate_value` is now `validate_value_structure`, while `normalize_value` remains the full validation pipeline.
- Rate-limit retry delays round all fractional seconds upward. Missing direct peers share a localhost quota bucket and cannot establish trust for forwarded headers.
- Runtime CORS preserves all `Vary` values, merges names case-insensitively, and respects `Vary: *`.
- Axum security headers only fill missing values, preserving product policies such as `Referrer-Policy: no-referrer`. Both transports generate a fresh UUID v4 request ID regardless of inbound request headers.

### Fixed

- Failed configuration reloads and connection reconciliations retry with bounded backoff even when no new notification or reconnect occurs. Recovery work is coalesced, and shutdown cancels retry waits and active callbacks.

### Security

- Upgrade Actix Web to 4.18.2 and locked Actix HTTP to 3.20.3, closing the request decompression and chunked-trailer advisories. Refresh Rust 1.95-compatible dependencies and OIDC 4.1.0, update the service template, and remove its obsolete proc-macro-error2 exception; audit exceptions explicitly distinguish unresolved upstream cryptography/HTTP2 risks from the test-only tar maintenance warning.

- Mail outbox diagnostics escape recipient, template and failure text on every retry/permanent-failure and persistence-error path, including historical rows. Email validation rejects control characters before trimming.

- **Bounded XML and WebDAV (breaking)** — Add an independent active-namespace quota (128 by default), count namespace declarations in embedded-subtree limits, and avoid pairwise writer attribute checks. PROPFIND/version-tree selectors deduplicate expanded names and bound copied bytes; property composers now require explicit `DavPropertyMaterializationLimits`. PATCH enforces immutable/checked-in version rules and returns the automatic checkout/checkin action for product transactions.
- **Persistence and identity boundaries** — Reject unsafe blob shards and Windows drive-qualified object keys; fence macOS content reads to the engine scope. Audit records validate before admission and return `RecordError::Invalid` without blocking valid records. Configuration updates and default seeding reject collation aliases before modifying the conflicting row and preserve system visibility; database diagnostics redact credential-bearing URLs and overlapping raw/encoded userinfo. Migration helpers quote extension/index identifiers as data.
- **External auth provider destinations (breaking)** — Dedicated Google, GitHub and QQ drivers use official destinations unconditionally. Use generic OIDC/OAuth2 for custom issuers or compatible services. Provider-option diagnostics omit rejected documents; mail diagnostic fields escape control characters. Scope/domain deduplication, mail fallback parsing and saturated cache reservations avoid repeated full scans while preserving order, fallback and TTL semantics.
- **HTTP and local state boundaries** — Both HTTP transports combine repeated forwarding fields before trusted-proxy resolution; an active CORS policy disabling credentials removes inherited credential headers. Unix test state uses verified per-user directories, non-truncating no-follow locks and private atomic files. The Linux memory example uses the same state-file mechanics, replaces restored ledgers with private files before mounting, and bounds documents to 16 MiB with 1 MiB upload chunks; it remains a synthetic adapter.

[Unreleased]: https://github.com/AsterCommunity/AsterForge/compare/b0c0e306e5c8cd299c04da5ff0b946b6f019e06e...HEAD
[2026-11-23 batch]: https://github.com/AsterCommunity/AsterForge/compare/da09ee6b6ae57baba3a423438305e927ea51e475...b0c0e306e5c8cd299c04da5ff0b946b6f019e06e
[2026-11-21 batch]: https://github.com/AsterCommunity/AsterForge/compare/964540389db08b070b24bcfb24cd353576a07932...da09ee6b6ae57baba3a423438305e927ea51e475
[2026-11-17 batch]: https://github.com/AsterCommunity/AsterForge/compare/0030ea4083e8739b176ec0cc0edf2ee1fae5f920...964540389db08b070b24bcfb24cd353576a07932
[0.1.0-alpha.1]: https://github.com/AsterCommunity/AsterForge/commit/0030ea4083e8739b176ec0cc0edf2ee1fae5f920
