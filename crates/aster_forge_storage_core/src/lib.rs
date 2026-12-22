//! Shared storage utility helpers for Aster services.
//!
//! The crate contains storage-adjacent primitives that are independent of concrete drivers:
//! safe relative object-key handling and S3-compatible endpoint normalization. Driver traits,
//! connector wiring, and credential storage remain in application crates where policy decisions
//! belong.
//!
//! # Object keys
//!
//! The object-key helpers keep object keys relative, slash-separated, and safe to join with storage
//! prefixes. They reject path escape attempts while preserving existing prefix placement rules that
//! may matter for S3 bucket policies or migrated objects.
//!
//! # S3-compatible endpoints
//!
//! S3-compatible providers often encode the bucket either in configuration or in the endpoint URL.
//! [`normalize_s3_endpoint_and_bucket`] extracts a consistent bucket and endpoint pair while
//! rejecting ambiguous or malformed values before a storage driver attempts to connect. Bucket
//! names must follow the S3 naming rules (3–63 lowercase ASCII letters, digits, `.` and `-`,
//! beginning and ending with a letter or digit, no two adjacent periods).
//!
//! The endpoint may point at any host, including loopback, private-network and link-local
//! addresses: that is operator configuration, not request input, and internal `MinIO` or
//! on-premises deployments are legitimate. The configuration surface that supplies it must be
//! trusted and authenticated; this crate deliberately does not filter addresses.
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

mod object_key;
mod s3_config;

pub use object_key::{
    join_key_prefix, normalize_object_key, normalize_object_prefix, normalize_relative_key,
    strip_key_prefix,
};
pub use s3_config::{
    NormalizedS3Config, S3BucketProblem, S3ConfigError, S3EndpointProblem,
    normalize_s3_endpoint_and_bucket,
};

/// Result type returned by storage core helpers.
pub type Result<T> = std::result::Result<T, StorageCoreError>;

/// Errors produced by storage core helpers. `Display` never shows the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StorageCoreError {
    /// The object key is not a safe relative storage path.
    #[error("invalid object key: {0}")]
    InvalidObjectKey(ObjectKeyProblem),
}

/// Why an object key or prefix was refused ([`StorageCoreError::InvalidObjectKey`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKeyProblem {
    /// A segment is `..` (after `\` is read as `/`).
    ParentSegment,
    /// The first segment is a Windows drive prefix (`C:`).
    DrivePrefix,
    /// The key is empty or root-like, so it would target the storage namespace root.
    NamespaceRoot,
}

impl std::fmt::Display for ObjectKeyProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ParentSegment => "it contains a parent-directory segment",
            Self::DrivePrefix => "it starts with a drive prefix",
            Self::NamespaceRoot => "it targets the storage namespace root",
        })
    }
}
