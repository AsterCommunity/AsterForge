/// A builder as a product makes one. Nothing installs a rustls provider: tests run the way a
/// product does (RFC 0003 rule 5).
pub fn builder() -> aster_forge_http::HttpClientBuilder {
    aster_forge_http::HttpClient::builder()
}
