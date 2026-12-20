//! Test support (feature `test-support`): the retention cleanup and the writer's fault control.
//!
//! Enable the feature in `[dev-dependencies]` only; nothing here belongs in a production build.
//! It also enables `aster_forge_db/test-support`, whose build script fails a release-profile
//! build, so a shipping build that enables it does not compile.
//!
//! The retention cleanup ([`AuditLogRetention`]) lets tests pass their own budget to
//! `AuditLogStore::delete_expired`; the fault control ([`AuditWriterFaults`], from
//! [`AuditWriter::faults`](crate::AuditWriter::faults)) arms deterministic refusals and write
//! failures on an [`AuditWriter`](crate::AuditWriter) (#913).

pub use crate::db_writer::{AuditWriterFault, AuditWriterFaults};
pub use crate::store::retention::AuditLogRetention;
