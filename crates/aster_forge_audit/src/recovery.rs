//! The recovery file: what [`preserve_unconfirmed`] writes when a stopped writer still holds
//! records, and the one reader, [`recovered`], that turns it back into records an operator
//! replays with [`AuditLogStore::create_many`]. Writing the file without exposing it to other
//! users of the host, and publishing it atomically, is `publish`.
//!
//! A process killed between the temporary file's sync and its rename to `audit-<uuid>.json`
//! leaves a `.audit-<uuid>.tmp` file in the recovery directory (mode 0600 in an owner-only 0700
//! directory). It is a crash leftover, not a published recovery file: delete it safely, or rename
//! it to `audit-<uuid>.json` and pass it to [`recovered`] to replay its records (a partially
//! written temporary file is refused as malformed). Nothing removes these files automatically:
//! another writer may be publishing its own temporary file in the same directory.

mod publish;

use std::io;
use std::path::{Path, PathBuf};

use aster_forge_runtime::{BufferedWriterState, CommitRisk};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[cfg(doc)]
use crate::AuditLogStore;
use crate::{AuditLogCreate, AuditLogTruncation, AuditRecord, AuditWriter};

/// The file format [`preserve_unconfirmed`] writes and [`recovered`] reads. Version 2 added
/// each record's idempotency key (#232).
const RECOVERY_VERSION: u32 = 2;

/// The one field every recovery file version shares.
#[derive(Deserialize)]
struct VersionProbe {
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct AuditRecoveryEnvelope {
    version: u32,
    requires_database_reconciliation: bool,
    queued: usize,
    direct_pending: usize,
    batch_failure_records: usize,
    batch_failure_class: Option<String>,
    direct_failure_class: Option<String>,
    records: Vec<AuditRecoveryRecord>,
}

#[derive(Serialize, Deserialize)]
struct AuditRecoveryRecord {
    idempotency_key: String,
    user_id: i64,
    action: String,
    entity_type: String,
    entity_id: Option<i64>,
    entity_name: Option<String>,
    details: Option<String>,
    ip_address: Option<String>,
    user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "AuditLogTruncation::is_empty")]
    truncated: AuditLogTruncation,
    created_at: String,
}

impl From<AuditRecord> for AuditRecoveryRecord {
    fn from(record: AuditRecord) -> Self {
        let created_at = record.created_at().to_rfc3339();
        let truncated = record.truncated();
        let record = record.request().clone();
        Self {
            idempotency_key: record.idempotency_key.into_string(),
            user_id: record.user_id,
            action: record.action,
            entity_type: record.entity_type,
            entity_id: record.entity_id,
            entity_name: record.entity_name,
            details: record.details,
            ip_address: record.ip_address,
            user_agent: record.user_agent,
            truncated,
            created_at,
        }
    }
}

/// Whether a writer lane's last attempt failed.
#[derive(Clone, Copy)]
enum Lane {
    Failed,
    Clean,
}

impl Lane {
    const fn of<T>(failure: Option<&T>) -> Self {
        match failure {
            Some(_) => Self::Failed,
            None => Self::Clean,
        }
    }
}

/// What a lane's failed attempts may have left in the database: `UnknownCommit` once any of them
/// may have committed, whatever the last one (`failure`, if any) says.
fn failure_class(failed: Lane, commit: CommitRisk) -> Option<String> {
    let class = match (commit, failed) {
        (CommitRisk::MayHaveCommitted, _) => "UnknownCommit",
        (CommitRisk::Clear, Lane::Failed) => "NotCommitted",
        (CommitRisk::Clear, Lane::Clean) => return None,
    };
    Some(class.to_owned())
}

/// Persists unconfirmed audit records after a drain attempt, for operator reconciliation;
/// Forge never replays the file by itself.
///
/// The file (`version: 2`) carries each record's idempotency key and the time the writer
/// accepted it. The operator reconciles it with [`recovered`] and
/// [`AuditLogStore::create_many`], which stores each record with that time and does not
/// duplicate an entry whose row exists. It does re-create an entry whose row retention
/// (the upkeep, `AuditLogStore::upkeep`) has purged since, which retention then removes again.
///
/// # Errors
/// Returns filesystem, privacy validation, or serialization errors. No file is written when the
/// writer has no unconfirmed records.
///
/// The file is published by syncing a `.audit-<uuid>.tmp` file and renaming it to
/// `audit-<uuid>.json`. A process killed in between leaves the private `.tmp` file behind: it is
/// safe to delete, or rename to `audit-<uuid>.json` and pass to [`recovered`] (a partial file is
/// refused as malformed).
pub fn preserve_unconfirmed(writer: &AuditWriter, directory: &Path) -> io::Result<Option<PathBuf>> {
    let snapshot = writer.snapshot().writer;
    if snapshot.state != BufferedWriterState::Stopped {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stop the audit writer before preserving records",
        ));
    }
    let records = writer.unconfirmed();
    if records.is_empty() {
        return Ok(None);
    }
    let envelope = AuditRecoveryEnvelope {
        version: RECOVERY_VERSION,
        requires_database_reconciliation: true,
        queued: snapshot.queued,
        direct_pending: snapshot.direct_pending,
        batch_failure_records: snapshot
            .batch_failure_records
            .max(snapshot.batch_may_have_committed),
        batch_failure_class: failure_class(
            Lane::of(snapshot.batch_failure.as_ref()),
            if snapshot.batch_may_have_committed > 0 {
                CommitRisk::MayHaveCommitted
            } else {
                CommitRisk::Clear
            },
        ),
        direct_failure_class: failure_class(
            Lane::of(snapshot.direct_failure.as_ref()),
            snapshot.direct_commit,
        ),
        records: records.into_iter().map(Into::into).collect(),
    };
    let payload = serde_json::to_vec_pretty(&envelope)
        .map_err(|error| io::Error::other(format!("serialize audit recovery: {error}")))?;
    publish::write_private(directory, &payload).map(Some)
}

