//! The `SeaORM` entities of the MFA tables: current state, crate-private. Products use
//! [`super::MfaStore`]; the migration entries carry the frozen DDL.

pub(crate) mod recovery_code;
pub(crate) mod totp_factor;
