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
#[cfg(all(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
compile_error!(
    "aster_forge_http: features `rustls-aws-lc-rs` and `native-tls` choose this crate's TLS \
     backend and are mutually exclusive; enable exactly one (or none), and find the edge that \
     enabled the other with `cargo tree -e features -i aster_forge_http`"
);

mod buffered;
mod builder;
mod client;
mod error;
mod response_body;
mod tls;

pub use buffered::{BufferedHttpError, execute_reqwest_buffered_limited};
pub use builder::{HttpClientBuilder, HttpClientSettings, HttpProxySetting};
pub use client::{HttpClient, HttpObservation, HttpObserver, HttpOutcome, HttpRequestBuilder};
pub use error::{HttpClientBuildError, HttpTransportError, HttpTransportKind};
pub use response_body::{ResponseBodyError, read_reqwest_body_limited};
pub use tls::require_tls;

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )]

    /// A token in the test URLs, which no rendering of an error may show.
    pub const CANARY: &str = "canary-token";

    /// A builder as a product makes one. Nothing installs a rustls provider: tests run the way a
    /// product does (RFC 0003 rule 5).
    pub fn builder() -> crate::HttpClientBuilder {
        crate::HttpClient::builder()
    }

    /// Asserts that neither `Display` nor `Debug` of `error`, or of any link of its source
    /// chain, shows [`CANARY`]. Returns the chain's length.
    pub fn assert_redacted(error: &dyn std::error::Error) -> usize {
        let mut links = 0;
        let mut link = Some(error);
        while let Some(current) = link {
            for text in [current.to_string(), format!("{current:?}")] {
                assert!(!text.contains(CANARY), "{text}");
            }
            links += 1;
            link = current.source();
        }
        links
    }
}
