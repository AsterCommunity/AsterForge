//! Whether this build can make `https` requests.

use aster_forge_tls::TlsNotCompiled;

/// Checks, at construction, that this build has a TLS backend for `what` (for example
/// `"an https:// OTLP metrics endpoint"`): `Ok` when one of `rustls-aws-lc-rs`, `rustls-ring` or
/// `native-tls` is compiled in, otherwise the shared [`TlsNotCompiled`] naming this crate.
///
/// For a component that knows at construction that it needs TLS, so the configuration fails at
/// startup instead of at every request. The component wraps the error in its own single variant
/// (RFC 0003 rule 4).
///
/// # Errors
///
/// [`TlsNotCompiled`] when this build of `aster_forge_http` has no TLS backend.
pub const fn require_tls(what: &'static str) -> Result<(), TlsNotCompiled> {
    if cfg!(any(
        feature = "rustls-aws-lc-rs",
        feature = "rustls-ring",
        feature = "native-tls"
    )) {
        Ok(())
    } else {
        Err(TlsNotCompiled {
            krate: "aster_forge_http",
            what,
        })
    }
}

#[cfg(test)]
mod tests;
