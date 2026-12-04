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

/// With a provider enabled here, rustls has exactly one, so its process default exists and a
/// client config builds without installing one: what redis-rs relies on.
#[cfg(any(feature = "aws-lc-rs", feature = "ring"))]
#[test]
fn the_provider_is_the_process_default() {
    // `builder()` panics when rustls has no unambiguous process default.
    let _config = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
}

/// The compile-time probe relies on rustls naming its provider modules `crypto::aws_lc_rs` and
/// `crypto::ring`, each present only under its feature. A rustls upgrade that renames them fails
/// here instead of silently disabling the probe.
#[cfg(feature = "aws-lc-rs")]
#[test]
fn rustls_names_the_aws_lc_rs_module() {
    let _provider: rustls::crypto::CryptoProvider = rustls::crypto::aws_lc_rs::default_provider();
}

/// As above, for `ring`.
#[cfg(feature = "ring")]
#[test]
fn rustls_names_the_ring_module() {
    let _provider: rustls::crypto::CryptoProvider = rustls::crypto::ring::default_provider();
}

/// Nothing is installed: before rustls derives its default, there is none.
#[cfg(any(feature = "aws-lc-rs", feature = "ring"))]
#[test]
fn nothing_installs_a_provider() {
    // Its own process: other tests in this binary derive the default.
    if std::env::var_os("ASTER_FORGE_TLS_FRESH_PROCESS").is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "tests::nothing_installs_a_provider",
                "--nocapture",
            ])
            .env("ASTER_FORGE_TLS_FRESH_PROCESS", "1")
            .status()
            .expect("run the test in a fresh process");
        assert!(status.success());
        return;
    }
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let _config = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    assert!(rustls::crypto::CryptoProvider::get_default().is_some());
}
