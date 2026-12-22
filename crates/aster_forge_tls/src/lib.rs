//! The rustls crypto provider of an Aster product, and the error every Forge crate returns when a
//! configuration requires TLS that the build does not have (#166, #163).
//!
//! **Backends are per crate.** Each driver crate (`aster_forge_http`, `aster_forge_mail`,
//! `aster_forge_db`, `aster_forge_redis`) chooses its TLS backend at compile time with at most one
//! of its features `rustls-aws-lc-rs` or `native-tls`; both in one crate fail to compile there.
//! Different crates may choose differently (the database on rustls, mail on native TLS).
//! Intermediate crates never choose; the product does.
//!
//! **The rustls crypto provider is product-wide**, and it is aws-lc-rs: every crate's
//! `rustls-aws-lc-rs` enables `aws-lc-rs` here, which puts it into rustls. Forge supports no other
//! provider (RFC 0003, amended 2026-12-08: rustls 0.23.48 deprecated its ring provider for lacking
//! post-quantum key exchange). rustls picks its process default provider only when exactly one is
//! compiled in, and drivers without a provider of their own (redis-rs) rely on that default: a
//! second provider would break them at run time.
//!
//! **Nothing is installed at run time.** rustls derives its process default provider from its
//! crate features when exactly one provider is compiled in, and the drivers that rely on that
//! default get it from there (redis-rs through `rustls::ClientConfig::builder()`). Forge never
//! chooses or installs a provider at run time, and products call nothing at startup. A second
//! provider that any other dependency (or the product) enables on rustls directly fails to compile
//! here: a compile-time probe checks that rustls itself has only aws-lc-rs. rustls's
//! `custom-provider` feature turns the derivation off and is not supported. It is an empty
//! toggle inside rustls with no public module or cfg a dependent can observe, so the probe cannot
//! reject it at compile time: if a product or any dependency enables it, the build still
//! succeeds and the first `rustls::ClientConfig::builder()` (redis-rs) panics at run time with
//! "Could not automatically determine the process-level `CryptoProvider` from `Rustls` crate
//! features". Find the edge with `cargo tree -e features -i rustls`: a line
//! `rustls feature "custom-provider"` means it is on; disable that feature on the dependency.
//!
//! No backend at all stays allowed. A configuration that requires TLS then fails at construction
//! with [`TlsNotCompiled`], which each crate wraps in one variant.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

/// Fails the build when anything in the dependency graph compiled a second provider into rustls.
///
/// rustls's provider modules under `rustls::crypto` (`aws_lc_rs`, and `ring` for the provider
/// Forge does not support) exist only when their features are on, and features unify over the
/// whole graph, so they see every crate's choice, not only Forge's. `fallback` defines a module
/// named `ring`, so the name always resolves: once (fallback only) when rustls lacks it, which
/// builds, or twice through the two glob imports when rustls has it too, which is
/// `error[E0659]: `ring` is ambiguous`.
///
/// **If the build fails here:** a dependency enabled rustls's ring provider, so rustls cannot
/// derive its process default and redis-rs would panic at run time. Find the edge with
/// `cargo tree -e features -i rustls` and switch that dependency to aws-lc-rs (or disable its
/// default features). The `mixed-provider-consumers` test set builds such a consumer and expects
/// this error, which pins the module name the probe relies on.
///
/// **If the build succeeds but the first rustls client panics with "Could not automatically
/// determine the process-level `CryptoProvider`":** a dependency enabled rustls's
/// `custom-provider` feature, which this probe cannot see; run `cargo tree -e features -i rustls`
/// and look for `rustls feature "custom-provider"`.
///
/// FIXME(TLS): rustls exposes no compile-time way to ask which providers are compiled in, so the
/// probe relies on the public module names under `rustls::crypto`; remove when rustls offers such
/// a check (tracked in #249).
///
/// FIXME(TLS): rustls's `custom-provider` feature is an empty toggle with no public marker, so the
/// probe cannot reject it at compile time; detection is the documented `cargo tree -e features -i
/// rustls` check; remove when rustls exposes a compile-time provider query (#249).
#[cfg(feature = "aws-lc-rs")]
mod single_provider {
    mod fallback {
        pub mod ring {}
    }
    // Clippy skips this lint in test builds.
    #[cfg_attr(
        not(test),
        expect(
            clippy::wildcard_imports,
            reason = "the probe needs two globs to collide"
        )
    )]
    use fallback::*;
    #[expect(
        unused_imports,
        reason = "only resolves `ring` if rustls has it, to collide"
    )]
    use rustls::crypto::*;
    // E0659 here: another rustls provider is compiled in. See this module's documentation.
    #[expect(unused_imports, reason = "the probe only resolves the name")]
    use ring as _;
}

/// A configuration requires TLS (a `rediss://` endpoint, an SMTP TLS mode, a database
/// `sslmode=require`), but the crate that would provide it was built without a TLS backend. Each
/// crate wraps it in one variant with a fixed message; this error names the fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{what} requires TLS, but {krate} was built without a TLS backend; enable one of its features \
     `rustls-aws-lc-rs` or `native-tls`"
)]
pub struct TlsNotCompiled {
    /// The crate whose feature must be enabled, for example `aster_forge_redis`.
    pub krate: &'static str,
    /// What required TLS, for example `a rediss:// endpoint`.
    pub what: &'static str,
}

#[cfg(test)]
mod tests;
