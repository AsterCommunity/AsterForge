//! The blocking client builds with no rustls provider installed by anyone (RFC 0003 rule 5), as
//! `no_provider_install.rs` checks for the async one. Its own test binary, with one test, so no
//! other test has touched rustls's process default.
#![cfg(all(
    feature = "blocking",
    any(feature = "rustls-aws-lc-rs", feature = "rustls-ring")
))]

use tokio_rustls::rustls::crypto::CryptoProvider;

#[test]
fn a_blocking_client_builds_without_an_installed_provider() {
    assert!(CryptoProvider::get_default().is_none());
    // Under `rustls-ring` this panicked in reqwest before `aster_forge_http` let rustls derive its
    // default (reqwest-0.13.5 `client.rs:2499`).
    drop(
        aster_forge_http::HttpClient::builder()
            .build_blocking()
            .unwrap(),
    );
}
