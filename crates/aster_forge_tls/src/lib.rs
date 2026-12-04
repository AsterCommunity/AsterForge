//! The rustls crypto provider of an Aster product, and the error every Forge crate returns when a
//! configuration requires TLS that the build does not have (#166, #163).
//!
//! **Backends are per crate.** Each driver crate (`aster_forge_http`, `aster_forge_mail`,
//! `aster_forge_db`, `aster_forge_redis`) chooses its TLS backend at compile time with exactly one
//! of its features `rustls-aws-lc-rs`, `rustls-ring` or `native-tls`; two in one crate fail to
//! compile there. Different crates may choose differently (the database on rustls, mail on native
//! TLS). Intermediate crates never choose; the product does.
//!
//! **The rustls crypto provider is product-wide**, and this crate holds that one choice: every
//! crate's `rustls-aws-lc-rs` enables `aws-lc-rs` here and every `rustls-ring` enables `ring`, so
//! two providers in one product meet here and fail to compile. rustls picks its process default
//! provider only when exactly one is compiled in, and drivers without a provider of their own
//! (redis-rs) rely on that default: two providers would break them at run time instead.
//!
//! **Nothing is installed at run time.** rustls derives its process default provider from its
//! crate features when exactly one provider is compiled in, and the drivers that rely on that
//! default get it from there: redis-rs through `rustls::ClientConfig::builder()`, and reqwest under
//! `rustls-ring` because `aster_forge_http` takes that same rustls path before building its client
//! (reqwest itself only reads an installed default). Forge never chooses or installs a provider at
//! run time, and products call nothing at startup. Two providers through Forge's own features fail
//! to compile here, and so does a second provider that any other dependency (or the product)
//! enables on rustls directly: a compile-time probe checks that rustls itself has exactly the
//! chosen one. rustls's `custom-provider` feature turns the derivation off and is not supported.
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

#[cfg(all(feature = "aws-lc-rs", feature = "ring"))]
compile_error!(
    "aster_forge_tls: the rustls crypto providers `aws-lc-rs` and `ring` are both enabled. Pick one \
     provider for the whole product: use either `rustls-aws-lc-rs` or `rustls-ring` (or \
     `native-tls`) on every Aster Forge crate with TLS, and set `default-features = false` on a \
     dependency whose default is the other one; find the edge with \
     `cargo tree -e features -i aster_forge_tls`"
);

/// Fails the build when anything in the dependency graph compiled a second provider into rustls.
///
/// rustls's modules `crypto::aws_lc_rs` and `crypto::ring` exist only when their features are on,
/// and features unify over the whole graph, so they see every crate's choice, not only Forge's.
/// The chosen provider's module exists by construction; the other one must not. `fallback`
/// defines a module of that other name, so the name always resolves: once (fallback only) when
/// rustls lacks it, which builds, or twice through the two glob imports when rustls has it too,
/// which is `error[E0659]: `ring` is ambiguous` (or `aws_lc_rs`).
///
/// **If the build fails here:** a dependency enabled the other rustls provider, so rustls cannot
/// derive its process default and redis-rs and reqwest would panic at run time. Find the edge with
/// `cargo tree -e features -i rustls` and switch that dependency to the product's provider (or
/// disable its default features). A test pins the module names this relies on.
///
/// FIXME(TLS): rustls exposes no compile-time way to ask which providers are compiled in, so the
/// probe relies on its public module names `crypto::aws_lc_rs` and `crypto::ring` (pinned by the
/// `rustls_names_*` tests); remove when rustls offers such a check (tracked in #248).
#[cfg(all(feature = "aws-lc-rs", not(feature = "ring")))]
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

/// See the `aws-lc-rs` probe above; this is the same check for `ring`.
#[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
mod single_provider {
    mod fallback {
        pub mod aws_lc_rs {}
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
        reason = "only resolves `aws_lc_rs` if rustls has it, to collide"
    )]
    use rustls::crypto::*;
    // E0659 here: another rustls provider is compiled in. See this module's documentation.
    #[expect(unused_imports, reason = "the probe only resolves the name")]
    use aws_lc_rs as _;
}

/// A configuration requires TLS (a `rediss://` endpoint, an SMTP TLS mode, a database
/// `sslmode=require`), but the crate that would provide it was built without a TLS backend. Each
/// crate wraps it in one variant with a fixed message; this error names the fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{what} requires TLS, but {krate} was built without a TLS backend; enable one of its features \
     `rustls-aws-lc-rs`, `rustls-ring` or `native-tls`"
)]
pub struct TlsNotCompiled {
    /// The crate whose feature must be enabled, for example `aster_forge_redis`.
    pub krate: &'static str,
    /// What required TLS, for example `a rediss:// endpoint`.
    pub what: &'static str,
}

#[cfg(test)]
mod tests;
