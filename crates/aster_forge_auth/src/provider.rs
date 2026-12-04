//! Compile-time check that jsonwebtoken has exactly one crypto provider (RFC 0003, rule 5).
//!
//! jsonwebtoken picks its process-wide provider from its own crate features on first use, and
//! only when exactly one of `aws_lc_rs` and `rust_crypto` is compiled (jsonwebtoken 12,
//! `crypto/mod.rs:116`). This crate selects one through its `aws-lc-rs` or `rust-crypto`
//! feature, so nothing is installed at runtime. Cargo unifies features across the whole
//! dependency graph, though, so any dependency enabling the other backend on jsonwebtoken would
//! defeat that choice, and the first sign or verify would panic. This module makes that build fail
//! instead.
//!
//! How: jsonwebtoken declares `crypto::aws_lc` and `crypto::rust_crypto` only under their
//! features (`crypto/mod.rs:17-23`). The fallback below declares the other backend's name, and
//! both are glob-imported. When jsonwebtoken also has the other backend, that name is ambiguous
//! and using it fails with E0659. The import of the selected backend's module also pins its name,
//! so a jsonwebtoken upgrade that renames the modules fails here rather than silently passing.

// FIXME(TLS): this probe relies on jsonwebtoken's feature-gated `crypto::aws_lc` and
// `crypto::rust_crypto` module names to detect a second backend, because jsonwebtoken neither
// guarantees one provider at compile time nor takes a provider parameter (it picks a process
// default from its features, `crypto/mod.rs:17-23` and `:116`); remove when jsonwebtoken offers
// a compile-time single-provider guarantee or a provider parameter (no upstream issue yet;
// https://github.com/Keats/jsonwebtoken/blob/v12.0.0/src/crypto/mod.rs#L116).
/// Stands in for the other backend's module when jsonwebtoken does not have it.
mod fallback {
    #[cfg(feature = "aws-lc-rs")]
    pub(super) mod rust_crypto {}
    #[cfg(all(feature = "rust-crypto", not(feature = "aws-lc-rs")))]
    pub(super) mod aws_lc {}
}

// Clippy does not report wildcard imports in the test build, so the expectation is for the
// library build only.
#[cfg_attr(
    not(test),
    expect(
        clippy::wildcard_imports,
        reason = "the glob is the check: it must collide with jsonwebtoken's glob"
    )
)]
use fallback::*;
#[expect(
    unused_imports,
    reason = "it only supplies the second backend's name, which makes the check ambiguous"
)]
use jsonwebtoken::crypto::*;

// error[E0659]: `rust_crypto` is ambiguous => something in the dependency graph enabled
// jsonwebtoken's `rust_crypto` feature next to this crate's `aws-lc-rs`. Find it with
// `cargo tree -e features -i jsonwebtoken`, and make every dependency use one backend.
#[cfg(feature = "aws-lc-rs")]
#[expect(
    unused_imports,
    reason = "the imports are the check; nothing uses them"
)]
use {jsonwebtoken::crypto::aws_lc as _, rust_crypto as _};

// error[E0659]: `aws_lc` is ambiguous => something in the dependency graph enabled jsonwebtoken's
// `aws_lc_rs` feature next to this crate's `rust-crypto`. Find it with
// `cargo tree -e features -i jsonwebtoken`, and make every dependency use one backend.
#[cfg(all(feature = "rust-crypto", not(feature = "aws-lc-rs")))]
#[expect(
    unused_imports,
    reason = "the imports are the check; nothing uses them"
)]
use {aws_lc as _, jsonwebtoken::crypto::rust_crypto as _};
