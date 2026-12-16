//! The stores on every backend (`SQLite` always; `PostgreSQL` and `MySQL` with
//! `database-container-tests`). Tables are created only by the domain's migrations, through
//! `run_product_migrations`. The link, sign-in and flow methods are crate-private, so the tests
//! live in the crate.

use aster_forge_db::clock::TxnClock;

use super::flows::{BrowserBinding, ExternalAuthFlowStore, StateHash};
use super::identities::link::ProfileSnapshot;
use super::{ExternalIdentity, ExternalIdentityStore};
use crate::AuthTxn;
use crate::stage::{Flow, Holder, Identity};

mod events;
mod flows;
mod identities;

/// Pins the clock of the store's lock-taking work to [`TxnClock`] (#852): each call fails to
/// compile if its function goes back to `&Clock` or `&self`, where `now_unlocked` compiles.
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
fn lock_taking_work_reads_a_txn_clock<'a, H: Holder>(
    flow_txn: &'a AuthTxn<'a, Flow, H>,
    identity_txn: &'a AuthTxn<'a, Identity, H>,
    clock: &'a TxnClock,
    state: &'a StateHash,
    binding: &'a BrowserBinding,
    found: &'a ExternalIdentity,
    profile: ProfileSnapshot<'a>,
) -> impl Sized + 'a {
    (
        ExternalAuthFlowStore::consume_login_row(flow_txn, clock, state, binding),
        ExternalIdentityStore::sign_in_row(identity_txn, clock, found, found.provider, profile),
    )
}
