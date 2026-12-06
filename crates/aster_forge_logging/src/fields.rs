//! Shared field names and the redaction denylist (#294).
//!
//! Field names are flat `snake_case` identifiers. There are no dotted names and no string-literal
//! names: the macros accept only a Rust identifier. A value goes in a field, never in the message.
//!
//! # Shared names
//!
//! Use these names when a field means the same thing, so one query finds it in every crate:
//!
//! | Field | Meaning | Value |
//! | --- | --- | --- |
//! | `backend` | database or cache backend | static, lowercase: `"sqlite"`, `"postgres"`, `"mysql"`, `"redis"`, `"memory"` |
//! | `role` | pool role | `"writer"`, `"reader"` |
//! | `table` | Forge table name | static |
//! | `domain` | reverse-DNS domain | `%ReverseDns` |
//! | `store` | store type name | static |
//! | `migration`, `migrator`, `namespace` | migration entry; `"forge"` or `"product"`; migration-lock or config namespace | `&str` |
//! | `task`, `task_id`, `task_kind`, `lane` | named periodic task; background task | static; `i64`; `%kind` |
//! | `attempt`, `max_attempts` | 1-based attempt and total attempts | `u32` |
//! | `lease_id`, `owner_id`, `generation` | runtime lease | |
//! | `mail_outbox_id`, `template_code` | outbox row and template | `i64`; `%code` |
//! | `account_id` | the product's internal account id only, at DEBUG and below | `i64` |
//! | `provider_id`, `provider_kind` | external auth provider | `i64`; static |
//! | `purpose` | verification purpose | reverse DNS |
//! | `request_id`, `method`, `route` | request span; `route` is the matched pattern, never the raw path | |
//! | `outcome`, `reason`, `decision`, `error_kind` | classifications | static `snake_case` `&'static str` |
//! | `error` | an error and its source chain, which the outputs write as `error.sources` | `error = &e as &dyn std::error::Error`, never `%e`, `?e` or `e.to_string()` (#307 R6) |
//! | `*_ms` | durations | `u64` milliseconds, saturating |
//! | plural nouns (`entries`, `claimed`, `deleted`) | counts | integers |
//!
//! # Never logged
//!
//! Secrets and personal data are never logged at any level, `Debug` output included: passwords and
//! their hashes, tokens and token ids, verification and TOTP codes, OAuth `code`, `state`, `nonce`
//! and PKCE verifiers, cookies and authorization headers, email addresses and login identifiers,
//! IP addresses, raw request paths and queries, outbound URLs, request and response bodies, task
//! and event payloads, and configuration values. Hold such a value in [`Sensitive`](crate::Sensitive).
//!
//! The level macros refuse a field named in [`DENIED`] at compile time. The match is exact, so
//! `template_code` and `error_kind` pass; a raw identifier is the same name, so `r#token` is
//! refused like `token`. There is no escape hatch: rename the field to say what the opaque value
//! is (`temp_dir`, `route`, `endpoint_host`).
//!
//! `message` is refused too: it is the event body, which the string literal gives, and a field of
//! that name would collide with it.
//!
//! # Compile-time checks
//!
//! The checks are constant assertions in the expansion, evaluated by `cargo check` at no run-time
//! cost. A denylisted name fails in every form and every macro:
//!
//! ```compile_fail,E0080
//! aster_forge_logging::info!(email = "someone@example.com", "account signed in");
//! ```
//!
//! ```compile_fail,E0080
//! let path = "/srv/data";
//! aster_forge_logging::debug!(%path, "temporary directory removed");
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(DEBUG, "oauth_callback", token = _);
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(DEBUG, "mail_send", template = _);
//! aster_forge_logging::record!(span, subject = "Welcome");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::info!(r#token = "tok_123", "token rotated");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::info!(message = "ready", "service started");
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(INFO, "startup", message = "ready");
//! ```
//!
//! A message is required, and a field name is one identifier:
//!
//! ```compile_fail
//! aster_forge_logging::info!(attempt = 1_u32);
//! ```
//!
//! ```compile_fail
//! aster_forge_logging::info!(task.name = "cleanup", "task started");
//! ```
//!
//! Precise names pass, `_kind` and `_code` suffixes and raw identifiers included:
//!
//! ```
//! let (template_code, error_kind, temp_dir) = ("welcome", "timeout", "/tmp/x");
//! aster_forge_logging::info!(template_code, error_kind, temp_dir, "mail rendered");
//! aster_forge_logging::info!(r#template_code = "welcome", "mail rendered");
//! ```

/// Field names the level, span and record macros refuse, compared exactly (a raw identifier's
/// `r#` dropped): secret and personal values, and `message`, the event body.
pub const DENIED: &[&str] = &[
    "message",
    "password",
    "passwd",
    "secret",
    "token",
    "jti",
    "code",
    "otp",
    "totp",
    "recovery_code",
    "nonce",
    "state",
    "pkce_verifier",
    "verifier",
    "cookie",
    "authorization",
    "bearer",
    "email",
    "to",
    "from",
    "recipient",
    "subject",
    "username",
    "identifier",
    "login",
    "ip",
    "address",
    "path",
    "url",
    "query",
    "body",
    "payload",
    "value",
];
