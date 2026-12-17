//! Importing a product's own TOTP secrets into Forge's factor table, once, in its adoption
//! migration (features `mfa` and `migrations`): [`TotpImport`], its report and its refusals.

use std::collections::BTreeSet;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::PreflightConnection;
use aster_forge_utils::time::storable;
use chrono::{DateTime, Utc};
use sea_orm_migration::prelude::SchemaManager;
use zeroize::Zeroizing;

use super::migrations::names::TOTP_TABLE;
use super::store::adopt::{accounts_with_totp, adopt};
use super::totp::TotpSecret;
use super::{MfaSecretKeys, TOTP_SKEW_STEPS, TOTP_STEP_SECONDS, TotpStep};
use crate::AccountId;
use crate::accounts::import::AccountImport;

mod error;
mod report;

pub use error::TotpImportError;
pub use report::{TotpImportCheck, TotpImportProblem, TotpImportReport, TotpRefusal, TotpRefusals};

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
    /// migration was not recorded yet), and nothing was done. It compares accounts, not secrets:
    /// the write is one transaction, so either every record was written or none was.
    AlreadyImported,
}

/// A product's active TOTP factors, decrypted by the product, written into
/// `aster_forge_auth_totp_factors` and sealed with Forge's keys, in one transaction.
///
/// Every record is judged before anything changes, and a refusal lists each refused account with
/// its problem and what to do ([`TotpImportProblem`]); it never carries a secret. The product's
/// upgrade preflight runs [`Self::check`] first, so a refused upgrade changes nothing. The import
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
    /// first problem (a record with several shows the first in [`TotpImportProblem`]'s order).
    ///
    /// It needs no Forge table, so it runs before a product's first adoption. `users` is the
    /// product's account import: while its legacy table was not moved, an account exists when that
    /// table has its id; afterwards the account table answers. Without a factor table no account
    /// has a Forge factor.
    ///
    /// A product runs it twice. Its command line runs it before an upgrade, on
    /// `PreflightConnection::new(&SchemaManager::new(&db))`, and prints the answer. Its upgrade
    /// preflight (`MigrationLockOptions::with_preflight`) runs it while the migration that calls
    /// [`Self::run`] is pending, and pushes the refusals:
    ///
    /// ```ignore
    /// if pending.contains(IMPORT_TOTP) && !pending.contains(ADD_MFA) {
    ///     let records = drive_totp_factors(&db, &drive_key).await?;
    ///     match totp_import.check(&db, &drive_users(), &records).await? {
    ///         TotpImportCheck::Refused(refused) => refusal.push(refused),
    ///         TotpImportCheck::AlreadyImported | TotpImportCheck::Importable => {}
    ///     }
    /// }
    /// ```
    ///
    /// It does not replace [`Self::run`]'s own judgement: the clock moves and rows may change
    /// between the two, so `run` judges every record again. The records hold decrypted secrets:
    /// decrypt them in the process that runs the check, and never log or store the records.
    ///
    /// # Errors
    ///
    /// [`TotpImportError::LegacyUsers`] when `users` does not fit the database or its table cannot
    /// be read, [`TotpImportError::Clock`] and [`TotpImportError::Database`]. Refused records are
    /// an answer, not an error.
    pub async fn check(
        &self,
        db: &PreflightConnection<'_>,
        users: &AccountImport,
        records: &[ImportedTotp],
    ) -> Result<TotpImportCheck, TotpImportError> {
        let legacy = users
            .legacy_ids(db)
            .await
            .map_err(TotpImportError::LegacyUsers)?;
        let accounts = match legacy {
            Some(ids) => ids,
            None if db.has_table(crate::ACCOUNTS_TABLE).await? => live(db, records).await?,
            None => BTreeSet::new(),
        };
        let with_totp = if db.has_table(TOTP_TABLE).await? {
            accounts_with_totp(db).await?
        } else {
            BTreeSet::new()
        };
        let judged = self.judge(&accounts, &with_totp, records)?;
        Ok(if judged.already_imported {
            TotpImportCheck::AlreadyImported
        } else if judged.report.is_importable() {
            TotpImportCheck::Importable
        } else {
            TotpImportCheck::Refused(TotpRefusals::new(judged.report))
        })
    }

    /// Imports `records`, as the type describes: judges every record first, then writes all of
    /// them in one transaction.
    ///
    /// # Errors
    ///
    /// [`TotpImportError::TargetMissing`] without the account or factor table,
    /// [`TotpImportError::Clock`] and [`TotpImportError::Database`];
    /// [`TotpImportError::Refused`] with the report when any record is refused (nothing changed), and [`TotpImportError::Store`] when a write fails (the
    /// transaction rolls back).
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
        records: Vec<ImportedTotp>,
    ) -> Result<TotpImportOutcome, TotpImportError> {
        for table in [crate::ACCOUNTS_TABLE, TOTP_TABLE] {
            if !manager.has_table(table).await? {
                return Err(TotpImportError::TargetMissing { table });
            }
        }
        let source = &PreflightConnection::new(manager);
        let accounts = live(source, &records).await?;
        let with_totp = accounts_with_totp(source).await?;
        let judged = self.judge(&accounts, &with_totp, &records)?;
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

    /// Judges every record against the `accounts` that exist, those `with_totp` in Forge's factor
    /// table, and the clock.
    fn judge(
        &self,
        accounts: &BTreeSet<i64>,
        with_totp: &BTreeSet<i64>,
        records: &[ImportedTotp],
    ) -> Result<Judged, TotpImportError> {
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
        let latest = now
            .timestamp()
            .div_euclid(TOTP_STEP_SECONDS)
            .saturating_add(TOTP_SKEW_STEPS);
        let mut seen = BTreeSet::new();
        let mut refused = Vec::new();
        let mut ready = Vec::with_capacity(records.len());
        for record in records {
            let account = record.account;
            match judge_one(record, accounts, with_totp, &mut seen, latest) {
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

/// The live accounts the records name.
async fn live(
    db: &PreflightConnection<'_>,
    records: &[ImportedTotp],
) -> Result<BTreeSet<i64>, TotpImportError> {
    let named: Vec<AccountId> = records.iter().map(ImportedTotp::account).collect();
    Ok(crate::accounts::live_ids(db, &named).await?)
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
