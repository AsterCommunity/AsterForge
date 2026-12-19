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
    for feature in ["`rustls-aws-lc-rs`", "`native-tls`"] {
        assert!(message.contains(feature), "{message}");
    }
}

/// With the provider enabled here, rustls has exactly one, so its process default exists and a
/// client config builds without installing one: what redis-rs relies on.
#[cfg(feature = "aws-lc-rs")]
#[test]
#[expect(
    deprecated,
    reason = "rustls deprecated the process-default builder in 0.23.49, but redis-rs still builds its config through it: this test pins the behavior its calls rely on"
)]
fn the_provider_is_the_process_default() {
    // `builder()` panics when rustls has no unambiguous process default.
    let _config = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
}

/// Nothing is installed: before rustls derives its default, there is none.
#[cfg(feature = "aws-lc-rs")]
#[test]
#[expect(
    deprecated,
    reason = "rustls deprecated the process-default builder in 0.23.49, but redis-rs still builds its config through it: this test pins the install-on-first-build behavior its calls rely on"
)]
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
