---
title: "Adoption Cost"
---

What a product pays to adopt each Forge area, counted from the product's code. The numbers show complexity that leaks out of Forge before the next product hits it: a hook every product must write, a lock-stage type in a signature, a gap that stops a product from compiling ([#691](https://github.com/AsterCommunity/AsterForge/issues/691)).

## The measure

| Measure | How it is counted |
|---|---|
| Hooks / trait methods | Product `impl <Forge trait> for …` blocks outside tests: methods (associated types and consts listed separately) and the block's lines. |
| Glue lines | Code lines (non-blank, not `//` comments) of the product modules that only adapt Forge: hook impls, mapping between Forge and product types, store and component wiring, and the `From<Forge error>` impls in `src/errors.rs`. Product rules are left out. Whole files are counted, so a module that also holds a little product logic makes the number an upper bound. The files are listed per product. |
| Generics and stage types | Forge generic types the product names with arguments, and lock-stage types (`aster_forge_auth::stage::*`, `H: Holder`, `advance::<S>()`), by grep. |
| Features | The Forge features the product turns on in its `Cargo.toml` files. |
| Forge gaps | Issues opened against Forge during the adoption, each with the product call site that hit it. |
| Workarounds | `TODO(forge-…)` markers left in the product. |

A product's table has one row per area (auth accounts, auth flows, external sign-in, sessions, mfa, mail, tasks, runtime, config, db, audit, webdav), the date, and the Forge revision it compiles against.

## AsterYggdrasil (adoption in progress, 2026-12-11)

**In progress.** The adoption isn't finished: the branches below don't compile together yet (PR1 to PR5 form one compile group), the external sign-in flows and MFA aren't adopted, and K11 ([#679](https://github.com/AsterCommunity/AsterForge/pull/679), merged on Forge master after the revision measured here) changes three hook answers. The table is redone when the adoption ends.

- Forge measured against: master `ac4a413b` (2026-12-11, `0.1.0-beta.1` unreleased), the checkout the product builds against through a `[patch.crates-io]` file.
- Product base: AsterYggdrasil master `46a263fd`.
- Each area is measured at the head of the branch that owns it. The branches are stacked but not yet merged into each other, so no single head has every area.

| PR | Branch | Head measured | Areas |
|---|---|---|---|
| PR1 base | `feat/forge-beta1-base` | `b5dd400d` | db |
| PR1b config | `feat/forge-beta1-config` | `e21f944f` | config (registry) |
| PR2 runtime | `feat/forge-beta1-runtime` | `95c25302` | runtime, tasks, mail, audit, config (contains PR1 and PR1b) |
| PR3 account import | `feat/forge-beta1-account-import` | `c3929ab6` | data migration only, no area row |
| PR4a accounts | `feat/forge-beta1-accounts` | `c781cab8` | auth accounts, sessions |
| PR4b account flows | `feat/forge-beta1-account-flows` | `fe01aa1c` | auth flows |
| PR5 external | `feat/forge-beta1-external` | `a24f3313` | external sign-in |

PR6 (ops), PR7 (MFA) and PR8 (leftovers) haven't started.

### Cost per area

The table is the baseline before #704: since then the product names no stage type, its hooks take only a `TransactionRef`, and it calls no `advance`. The measured revision (`ac4a413b`) predates #692: auth's features were then `flows`, `password`, `tokens` and `verification`, and #692 merged `flows`, `tokens` and `verification` into `accounts`. Feature names in the table follow the current manifest with the measured names in parentheses; the numbers stay as measured.

