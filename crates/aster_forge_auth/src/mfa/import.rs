//! Importing a product's own TOTP secrets into Forge's factor table, once, in its adoption
//! migration (features `mfa` and `migrations`): [`TotpImport`], its report and its refusals.

use std::collections::BTreeSet;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::time::storable;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, Query};
use sea_orm::{ConnectionTrait as _, DbErr};
use sea_orm_migration::prelude::SchemaManager;
use zeroize::Zeroizing;

use super::store::adopt::{accounts_with_totp, adopt};
use super::totp::TotpSecret;
use super::{MfaSecretKeys, TOTP_SKEW_STEPS, TOTP_STEP_SECONDS, TotpStep};
use crate::AccountId;

mod error;
mod report;

pub use error::TotpImportError;
pub use report::{TotpImportProblem, TotpImportReport, TotpRefusal};

/// The TOTP table the import writes.
const TOTP_TABLE: &str = "aster_forge_auth_totp_factors";

/// A TOTP secret the product decrypted with its own key, for [`ImportedTotp`]. It has no `Debug`
/// or `Display` of its value, and its memory is zeroed on drop; no refusal, error or log line
/// carries it.
pub struct TotpImportSecret(Zeroizing<Vec<u8>>);

impl TotpImportSecret {
    /// The decrypted secret, taken over (the caller's buffer is moved in, not copied).
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

impl std::fmt::Debug for TotpImportSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TotpImportSecret(..)")
    }
}

/// One of the product's active TOTP factors, decrypted: what [`TotpImport`] imports.
#[derive(Debug)]
pub struct ImportedTotp {
    account: AccountId,
    secret: TotpImportSecret,
    enabled_at: DateTime<Utc>,
    last_used_step: Option<TotpStep>,
}

impl ImportedTotp {
    /// The factor of `account`: its `secret`, when the product enabled it, and the product's
    /// replay mark, the latest step it accepted a code for (its own used-step records, at their
    /// maximum).
    ///
    /// The mark is about steps: steps up to and including it are refused after the import. That
    /// covers every code the product accepted only if it recorded the step Forge would spend (the
    /// later one when two steps of the window share six digits). `None` starts the mark empty,
    /// which is safe only when no step the product accepted can still be in Forge's window: stop
    /// the product's TOTP verification for 90 seconds (three steps) before importing with `None`
    /// when it accepts at most one step ahead and its clock agrees with Forge's, one step more for
    /// each further step it accepts and for the clock difference.
    #[must_use]
    pub const fn new(
        account: AccountId,
        secret: TotpImportSecret,
        enabled_at: DateTime<Utc>,
        last_used_step: Option<TotpStep>,
    ) -> Self {
        Self {
            account,
            secret,
            enabled_at,
            last_used_step,
        }
    }

    /// The account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.account
    }
}

/// What [`TotpImport::run`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TotpImportOutcome {
    /// Every factor is in Forge's table now.
    Imported {
        /// The factors written.
        factors: u64,
    },
    /// Every factor's account already had an active Forge secret: the import ran before (its
    /// migration was not recorded yet), and nothing was done.
    AlreadyImported,
}

/// A product's active TOTP factors, decrypted by the product, written into
/// `aster_forge_auth_totp_factors` and sealed with Forge's keys, in one transaction.
///
/// Every record is judged before anything changes, and a refusal lists each refused account with
/// its problem and what to do ([`TotpImportProblem`]); it never carries a secret. The import
/// reads the account table and Forge's factor table only, and deletes nothing of the product's:
/// dropping its own MFA tables is the product's later migration, once this one is recorded.
///
/// **Order.** It is its own recorded product migration, after the account import
/// (`accounts::import::AccountImport`): every factor's account must be in the account table.
///
/// ```ignore
/// // AsterDrive's m…_000003_import_totp: its key opens its own rows.
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     let records = drive_totp_factors(manager, &drive_key).await?; // decrypt, max used step
///     TotpImport::new(forge_keys(), clock()).run(manager, records).await?;
///     Ok(())
/// }
/// ```
#[derive(Clone)]
pub struct TotpImport {
    keys: MfaSecretKeys,
    clock: Clock,
}

impl std::fmt::Debug for TotpImport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("TotpImport").finish_non_exhaustive()
    }
}

/// The records judged: the report, the records ready to write, and whether the import already
/// ran.
struct Judged {
    report: TotpImportReport,
    ready: Vec<Ready>,
    already_imported: bool,
}

/// A record that passed: its secret in range and its time storable.
struct Ready {
    account: AccountId,
    secret: TotpSecret,
    enabled_at: DateTime<Utc>,
    last_used_step: Option<TotpStep>,
}

impl TotpImport {
    /// The import sealing with `keys` (the MFA store's), reading `clock` (the process's).
    #[must_use]
    pub const fn new(keys: MfaSecretKeys, clock: Clock) -> Self {
        Self { keys, clock }
    }

