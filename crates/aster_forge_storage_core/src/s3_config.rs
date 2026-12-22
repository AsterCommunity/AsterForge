//! S3-compatible endpoint and bucket normalization helpers.

use http::Uri;

#[derive(Debug, Clone, PartialEq, Eq)]
/// Normalized S3-compatible endpoint and bucket values.
pub struct NormalizedS3Config {
    /// Endpoint URL, or an empty string when the provider default endpoint should be used.
    pub endpoint: String,
    /// Validated bucket name with surrounding whitespace removed.
    pub bucket: String,
}

/// Errors returned while normalizing S3-compatible configuration. `Display` never shows the
/// endpoint or the bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum S3ConfigError {
    /// The bucket field is required but was empty.
    #[error("the S3 bucket is required")]
    MissingBucket,
    /// The bucket name breaks the S3 naming rules.
    #[error("invalid S3 bucket: {0}")]
    InvalidBucket(S3BucketProblem),
    /// The endpoint URL was malformed or used an unsupported scheme.
    #[error("invalid S3 endpoint: {0}")]
    InvalidEndpoint(S3EndpointProblem),
}

/// Why an S3 bucket name was refused ([`S3ConfigError::InvalidBucket`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum S3BucketProblem {
    /// The bucket is shorter than 3 characters.
    TooShort,
    /// The bucket is longer than 63 characters.
    TooLong,
    /// The bucket contains a character other than a lowercase ASCII letter, digit, `.` or `-`.
    InvalidCharacter,
    /// The bucket does not begin and end with a lowercase ASCII letter or digit.
    InvalidStartOrEnd,
    /// The bucket contains two adjacent periods.
    AdjacentPeriods,
}

impl std::fmt::Display for S3BucketProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TooShort => "it must be at least 3 characters long",
            Self::TooLong => "it must be at most 63 characters long",
            Self::InvalidCharacter => {
                "it must contain only lowercase letters, digits, periods and hyphens"
            }
            Self::InvalidStartOrEnd => "it must begin and end with a lowercase letter or digit",
            Self::AdjacentPeriods => "it must not contain two adjacent periods",
        })
    }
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
/// The bucket is trimmed and must be a valid S3 bucket name: 3 to 63 characters from lowercase
/// ASCII letters, digits, `.` and `-`, beginning and ending with a lowercase letter or digit,
/// without two adjacent periods. A valid bucket therefore cannot contain `/`, whitespace or
/// non-ASCII characters, which could otherwise rewrite the request path or host it is joined into.
///
/// # Endpoint trust
///
/// `endpoint` may name any host, including loopback, private-network and link-local/metadata
/// addresses. This helper deliberately does not block them: an internal `MinIO` or on-premises S3
/// deployment is legitimate. The endpoint is operator configuration, never untrusted request
/// input; the configuration surface that supplies it (config file, environment, administration
/// API) must be trusted and authenticated, because a writer can point storage traffic at any
/// address the process can reach.
///
/// # Errors
///
/// Returns [`S3ConfigError::MissingBucket`] when the trimmed bucket is empty,
/// [`S3ConfigError::InvalidBucket`] when it breaks the S3 naming rules, or
/// [`S3ConfigError::InvalidEndpoint`] when a non-empty endpoint is malformed, lacks an HTTP(S)
/// scheme or hostname, or contains a query string or fragment.
pub fn normalize_s3_endpoint_and_bucket(
    endpoint: &str,
    bucket: &str,
) -> std::result::Result<NormalizedS3Config, S3ConfigError> {
    let endpoint = endpoint.trim();
    let bucket = bucket.trim();

    if endpoint.is_empty() {
        validate_bucket(bucket)?;
        return Ok(NormalizedS3Config {
            endpoint: String::new(),
            bucket: bucket.to_string(),
        });
    }

    let invalid = S3ConfigError::InvalidEndpoint;
    if endpoint.contains('#') {
        return Err(invalid(S3EndpointProblem::HasFragment));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "the failure is mapped to a Forge problem enum (R4); `InvalidUri` names \
                  nothing a caller acts on"
    )]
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

    validate_bucket(bucket)?;

    Ok(NormalizedS3Config {
        endpoint: endpoint.trim_end_matches('/').to_string(),
        bucket: bucket.to_string(),
    })
}

