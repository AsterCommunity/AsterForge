//! The `SeaORM` entities of the sessions and pending sign-ins tables, whose migrations belong to
//! the accounts domain (`accounts::migrations()`): the session and sign-in code in
//! [`crate::sessions`] and [`crate::sign_in`] writes them. The account table's own entity stays
//! private to the account rows.

pub(crate) mod pending_sign_in;
pub(crate) mod session;
