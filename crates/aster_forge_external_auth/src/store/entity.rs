//! The `SeaORM` entities of the external auth tables: current state, crate-private. Products use
//! [`super::ExternalIdentityStore`]; the migration entries carry the frozen DDL.

pub(crate) mod identity;
pub(crate) mod login_flow;
pub(crate) mod pending_flow;
pub(crate) mod prepared_sign_in;
