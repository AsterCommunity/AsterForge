//! The schema names of `aster_forge_runtime_leases` the frozen entries use. The entity carries
//! the same names as literals; a test pins it to these.

/// Runtime lease table name.
pub(crate) const TABLE: &str = "aster_forge_runtime_leases";
/// Runtime lease identifier column name.
pub(crate) const ID: &str = "lease_id";
/// Runtime lease owner column name.
pub(crate) const OWNER_ID: &str = "owner_id";
/// Runtime lease expiry column name.
pub(crate) const EXPIRES_AT: &str = "expires_at";
/// Runtime lease last-renewed column name.
pub(crate) const LAST_RENEWED_AT: &str = "last_renewed_at";
/// Runtime lease created-at column name.
pub(crate) const CREATED_AT: &str = "created_at";
/// Runtime lease updated-at column name.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Runtime lease generation (fencing token) column name.
pub(crate) const GENERATION: &str = "generation";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    OWNER_ID,
    EXPIRES_AT,
    LAST_RENEWED_AT,
    CREATED_AT,
    UPDATED_AT,
    GENERATION,
];