| Area | Hooks / trait methods (impl lines) | Glue lines | Generics and stage types named | Features |
|---|---|---|---|---|
| auth accounts | `AccountHooks`: 14 methods + 3 associated types (244). All 14 are required (15 with `mfa`); none has a default. | 600 | `AuthTxn<'_, Account>` ×8 and `AuthTxn<'_, Identity>` ×3 in hook signatures; `CredentialVerifier<UsernamePolicy>` | auth `accounts` (measured with: `flows`, `password`, `tokens`, `verification`); migration crate auth `accounts`, `migrations` |
| auth flows | none of its own (uses `AccountHooks`) | ≤ 1,379 | `FlowError<AsterError>`; no stage types | auth `accounts` (measured with: `flows`, `verification`) |
| external sign-in | `ExternalHooks`: 1 method (19); `ValidatableConfig` for `[secrets]` (5) | 315 | `AuthTxn<'_, Provider, H>` with `H: Holder`; `advance::<Provider>()`, `advance::<Identity>()` in the provider deletion | auth `external`; external_auth `github`, `google`, `microsoft`, `qq` (model crate `sea-orm`); crypto `master-key`, migration crate `secret-envelope` |
| sessions | none (calls only) | ≤ 991 | `advance::<Flow>()` and `advance::<Mfa>()` around `NoSecondFactors` at both sign-in call sites (panel, launcher); `VerifiedCredential<LoginAccount, LoginIdentifier>`, `CredentialError<AccountStoreError>` | auth `accounts` (measured with: `tokens`) |
| mfa | not adopted | – | – | `mfa` off |
| mail | `MailOutboxHandler`: 7 methods + 1 associated type (84) | 278 | `RuntimeComponentBundleRegistration`, `ShutdownResourceComponent` | mail `runtime-component`, `store`; migration crate `migrations` |
| tasks | 11 traits, 53 methods in 13 impl blocks (553): `ClaimedTaskExecutionStore` 15, `TaskConsumer` 9, `BackgroundTaskSpec` 7 ×2, `TaskRecord` 4, `ExecutableTaskRecord` 3, `RegisteredRuntimeTaskKind` 3, and 1 each for `LifecycleTaskRecord`, `ClaimableTaskRecord`, `TaskClaimStore`, `TaskHeartbeatStore`, `DispatchLane` | 966 | `BackgroundTaskSpec<State, Task, Config, Context, Error>` (5 type parameters, pinned with 4 associated types in a product sub-trait), `TaskClaimStore<Task, Kind, Lane>`, `ClaimedTaskExecutionStore<Task, Kind>`, `TaskRecord<Kind>` and two more record traits | tasks `runtime-component`, `store`; migration crate `migrations` |
| runtime | `RuntimeComponentBundle` 1, `ReportWriter` 1 (25) | 476 | `RuntimeComponentBundleRegistration` (5 sites) | runtime `db`, `store`; cache `memory`, `redis`, `redis-rustls`, `runtime-component`; migration crate `migrations` |
| config | 38 impl blocks of 6 traits, 8 methods (185): `ValidatableConfig` ×8; `SettingValue` ×11 (markers); `Bounds` ×8 with `CountBounds` ×7 / `DurationBounds` ×1, `TextBounds` ×3 (consts) | 476, plus 480 lines declaring 106 keys | `ConfigRegistry<Product>`, `SyncRuntimeConfig<Product>`, `DerivedConfig<T>` ×16, `SyncConfigSnapshot<T>` ×17, `Bounded<T>` ×19 | config `config-migrations`, `db`, `generated-secrets`, `redis-pubsub`, `store`; migration crate `migrations` |
| db | `TransactionEffects` 1 (38) | 452 | `T: InTransaction` (13 sites in 6 files), `LockingSelect` (6 sites) | db: none (`default-features = false`) |
| audit | none of its own (`AccountHooks::flow_audit` composes the flows' rows) | 171 | none | audit `store`; migration crate `migrations` |
| webdav | not used | – | – | – |

Totals: 89 trait methods in 60 impl blocks of 25 Forge traits (two of them, `HttpObserver` and `ApiResponseCode`, belong to no row), about 6,100 glue lines (upper bound), 47 feature choices in 4 crates (root 34, migration 9, model 3, outbound 1).

### Gaps and workarounds per area

| Area | Forge gaps found (issue, product call site) | `TODO(forge-…)` markers |
|---|---|---|
| auth accounts | [#690](https://github.com/AsterCommunity/AsterForge/issues/690) (wider scope): every hook signature names a lock stage (`services/user/account_hooks.rs`). [#635](https://github.com/AsterCommunity/AsterForge/pull/635) made `JwtSigner` crate-private, so panel tokens need the account kernel and PR1 to PR5 can only compile together (no gap, a staging cost). | none |
| auth flows | [#682](https://github.com/AsterCommunity/AsterForge/issues/682): registration returns no first factor, so the product verifies the password a second time (`services/auth/local/registration.rs:396`). [#683](https://github.com/AsterCommunity/AsterForge/issues/683): invitations aren't a flow, so an invited account's address stays `Assumed` (`services/user/invitation.rs`). | `TODO(forge-register-first-factor)` (#682) |
| external sign-in | [#690](https://github.com/AsterCommunity/AsterForge/issues/690): `lock_provider_in<H: Holder>` can't be an `async fn`, because nothing makes `AuthTxn<'_, Provider, H>` `Sync`; the product returns a hand-built future (`services/auth/external/hooks.rs`). No issue: product migrations take no typed context, so sealing provider secrets with the master key needs a product-specific `Migrator::run(db, clock, &keys)` (a beta.2 design question). | none |
| sessions | [#689](https://github.com/AsterCommunity/AsterForge/issues/689): after a password reset the session is restricted to the access review, and nothing issues a normal session when the review ends (planned `POST /auth/access-review/finish` in `services/auth/local/password_reset.rs`). Checked, no gap: the launcher's sign-in by profile name resolves the name to the owner's username before Forge's verifier (`services/yggdrasil/session_flow/login.rs`). | `TODO(forge-689)` planned for the route; not in a pushed head yet |
| mfa | not adopted | – |
| mail | none | none |
| tasks | none | none |
| runtime | none | none |
| config | [#686](https://github.com/AsterCommunity/AsterForge/pull/686) (open PR) closes two gaps: `define_config_registry!` can't span modules, so 106 keys sit in one 610-line file (`src/config/definitions/mod.rs`); bounded values have no const constructors, so 15 defaults go through a `built_in()` parse helper that panics under `#[expect(clippy::panic)]`. | none |
| db | [#680](https://github.com/AsterCommunity/AsterForge/pull/680) (merged): `ForgeMigrations::tables()` was private, so the `database-migrate` CLI kept a literal list of Forge tables. | none |
| audit | none | none |
| webdav | not used | – |

One product-internal marker, `TODO(pr4a-purge-task)` in `account_hooks.rs`, is an unfinished adoption step, not a Forge gap.

### Where the surface could shrink

1. **Tasks.** A product that keeps its own task table implements 53 methods over 11 traits (553 impl lines): `ClaimedTaskExecutionStore` alone has 15, and `BackgroundTaskSpec` has 5 type parameters that Yggdrasil pins in its own sub-trait. Forge already owns the lease, schedule and mail outbox stores; a Forge-owned task store, or fewer and wider traits, would remove most of this from every product. Done in [#695](https://github.com/AsterCommunity/AsterForge/issues/695): Forge owns the task tables, and a product implements `TaskKind` and `TaskHandler` (one required method, `run`; `failure` and `on_finished_in` have defaults, and `MAX_ATTEMPTS` is an associated constant with a default) on 2 impl blocks per kind, plus one `TaskLaneSettings` implementation; it names one generic type per use (`NewTask<K>`, `TaskRun<'_, P>`, `TaskEnd<'_, O>`). The rows above stay the measured baseline until the products' adoption is measured again.
2. **Hooks a product's features never call.** `AccountHooks` has no default bodies by design, so Yggdrasil writes `account_recovered_in` and `may_release_name_in` as constants, `account_created_in` before it ran an external sign-in, and four `flow_mail` arms that return an error for mails of features it doesn't run (`SecondFactorRemoved` and `EmailCode` from `mfa`, `ExternalMailStep` and `SignInMethodAdded` from `external`). Gating each hook and `FlowMail` variant on the feature that produces it keeps the no-defaults rule and lets a product see only what its features call.
3. **Lock stages and kernel wiring** ([#690](https://github.com/AsterCommunity/AsterForge/issues/690)). Stage types appear in 12 hook signatures, in `advance::<Flow>()` and `advance::<Mfa>()` around `NoSecondFactors` at both sign-in call sites, and as `H: Holder` in `lock_provider_in`. Next to them, `runtime/accounts.rs` connects four auth stores and builds `JwtKey`, `JwtDomain`, `JwtVerifier` and `SessionTokens` by hand (135 lines, five error mappings), and an `auth_session_extras` table keeps the address, user agent and last-seen time that every product with a device list will need.

### Files counted as glue

| Area | Head | Files |
|---|---|---|
| auth accounts | `c781cab8` | `services/user/account_hooks.rs`, `runtime/accounts.rs`, `services/user/account.rs`; `From<AccountStoreError>` |
| sessions | `c781cab8` | `services/auth/local/{sign_in,signed_in,session}.rs`, `services/yggdrasil/session_flow/token.rs`, `db/repository/auth_session_extra_repo.rs` |
| auth flows | `fe01aa1c` | `services/auth/local/{activation,email_change,flow_policy,password_change,password_reset,registration}.rs`, `services/user/admin/{create,delete,update}.rs`; `From<FlowError<AsterError>>` |
| external sign-in | `a24f3313` | `services/auth/external/{hooks,provider_config}.rs`, `config/secrets.rs`, migration crate `provider_secrets.rs`; `From<ExternalAuthStoreError>`, `From<ExternalAuthError>` |
| mail | `95c25302` | `services/mail/{outbox,outbox_runtime,sender}.rs` |
| tasks | `95c25302` | `services/ops/task/dispatch/{claim,consumer,execute,lane}.rs`, `services/ops/task/{lease,registry}.rs`, `services/ops/task/spec/mod.rs`; the record trait impls in the model crate's `background_task.rs`, `RegisteredRuntimeTaskKind` in `services/ops/task/runtime.rs`; `From<TaskCoreError>` |
| runtime | `95c25302` | `runtime/{assembly,role}.rs` |
| config | `95c25302` | `config/{runtime_config,setting_error}.rs`, `config/loader/migrations.rs`; the `ValidatableConfig`, `SettingValue` and bounds impls in `config/*.rs` and the texture storage crate; `From<ConfigCoreError>`, `From<SystemConfigStoreError>`, `From<ConfigReadError>` |
| db | `b5dd400d` | `db/{runtime,connection}.rs`, `services/commit_effects.rs`, migration crate `coordination.rs`; `From<DbErr>`, `From<DbError>`, `From<DbOpenError>`, `From<DbConfigProblem>`, `From<StoreNotReady>` |
| audit | `95c25302` | `services/ops/audit/runtime.rs`, `runtime/audit_recovery.rs`; `From<AuditLogStoreError>`, `From<AuditLogQueryError>` |

Left out as product logic: `services/user/admin_guard.rs` (the last-administrator rule), `services/user/invitation.rs`, `services/auth/passkey.rs` (webauthn-rs until [#529](https://github.com/AsterCommunity/AsterForge/issues/529)), `db/repository/yggdrasil_session_repo.rs` (launcher protocol state), mail templates, task bodies, and admin routes.

For scale, the adoption diff (non-test lines in the same paths, product master to the owning head) is about +10,000 / −18,400. It includes renames from lower PRs in the stack, so it isn't the glue measure.

## AsterDrive

Not measured yet. Drive's table is added after its beta.1 adoption.

## Keeping the measure current

A Forge PR that changes a public API a product implements or names states which measure it changes (more hooks, fewer generics, a new required feature) and why. When the change lands in a measured product, its table is updated. The area reviews of [#506](https://github.com/AsterCommunity/AsterForge/issues/506) record each area's cost and aim to lower it.

The Forge side of the cost is the public surface of each crate. A PR that changes a crate's public API pastes, under "Adoption cost (#691)" in its body, the table of

```sh
uv run --locked scripts/ci/public-api-count.py <crate> --base "$(git merge-base origin/master HEAD)"
```

It counts the items with a public path (structs, enums, unions, type aliases, traits, functions, constants, statics, macros, variants), the public inherent methods and associated constants of the public types, and the items of the public traits, by top-level module, from rustdoc's JSON output with the crate's product features (test-only features left out). The base is built in a temporary worktree; it needs a nightly toolchain. CI's report-only `Public API Count` job writes the same table to its summary for each crate a pull request changes.
