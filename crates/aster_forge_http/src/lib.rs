//! Product-neutral outbound HTTP client mechanics for Aster services.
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

// One TLS backend per crate (#166): reqwest would otherwise pick between two silently.
#[cfg(any(
    all(feature = "rustls-aws-lc-rs", feature = "rustls-ring"),
    all(feature = "rustls-aws-lc-rs", feature = "native-tls"),
    all(feature = "rustls-ring", feature = "native-tls"),
))]
compile_error!(
    "aster_forge_http: features `rustls-aws-lc-rs`, `rustls-ring` and `native-tls` choose this \
     crate's TLS backend and are mutually exclusive; enable exactly one (or none), and find the \
     edge that enabled another with `cargo tree -e features -i aster_forge_http`"
);

mod builder;
mod client;
mod reqwest_client;
mod response_body;
mod tls;

pub use builder::{HttpClientBuildError, HttpClientBuilder, HttpClientSettings, HttpProxySetting};
pub use client::{HttpClient, HttpObservation, HttpObserver, HttpOutcome, HttpRequestBuilder};
pub use reqwest_client::{BufferedHttpError, execute_reqwest_buffered_limited};
pub use response_body::{ResponseBodyError, read_reqwest_body_limited};
pub use tls::require_tls;

#[cfg(test)]
mod test_support {
    /// A builder as a product makes one. Nothing installs a rustls provider: tests run the way a
    /// product does (RFC 0003 rule 5).
    pub fn builder() -> crate::HttpClientBuilder {
        crate::HttpClient::builder()
    }
}