/// Why [`recovered`] refused a recovery file. `Display` names the problem and, for a record,
/// its position in the file, never a record value.
#[derive(Debug, thiserror::Error)]
pub enum AuditRecoveryError {
    /// The file could not be read.
    #[error("the audit recovery file could not be read")]
    Read(#[source] io::Error),
    /// The file is not a recovery envelope: not JSON, or a field missing or of the wrong type.
    /// The parser's own message is not kept, since it can quote record values.
    #[error("the audit recovery file is malformed at line {line}, column {column}")]
    Malformed {
        /// The line the parser stopped at.
        line: usize,
        /// The column the parser stopped at.
        column: usize,
    },
    /// The file was written in a format this build does not read.
    #[error("the audit recovery file has version {found}, this build reads version 2")]
    UnsupportedVersion {
        /// The version the file declares.
        found: u32,
    },
    /// The file does not ask for database reconciliation, so it is not one to replay.
    #[error("the audit recovery file does not require database reconciliation")]
    NotForReconciliation,
    /// A record's idempotency key is not a valid key.
    #[error("audit recovery record {index} has an invalid idempotency key")]
    InvalidKey {
        /// The record's position in the file, from 0.
        index: usize,
        /// The rule the key broke.
        #[source]
        problem: IdempotencyKeyError,
    },
    /// A record's time is not an RFC 3339 timestamp.
    #[error("audit recovery record {index} has an unreadable time")]
    UnreadableTime {
        /// The record's position in the file, from 0.
        index: usize,
    },
    /// A record's time is one no backend stores the same way
    /// ([`aster_forge_utils::time::storable`]).
    #[error("audit recovery record {index} has a time no backend stores")]
    UnstorableTime {
        /// The record's position in the file, from 0.
        index: usize,
        /// Why the time cannot be stored.
        #[source]
        problem: TimestampProblem,
    },
}

/// Reads a recovery file [`preserve_unconfirmed`] wrote back into the records it holds, each
/// with the time the writer accepted it, for [`AuditLogStore::create_many`].
///
/// This is the operator's reconciliation path after a restart, when the file is all that is
/// left of the writer's unconfirmed records: replaying them stores each entry with its original
/// time, and finds the entries an unknown commit did store. It is not a way for a product to
/// write audit rows with times of its choosing: products record through
/// [`AuditWriter`] or the store's `_in` methods, which the store dates.
///
/// The file is checked before any record is returned: `version` must be 2 and
/// `requires_database_reconciliation` true, every key must parse, and every time must be an
/// RFC 3339 timestamp every backend stores. Field limits are checked by `create_many`, before
/// it writes anything.
///
/// # Errors
///
/// [`AuditRecoveryError`] for the first problem found; nothing is returned then.
pub fn recovered(path: &Path) -> Result<Vec<AuditRecord>, AuditRecoveryError> {
    let bytes = std::fs::read(path).map_err(AuditRecoveryError::Read)?;
    let malformed = |error: serde_json::Error| AuditRecoveryError::Malformed {
        line: error.line(),
        column: error.column(),
    };
    // The version decides the record layout, so it is read alone first: a file of another
    // version is refused as that version, not as a malformed version 2 file.
    let VersionProbe { version } = serde_json::from_slice(&bytes).map_err(malformed)?;
    if version != RECOVERY_VERSION {
        return Err(AuditRecoveryError::UnsupportedVersion { found: version });
    }
    let envelope: AuditRecoveryEnvelope = serde_json::from_slice(&bytes).map_err(malformed)?;
    if !envelope.requires_database_reconciliation {
        return Err(AuditRecoveryError::NotForReconciliation);
    }
    envelope
        .records
        .into_iter()
        .enumerate()
        .map(|(index, record)| {
            let idempotency_key = IdempotencyKey::parse(&record.idempotency_key)
                .map_err(|problem| AuditRecoveryError::InvalidKey { index, problem })?;
            #[expect(
                clippy::map_err_ignore,
                reason = "chrono's parse error is a third-party type a public error does not \
                          carry (R4), and it says only that the text is not RFC 3339"
            )]
            let created_at = DateTime::parse_from_rfc3339(&record.created_at)
                .map_err(|_| AuditRecoveryError::UnreadableTime { index })?
                .with_timezone(&Utc);
            let created_at = storable(created_at)
                .map_err(|problem| AuditRecoveryError::UnstorableTime { index, problem })?;
            Ok(AuditRecord::recovered(
                AuditLogCreate {
                    idempotency_key,
                    user_id: record.user_id,
                    action: record.action,
                    entity_type: record.entity_type,
                    entity_id: record.entity_id,
                    entity_name: record.entity_name,
                    details: record.details,
                    ip_address: record.ip_address,
                    user_agent: record.user_agent,
                },
                created_at,
                record.truncated,
            ))
        })
        .collect()
}
