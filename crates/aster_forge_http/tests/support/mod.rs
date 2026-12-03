/// Initialize the provider at the test application boundary before constructing any client.
/// Keep provider selection in sync with `src/lib.rs::test_support`; integration tests cannot import cfg(test) modules.
pub fn initialize_tls() {
    #[cfg(feature = "rustls")]
    {
        #[cfg(feature = "rustls-ring")]
        let provider = tokio_rustls::rustls::crypto::ring::default_provider();
        #[cfg(not(feature = "rustls-ring"))]
        let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
        let _ = provider.install_default();
    }
}

/// A builder that names the backend whenever both are compiled in, as products must.
pub fn builder() -> aster_forge_http::HttpClientBuilder {
    let builder = aster_forge_http::HttpClient::builder();
    #[cfg(all(feature = "rustls", feature = "native-tls"))]
    let builder = builder.tls_backend(aster_forge_utils::tls::TlsBackend::Rustls);
    builder
}
