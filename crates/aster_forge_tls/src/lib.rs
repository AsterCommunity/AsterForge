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
//! to compile here; a product must not enable a second one on rustls directly either. rustls's
//! `custom-provider` feature turns the derivation off and is not supported.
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

// Enabled for its provider feature: it puts the chosen provider into rustls itself.
#[cfg(any(feature = "aws-lc-rs", feature = "ring"))]
use rustls as _;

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
