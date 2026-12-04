use super::require_tls;

/// With a backend compiled in, TLS is available; without one, the shared error names this crate
/// and what needed TLS.
#[test]
fn require_tls_reflects_the_compiled_backend() {
    let result = require_tls("an https:// endpoint");
    if cfg!(any(
        feature = "rustls-aws-lc-rs",
        feature = "rustls-ring",
        feature = "native-tls"
    )) {
        assert_eq!(result, Ok(()));
    } else {
        let error = result.expect_err("no TLS backend");
        assert_eq!(error.krate, "aster_forge_http");
        assert_eq!(error.what, "an https:// endpoint");
    }
}
