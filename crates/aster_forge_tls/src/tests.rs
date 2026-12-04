use super::TlsNotCompiled;

/// The error names what needed TLS, the crate, and every feature that provides it.
#[test]
fn the_error_names_the_fix() {
    let message = TlsNotCompiled {
        krate: "aster_forge_redis",
        what: "a rediss:// endpoint",
    }
    .to_string();
    assert!(
        message.starts_with("a rediss:// endpoint requires TLS, but aster_forge_redis was built"),
        "{message}"
    );
    for feature in ["`rustls-aws-lc-rs`", "`rustls-ring`", "`native-tls`"] {
        assert!(message.contains(feature), "{message}");
    }
}
