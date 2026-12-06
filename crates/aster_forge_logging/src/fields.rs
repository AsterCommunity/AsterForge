//! Shared field names, the vocabulary the macros enforce, and the redaction denylist (#294).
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
//! | `endpoint_host` | the host of a backend Forge connects to (SMTP, Redis), credentials stripped | `&str`, host only; see [the exception](#the-endpoint_host-exception) |
//! | `operation` | what Forge was doing when it decided or failed | static `snake_case`: `"connect"`, `"connect_reader"`, `"get"` |
//! | `phase` | a startup, shutdown or transaction phase | static `snake_case` |
//! | `table`, `index` | Forge table and index name | static |
//! | `domain` | reverse-DNS domain | `%ReverseDns` |
//! | `store` | store type name | static |
//! | `subscription` | an event subscription (`event_subscription` span) | static `snake_case`, chosen by the caller: `"config_reload"` |
//! | `migration`, `migrator`, `namespace` | migration entry; `"forge"` or `"product"`; migration-lock or config namespace | `&str` |
//! | `task`, `task_id`, `task_kind`, `lane` | named periodic task; background task id, kind and lane | static; `i64`; `%kind`; static |
//! | `processing_token` | a background task lease's fencing token, opaque and not a secret | `i64` |
//! | `attempt`, `max_attempts` | 1-based attempt and total attempts | `u32` |
//! | `reconnect_attempt` | 1-based attempt of a subscription or supervisor reconnect | `u32` |
//! | `lease_id`, `owner_id`, `generation` | runtime lease | |
//! | `mail_outbox_id`, `template_code` | outbox row and template | `i64`; `%code` |
//! | `account_id` | the product's internal account id only, at DEBUG and below | `i64` |
//! | `provider_id`, `provider_kind` | external auth provider | `i64`; static |
//! | `purpose` | verification purpose | reverse DNS |
//! | `request_id`, `method`, `route` | request span; `route` is the matched pattern, never the raw path | |
//! | `outcome`, `reason`, `decision`, `error_kind`, `class` | classifications | static `snake_case`, from `as_str()` ([below](#classifications)) |
//! | `error` | an error and its source chain, which the outputs write as `error.sources` | `error = &e as &dyn std::error::Error`, never `%e`, `?e` or `e.to_string()` (#307 R6); an error whose text Forge does not control (a product's, a provider's) is `error = ?EscapedChain::new(&e)` ([`EscapedChain`](crate::EscapedChain)) |
//! | `rollback_error`, `close_error` | a secondary failure while another error is returned or handled | as `error` |
//! | `elapsed_ms`, `delay_ms`, `retry_delay_ms`, `waited_ms`, `timeout_ms`, `ttl_ms`, `backoff_ms`, `retry_after_ms`, `queue_delay_ms` | durations ([below](#durations)) | `u64` milliseconds |
//! | plural nouns (`entries`, `claimed`, `deleted`, `due`) | counts | integers |
//!
//! A name outside this table is fine when no shared name fits; make it precise and keep it
//! `snake_case`.
//!
//! ## Classifications
//!
//! A field in [`CLASSIFICATIONS`] carries a static `snake_case` string from the enum's
//! `as_str() -> &'static str`: `outcome = outcome.as_str()`. Never `?outcome`, which prints the
//! variant name (`ClaimLost`) and whatever the variant holds, and never a `Display` written for
//! people. A static string is what makes such a field reviewable: it cannot carry input, so
//! `reason = %origin` stands out. An enum logged this way gets an `as_str()` if it has none.
//!
//! ## Durations
//!
//! Every duration is `<name>_ms`, a `u64` count of milliseconds, truncated and saturating:
//! `aster_forge_utils::numbers::duration_to_u64_millis_saturating(elapsed)`. Never `?duration`
//! (Debug prints `1.5s` or `250ms`, which no query compares), never seconds as `f64`, never
//! `as_millis()` (a `u128`, which the outputs write as a string). Names ending in `_secs` or
//! `_seconds` ([`REFUSED_DURATION_SUFFIXES`]) do not compile.
//!
//! ## Aliases
//!
//! [`ALIASES`] lists names that drifted from this table across Forge, each with the name to use.
//! The macros refuse an alias and name the replacement in the error:
//!
//! ```text
//! error[E0080]: evaluation panicked: field `kind` is an alias
//!               (aster_forge_logging::fields::ALIASES): name it `task_kind`
//! ```
//!
//! # Never logged
//!
//! Secrets and personal data are never logged at any level, `Debug` output included: passwords and
//! their hashes, tokens and token ids, verification and TOTP codes, OAuth `code`, `state`, `nonce`
//! and PKCE verifiers, redirect URIs and authorization URLs (they carry `state` and codes),
//! cookies and authorization headers, email addresses, login identifiers, usernames and display
//! names, client IP addresses, user agents, `Origin` and `Referer` values, raw request paths and
//! queries, outbound URLs, request and response bodies, task and event payloads, panic payloads,
//! cache, rate-limiter and deduplication keys (they embed account ids, addresses and other
//! input), and configuration values. Hold such a value in [`Sensitive`](crate::Sensitive).
//!
//! ## The `endpoint_host` exception
//!
//! One configuration value may be logged: the host of a backend Forge connects to, as
//! `endpoint_host`. It is the host alone, with no user, password, path or query, taken from the
//! parsed endpoint after its credentials were stripped, never from the configured string. It may be
//! an IP address: it names the operator's server, not a client.
//!
//! # Compile-time checks
//!
//! The checks are constant assertions in the expansion, evaluated by `cargo check` at no run-time
//! cost. The level macros, `span!` and `record!` refuse a field named in [`DENIED`]. The match is
//! exact, so `template_code` and `error_kind` pass; a raw identifier is the same name, so `r#token`
//! is refused like `token`. There is no escape hatch: rename the field to say what the opaque value
//! is (`temp_dir`, `route`, `endpoint_host`).
//!
//! `message` is refused too: it is the event body, which the string literal gives, and a field of
//! that name would collide with it.
//!
//! A denylisted name fails in every form and every macro:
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
//! The names added for #294 are refused the same way:
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(redirect_uri = "https://app.example/cb", "callback received");
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(DEBUG, "oauth_start", authorization_url = _);
//! ```
//!
//! ```compile_fail,E0080
//! let origin = "https://evil.example";
//! aster_forge_logging::debug!(%origin, "cors refused");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(referer = "https://a.example/", "csrf refused");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(user_agent = "curl/8", "session refreshed");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(ip_address = "203.0.113.7", "client resolved");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(display_name = "Ada", "profile linked");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(preferred_username = "ada", "profile linked");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::error!(panic_message = "index out of bounds", "task panicked");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::trace!(cache_key = "session:42", "cache hit");
//! ```
//!
//! ```compile_fail,E0080
//! let limiter_key = "login:203.0.113.7";
//! aster_forge_logging::debug!(?limiter_key, "rate limited");
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(DEBUG, "ensure_task", outcome = _);
//! aster_forge_logging::record!(span, dedupe_key = "cleanup:42");
//! ```
//!
//! An alias, a duration in seconds and `?` on a classification fail too, naming what to write:
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(kind = "cleanup", "task claimed");
//! ```
//!
//! ```compile_fail,E0080
//! let user_id = 7_i64;
//! aster_forge_logging::debug!(user_id, "session refreshed");
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(INFO, "request", count = _);
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(ttl_secs = 30_u64, "cache entry stored");
//! ```
//!
//! ```compile_fail,E0080
//! aster_forge_logging::debug!(elapsed_seconds = 0.25_f64, "transaction committed");
//! ```
//!
//! ```compile_fail,E0080
//! #[derive(Debug)]
//! enum Outcome { Committed }
//! aster_forge_logging::debug!(outcome = ?Outcome::Committed, "transaction finished");
//! ```
//!
//! ```compile_fail,E0080
//! let reason = "expired";
//! aster_forge_logging::debug!(?reason, "refresh refused");
//! ```
//!
//! ```compile_fail,E0080
//! let span = aster_forge_logging::span!(DEBUG, "db_transaction", outcome = _);
//! aster_forge_logging::record!(span, outcome = ?"committed");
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
//! Precise names pass, `_kind` and `_code` suffixes and raw identifiers included, and so do the
//! canonical forms of the refusals above:
//!
//! ```
//! let (template_code, error_kind, temp_dir) = ("welcome", "timeout", "/tmp/x");
//! aster_forge_logging::info!(template_code, error_kind, temp_dir, "mail rendered");
//! aster_forge_logging::info!(r#template_code = "welcome", "mail rendered");
//! let (task_kind, account_id, ttl_ms, deleted) = ("cleanup", 7_i64, 30_000_u64, 3_u64);
//! aster_forge_logging::debug!(%task_kind, account_id, ttl_ms, deleted, "task claimed");
//! aster_forge_logging::debug!(outcome = "committed", endpoint_host = "redis.internal", "done");
//! let span = aster_forge_logging::span!(DEBUG, "db_transaction", outcome = _);
//! aster_forge_logging::record!(span, outcome = "committed");
//! ```