    /// What the import would do with `records`, changing nothing: every refused account and its
    /// problem. `None` when the import already ran. Products run it before an upgrade, on a
    /// `SchemaManager::new(&db)`, and print the report.
    ///
    /// # Errors
    ///
    /// [`TotpImportError::TargetMissing`] without the account or factor table,
    /// [`TotpImportError::Clock`] and [`TotpImportError::Database`]. Refusals are in the report.
    pub async fn check(
        &self,
        manager: &SchemaManager<'_>,
        records: &[ImportedTotp],
    ) -> Result<Option<TotpImportReport>, TotpImportError> {
        let judged = self.judge(manager, records).await?;
        Ok((!judged.already_imported).then_some(judged.report))
    }

    /// Imports `records`, as the type describes: judges every record first, then writes all of
    /// them in one transaction.
    ///
    /// # Errors
    ///
    /// As [`Self::check`], plus [`TotpImportError::Refused`] with the report when any record is
    /// refused (nothing changed), and [`TotpImportError::Store`] when a write fails (the
    /// transaction rolls back).
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
        records: Vec<ImportedTotp>,
    ) -> Result<TotpImportOutcome, TotpImportError> {
        let judged = self.judge(manager, &records).await?;
        if judged.already_imported {
            aster_forge_logging::debug!(table = TOTP_TABLE, "TOTP factors already imported");
            return Ok(TotpImportOutcome::AlreadyImported);
        }
        if !judged.report.is_importable() {
            return Err(TotpImportError::Refused(Box::new(judged.report)));
        }
        drop(records);
        let db = manager.get_connection();
        let ready = &judged.ready;
        let factors = with_transaction(db, async |txn| {
            for record in ready {
                adopt(
                    txn,
                    &self.keys,
                    &self.clock,
                    record.account,
                    &record.secret,
                    record.enabled_at,
                    record.last_used_step,
                )
                .await
                .map_err(TotpImportError::Store)?;
            }
            Ok::<_, TotpImportError>(u64::try_from(ready.len()).unwrap_or(u64::MAX))
        })
        .await?;
        aster_forge_logging::info!(table = TOTP_TABLE, factors, "product TOTP factors imported");
        Ok(TotpImportOutcome::Imported { factors })
    }

    /// Judges every record against the account table, Forge's factors and the clock.
    async fn judge(
        &self,
        manager: &SchemaManager<'_>,
        records: &[ImportedTotp],
    ) -> Result<Judged, TotpImportError> {
        for table in [crate::ACCOUNTS_TABLE, TOTP_TABLE] {
            if !manager.has_table(table).await? {
                return Err(TotpImportError::TargetMissing { table });
            }
        }
        let db = manager.get_connection();
        let live = live_accounts(db).await?;
        let with_totp = accounts_with_totp(db).await?;
        if !records.is_empty()
            && records
                .iter()
                .all(|record| with_totp.contains(&record.account.get()))
        {
            return Ok(Judged {
                report: TotpImportReport::default(),
                ready: Vec::new(),
                already_imported: true,
            });
        }
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(TotpImportError::Clock)?;
        let latest = now.timestamp().div_euclid(TOTP_STEP_SECONDS) + TOTP_SKEW_STEPS;
        let mut seen = BTreeSet::new();
        let mut refused = Vec::new();
        let mut ready = Vec::with_capacity(records.len());
        for record in records {
            let account = record.account;
            match judge_one(record, &live, &with_totp, &mut seen, latest) {
                Ok(passed) => ready.push(passed),
                Err(problem) => refused.push(TotpRefusal { account, problem }),
            }
        }
        Ok(Judged {
            report: TotpImportReport { refused },
            ready,
            already_imported: false,
        })
    }
}

/// One record judged: ready to write, or its problem. `seen` holds the accounts judged before.
fn judge_one(
    record: &ImportedTotp,
    live: &BTreeSet<i64>,
    with_totp: &BTreeSet<i64>,
    seen: &mut BTreeSet<i64>,
    latest_step: i64,
) -> Result<Ready, TotpImportProblem> {
    let account = record.account.get();
    if !seen.insert(account) {
        return Err(TotpImportProblem::Duplicate);
    }
    if !live.contains(&account) {
        return Err(TotpImportProblem::UnknownAccount);
    }
    if with_totp.contains(&account) {
        return Err(TotpImportProblem::FactorExists);
    }
    let bytes = record.secret.0.len();
    let secret =
        TotpSecret::from_bytes(&record.secret.0).ok_or(TotpImportProblem::SecretSize { bytes })?;
    let enabled_at = storable(record.enabled_at).map_err(TotpImportProblem::EnabledAt)?;
    if record
        .last_used_step
        .is_some_and(|step| step.get() > latest_step)
    {
        return Err(TotpImportProblem::StepAfterTheWindow);
    }
    Ok(Ready {
        account: record.account,
        secret,
        enabled_at,
        last_used_step: record.last_used_step,
    })
}

/// The live accounts' ids.
async fn live_accounts(db: &impl sea_orm::ConnectionTrait) -> Result<BTreeSet<i64>, DbErr> {
    let query = Query::select()
        .column(Alias::new("id"))
        .from(Alias::new(crate::ACCOUNTS_TABLE))
        .and_where(Expr::col(Alias::new("deleted_at")).is_null())
        .to_owned();
    let statement = db.get_database_backend().build(&query);
    let mut live = BTreeSet::new();
    for row in db.query_all_raw(statement).await? {
        live.insert(row.try_get_by_index::<i64>(0)?);
    }
    Ok(live)
}
