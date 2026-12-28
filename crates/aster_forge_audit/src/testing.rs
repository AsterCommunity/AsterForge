//! Test support (feature `test-support`): the retention cleanup and the writer's fault control.
//!
//! Enable the feature in `[dev-dependencies]` only; nothing here belongs in a production build.
//! It also enables `aster_forge_db/test-support`, whose build script fails a release-profile
//! build, so a shipping build that enables it does not compile.
//!
//! The retention cleanup ([`AuditLogRetention`]) lets tests pass their own budget to
//! `AuditLogStore::delete_expired`; the fault control ([`AuditWriterFaults`], from
//! [`AuditWriter::faults`](crate::AuditWriter::faults)) arms deterministic refusals and write
//! failures on an [`AuditWriter`](crate::AuditWriter) (#913); [`accepted_record`] builds a
//! dated [`crate::AuditRecord`] with a chosen key for replay and conflict tests.

use chrono::{DateTime, Utc};

pub use crate::db_writer::{AuditWriterFault, AuditWriterFaults};
pub use crate::store::retention::AuditLogRetention;

/// The record a writer would accept for `request` at `created_at`: the request as given (its key
/// kept) with its free text fitted and the time in stored form (sub-microsecond digits
/// truncated, a reading no backend stores refused), without any persistence or writer state,
/// for a product test that replays or conflicts chosen records through
/// `AuditLogStore::create_many`.
///
/// # Errors
///
/// [`aster_forge_utils::time::TimestampProblem`] when `created_at` is not a stored-form time, as
/// the writer's admission refuses such a clock reading.
pub fn accepted_record(
    request: crate::AuditLogCreate,
    created_at: DateTime<Utc>,
) -> Result<crate::AuditRecord, aster_forge_utils::time::TimestampProblem> {
    let created_at = aster_forge_utils::time::storable(created_at)?;
    Ok(crate::AuditRecord::accepted(request, created_at))
}
