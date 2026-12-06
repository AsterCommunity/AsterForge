//! S3-compatible endpoint and bucket normalization helpers.
//!
//! S3-compatible providers often encode the bucket either in configuration or in the endpoint URL.
//! This module extracts a consistent bucket and endpoint pair while rejecting ambiguous or malformed
//! values before a storage driver attempts to connect.

use http::Uri;

#[derive(Debug, Clone, PartialEq, Eq)]
/// Normalized S3-compatible endpoint and bucket values.
pub struct NormalizedS3Config {
    /// Endpoint URL, or an empty string when the provider default endpoint should be used.
    pub endpoint: String,
    /// Bucket name with surrounding whitespace removed.
    pub bucket: String,
}

/// Errors returned while normalizing S3-compatible configuration. `Display` never shows the
/// endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum S3ConfigError {
    /// The bucket field is required but was empty.
    #[error("the S3 bucket is required")]
    MissingBucket,
    /// The endpoint URL was malformed or used an unsupported scheme.
    #[error("invalid S3 endpoint: {0}")]
    InvalidEndpoint(S3EndpointProblem),
}

/// Why an S3 endpoint was refused ([`S3ConfigError::InvalidEndpoint`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum S3EndpointProblem {
    /// The endpoint has a fragment (`#...`).
    HasFragment,
    /// The endpoint is not a URI.
    NotUri,
    /// The endpoint has no scheme.
    MissingScheme,
    /// The scheme is neither `http` nor `https`.
    NotHttpScheme,
    /// The endpoint has no host.
    MissingHost,
    /// The endpoint has a query string.
    HasQuery,
}

impl std::fmt::Display for S3EndpointProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::HasFragment => "it must not include a fragment",
            Self::NotUri => "it is not a URL",
            Self::MissingScheme => "it must start with http:// or https://",
            Self::NotHttpScheme => "it must use http:// or https://",
            Self::MissingHost => "it must include a host",
            Self::HasQuery => "it must not include a query string",
        })
    }
}

/// Normalizes and validates an S3-compatible endpoint and bucket pair.
///
/// # Errors
///
/// Returns [`S3ConfigError::MissingBucket`] when the trimmed bucket is empty, or
/// [`S3ConfigError::InvalidEndpoint`] when a non-empty endpoint is malformed, lacks an HTTP(S)
/// scheme or hostname, or contains a query string or fragment.
pub fn normalize_s3_endpoint_and_bucket(
    endpoint: &str,
    bucket: &str,
) -> std::result::Result<NormalizedS3Config, S3ConfigError> {
    let endpoint = endpoint.trim();
    let bucket = bucket.trim().to_string();

    if endpoint.is_empty() {
        if bucket.is_empty() {
            return Err(S3ConfigError::MissingBucket);
        }

        return Ok(NormalizedS3Config {
            endpoint: String::new(),
            bucket,
        });
    }

    let invalid = S3ConfigError::InvalidEndpoint;
    if endpoint.contains('#') {
        return Err(invalid(S3EndpointProblem::HasFragment));
    }
    let uri: Uri = endpoint
        .parse()
        .map_err(|_| invalid(S3EndpointProblem::NotUri))?;
    let scheme = uri
        .scheme_str()
        .ok_or(invalid(S3EndpointProblem::MissingScheme))?;
    if scheme != "http" && scheme != "https" {
        return Err(invalid(S3EndpointProblem::NotHttpScheme));
    }
    uri.authority()
        .ok_or(invalid(S3EndpointProblem::MissingHost))?;
    if uri.query().is_some() {
        return Err(invalid(S3EndpointProblem::HasQuery));
    }

    if bucket.is_empty() {
        return Err(S3ConfigError::MissingBucket);
    }

    Ok(NormalizedS3Config {
        endpoint: endpoint.trim_end_matches('/').to_string(),
        bucket,
    })
}

#[cfg(test)]
mod tests {
    use super::{S3ConfigError, S3EndpointProblem, normalize_s3_endpoint_and_bucket};

    #[test]
    fn allows_standard_s3_endpoint_without_rewriting() {
        let normalized =
            normalize_s3_endpoint_and_bucket("https://s3.example.com/custom/path", "archive")
                .expect("normalized S3 config");

        assert_eq!(normalized.endpoint, "https://s3.example.com/custom/path");
        assert_eq!(normalized.bucket, "archive");
    }

    #[test]
    fn trims_trailing_endpoint_slashes() {
        let normalized =
            normalize_s3_endpoint_and_bucket("https://s3.example.com/custom/path/", "archive")
                .expect("normalized S3 config");

        assert_eq!(normalized.endpoint, "https://s3.example.com/custom/path");
    }

    #[test]
    fn rejects_missing_bucket_for_any_s3_compatible_endpoint() {
        assert_eq!(
            normalize_s3_endpoint_and_bucket("https://s3.example.com", "")
                .expect_err("missing bucket should fail"),
            S3ConfigError::MissingBucket
        );
    }

    #[test]
    fn allows_empty_endpoint_when_bucket_is_present() {
        let normalized =
            normalize_s3_endpoint_and_bucket("   ", " archive ").expect("bucket-only config");

        assert_eq!(normalized.endpoint, "");
        assert_eq!(normalized.bucket, "archive");
    }

    #[test]
    fn rejects_endpoint_without_http_scheme_or_host() {
        for (endpoint, problem) in [
            ("s3.example.com", S3EndpointProblem::MissingScheme),
            ("ftp://s3.example.com", S3EndpointProblem::NotHttpScheme),
            ("https:///missing-host", S3EndpointProblem::NotUri),
            ("https://s3.example.com?x=1", S3EndpointProblem::HasQuery),
            (
                "https://s3.example.com/root#fragment",
                S3EndpointProblem::HasFragment,
            ),
            ("https://exa mple.com", S3EndpointProblem::NotUri),
        ] {
            let error = normalize_s3_endpoint_and_bucket(endpoint, "archive")
                .expect_err("the endpoint is refused");
            assert_eq!(error, S3ConfigError::InvalidEndpoint(problem), "{endpoint}");
            assert!(!error.to_string().contains("example"), "{error}");
        }
    }

    #[test]
    fn errors_are_std_errors_with_fixed_text() {
        let error: Box<dyn std::error::Error> = Box::new(S3ConfigError::MissingBucket);
        assert_eq!(error.to_string(), "the S3 bucket is required");
        assert_eq!(
            S3ConfigError::InvalidEndpoint(S3EndpointProblem::HasQuery).to_string(),
            "invalid S3 endpoint: it must not include a query string"
        );
    }
}