/// Validates an already-trimmed bucket name against the S3 naming rules.
fn validate_bucket(bucket: &str) -> std::result::Result<(), S3ConfigError> {
    if bucket.is_empty() {
        return Err(S3ConfigError::MissingBucket);
    }
    let invalid = S3ConfigError::InvalidBucket;
    let bytes = bucket.as_bytes();
    if !bytes
        .iter()
        .all(|&byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.'))
    {
        return Err(invalid(S3BucketProblem::InvalidCharacter));
    }
    if bytes.len() < 3 {
        return Err(invalid(S3BucketProblem::TooShort));
    }
    if bytes.len() > 63 {
        return Err(invalid(S3BucketProblem::TooLong));
    }
    let [first, .., last] = bytes else {
        return Err(invalid(S3BucketProblem::TooShort));
    };
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if !alphanumeric(*first) || !alphanumeric(*last) {
        return Err(invalid(S3BucketProblem::InvalidStartOrEnd));
    }
    if bucket.contains("..") {
        return Err(invalid(S3BucketProblem::AdjacentPeriods));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        S3BucketProblem, S3ConfigError, S3EndpointProblem, normalize_s3_endpoint_and_bucket,
    };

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
        assert_eq!(
            normalize_s3_endpoint_and_bucket("", "  ").expect_err("missing bucket should fail"),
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
    fn accepts_valid_s3_bucket_names() {
        let at_max = "a".repeat(63);
        for bucket in ["abc", "archive", "my-bucket.v1", "a.b.c", at_max.as_str()] {
            for endpoint in ["", "https://s3.example.com"] {
                let normalized = normalize_s3_endpoint_and_bucket(endpoint, bucket)
                    .unwrap_or_else(|error| panic!("{bucket:?} under {endpoint:?}: {error}"));
                assert_eq!(normalized.bucket, bucket);
            }
        }
    }

    #[test]
    fn rejects_bucket_names_that_break_s3_rules() {
        let too_long = "a".repeat(64);
        for (bucket, problem) in [
            ("ab", S3BucketProblem::TooShort),
            ("a", S3BucketProblem::TooShort),
            (too_long.as_str(), S3BucketProblem::TooLong),
            ("Archive", S3BucketProblem::InvalidCharacter),
            ("my_bucket", S3BucketProblem::InvalidCharacter),
            ("a/b", S3BucketProblem::InvalidCharacter),
            ("a\\b", S3BucketProblem::InvalidCharacter),
            ("a b", S3BucketProblem::InvalidCharacter),
            ("a\tb", S3BucketProblem::InvalidCharacter),
            ("bucket\u{e9}", S3BucketProblem::InvalidCharacter),
            ("-abc", S3BucketProblem::InvalidStartOrEnd),
            ("abc-", S3BucketProblem::InvalidStartOrEnd),
            (".abc", S3BucketProblem::InvalidStartOrEnd),
            ("abc.", S3BucketProblem::InvalidStartOrEnd),
            ("a..b", S3BucketProblem::AdjacentPeriods),
            ("a...b", S3BucketProblem::AdjacentPeriods),
        ] {
            for endpoint in ["", "https://s3.example.com"] {
                let error = normalize_s3_endpoint_and_bucket(endpoint, bucket)
                    .expect_err("the bucket is refused");
                assert_eq!(
                    error,
                    S3ConfigError::InvalidBucket(problem),
                    "{bucket:?} under {endpoint:?}"
                );
            }
        }
    }

    #[test]
    fn endpoint_errors_take_precedence_over_bucket_errors() {
        assert_eq!(
            normalize_s3_endpoint_and_bucket("ftp://s3.example.com", "Bad/Bucket")
                .expect_err("the endpoint is refused first"),
            S3ConfigError::InvalidEndpoint(S3EndpointProblem::NotHttpScheme)
        );
        assert_eq!(
            normalize_s3_endpoint_and_bucket("", "Bad/Bucket")
                .expect_err("the bucket is still validated without an endpoint"),
            S3ConfigError::InvalidBucket(S3BucketProblem::InvalidCharacter)
        );
    }

    #[test]
    fn bucket_errors_never_echo_the_bucket() {
        for bucket in ["Secret/Bucket", "SeCrEt", "a..SeCrEt", "-SeCrEt"] {
            let error =
                normalize_s3_endpoint_and_bucket("", bucket).expect_err("the bucket is refused");
            let shown = error.to_string();
            assert!(
                !shown.contains("Secret") && !shown.contains("SeCrEt"),
                "{shown}"
            );
            assert!(shown.starts_with("invalid S3 bucket: "), "{shown}");
        }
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
        for (problem, expected) in [
            (
                S3BucketProblem::TooShort,
                "invalid S3 bucket: it must be at least 3 characters long",
            ),
            (
                S3BucketProblem::TooLong,
                "invalid S3 bucket: it must be at most 63 characters long",
            ),
            (
                S3BucketProblem::InvalidCharacter,
                "invalid S3 bucket: it must contain only lowercase letters, digits, periods and hyphens",
            ),
            (
                S3BucketProblem::InvalidStartOrEnd,
                "invalid S3 bucket: it must begin and end with a lowercase letter or digit",
            ),
            (
                S3BucketProblem::AdjacentPeriods,
                "invalid S3 bucket: it must not contain two adjacent periods",
            ),
        ] {
            assert_eq!(S3ConfigError::InvalidBucket(problem).to_string(), expected);
        }
    }
}
