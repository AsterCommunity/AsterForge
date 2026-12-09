//! Adopting a product's own TOTP secrets: the step `TotpImport` (feature `migrations`) writes
//! each judged record with.

use std::collections::BTreeSet;

use aster_forge_db::clock::Clock;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DbErr, EntityTrait as _,
    QueryFilter as _, QuerySelect as _, Set,
};

use super::keys::{Slot, aad};
use super::{MfaSecretKeys, Now, Result, database, ensure_factor, totp_factor};
use crate::mfa::totp::{TotpSecret, TotpStep};
use crate::shared::AccountId;

/// Makes `secret` the account's active TOTP secret in `db`, sealed with `keys` and Forge's
/// context, enabled at `enabled_at` (already storable), with the replay mark `last_used_step`:
/// steps up to and including it are refused afterwards. Any active secret and staged enrolment
/// of the account are replaced. The factor row is locked (inserted when missing) first, and its
/// update time is the clock read after that lock.
pub(in crate::mfa) async fn adopt(
    db: &impl InTransaction,
    keys: &MfaSecretKeys,
    clock: &Clock,
    account: AccountId,
    secret: &TotpSecret,
    enabled_at: DateTime<Utc>,
    last_used_step: Option<TotpStep>,
) -> Result<()> {
    let factor = ensure_factor(db, account).await?;
    let now = Now::read(clock, &factor)?;
    let envelope = keys
        .sealer
        .seal(aad(account, Slot::Active).as_bytes(), secret.expose_bytes())
        .map_err(super::MfaStoreError::Sealing)?;
    totp_factor::ActiveModel {
        account_id: Set(account.get()),
        secret_envelope: Set(Some(envelope)),
        enabled_at: Set(Some(enabled_at)),
        last_used_step: Set(last_used_step.map(TotpStep::get)),
        pending_envelope: Set(None),
        pending_expires_at: Set(None),
        updated_at: Set(now.at),
    }
    .update(db)
    .await
    .map_err(database)?;
    Ok(())
}

/// The accounts with an active TOTP secret.
pub(in crate::mfa) async fn accounts_with_totp(
    conn: &impl ConnectionTrait,
) -> std::result::Result<BTreeSet<i64>, DbErr> {
    Ok(totp_factor::Entity::find()
        .select_only()
        .column(totp_factor::Column::AccountId)
        .filter(totp_factor::Column::SecretEnvelope.is_not_null())
        .into_tuple::<i64>()
        .all(conn)
        .await?
        .into_iter()
        .collect())
}