mod pending;

pub(crate) use pending::PENDING;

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
    "redirect_uri",
    "authorization_url",
    "cookie",
    "authorization",
    "bearer",
    "email",
    "to",
    "from",
    "recipient",
    "subject",
    "username",
    "preferred_username",
    "display_name",
    "identifier",
    "login",
    "ip",
    "ip_address",
    "address",
    "user_agent",
    "origin",
    "referer",
    "path",
    "url",
    "query",
    "body",
    "payload",
    "panic_message",
    "cache_key",
    "limiter_key",
    "dedupe_key",
    "value",
];

/// Classification field names: their value is a static `snake_case` string from `as_str()`, so
/// the macros refuse `?` on them (`name = ?value` and `?name`).
pub const CLASSIFICATIONS: &[&str] = &[
    "outcome",
    "reason",
    "decision",
    "error_kind",
    "class",
    "backend",
    "role",
    "operation",
    "phase",
    "lane",
    "provider_kind",
];

/// Suffixes a field name may not end with: a duration is `<name>_ms`, `u64` milliseconds.
pub const REFUSED_DURATION_SUFFIXES: &[&str] = &["_secs", "_seconds"];

/// A field name the vocabulary replaces, and the name to use instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alias {
    name: &'static str,
    canonical: &'static str,
    refusal: &'static str,
}

impl Alias {
    /// The refused name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The name to use instead. `<plural noun>` stands for what the field counts: `deleted`,
    /// `entries`, `claimed`.
    #[must_use]
    pub const fn canonical(&self) -> &'static str {
        self.canonical
    }

    /// The compile error the macros raise for [`name`](Self::name).
    pub(crate) const fn refusal(&self) -> &'static str {
        self.refusal
    }
}

/// Builds [`ALIASES`], composing each entry's compile error at compile time.
macro_rules! aliases {
    ($($alias:literal => $canonical:literal,)+) => {
        &[$(Alias {
            name: $alias,
            canonical: $canonical,
            refusal: concat!(
                "field `", $alias, "` is an alias (aster_forge_logging::fields::ALIASES): name it `",
                $canonical, "`"
            ),
        },)+]
    };
}

/// Names that drifted from the [shared names](self#shared-names), each with its replacement. The
/// level, span and record macros refuse them, compared exactly (a raw identifier's `r#` dropped).
pub const ALIASES: &[Alias] = aliases! {
    "kind" => "task_kind",
    "attempt_count" => "attempt",
    "count" => "<plural noun>",
    "due_count" => "due",
    "user_id" => "account_id",
    "target" => "endpoint_host",
    "host" => "endpoint_host",
    "smtp_host" => "endpoint_host",
    "duration" => "elapsed_ms",
    "elapsed" => "elapsed_ms",
    "configured_backend" => "backend",
    "active_backend" => "backend",
    "outbox_id" => "mail_outbox_id",
};

#[cfg(test)]
mod tests;
