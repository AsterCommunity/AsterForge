//! The products' own account-flow tables, before the account-flow kernels owned them: their
//! linked external identities are imported, their short-lived state is discarded.
//!
//! `AsterDrive` and `AsterYggdrasil` keep linked identities in `external_auth_identities` (an `id`
//! key, `user_id`, `provider_id` into `external_auth_providers`, and the identity's
//! `identity_namespace` and `subject`), sign-in flows in `external_auth_login_flows`, pending
//! email verifications in `external_auth_email_verification_flows`, and verification tokens in
//! `contact_verification_tokens`. Every identity row carries its namespace and subject, and its
//! provider's key is one join away, so the import needs no configuration.

use std::collections::HashSet;

use aster_forge_db::external_auth::IdentityHash;
use aster_forge_db::schema::external_auth_identities as names;
use chrono::{DateTime, Utc};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, TransactionTrait as _};

use super::{LegacyImportError, LegacyImportOutcome};

/// The legacy identity columns, all required.
const IDENTITY_COLUMNS: &[&str] = &[
    "id",
    "user_id",
    "provider_id",
    "identity_namespace",
    "subject",
    "email_snapshot",
    "display_name_snapshot",
    "created_at",
    "updated_at",
    "last_login_at",
];
/// Legacy rows read per round trip.
const BATCH: u16 = 500;

/// Imports a product's linked external identities into `aster_forge_external_auth_identities`.
///
/// The Forge key is a hash of the namespace and subject computed here, in Rust (`SQLite` has no
/// SHA-256), so this importer reads the legacy rows in batches instead of copying them
/// server-side. Its contract is [`super::LegacyImport::run`]'s:
///
/// 1. Checks before changing anything: the Forge table exists, the legacy table has exactly the
///    expected columns, every row's provider exists (its key is the provider key the identity is
///    linked through), no two rows are one identity, and no row's identity is already linked to
///    another account or through another provider (an identity signs in only through the
///    provider it was linked with).
/// 2. In one transaction: repeats those checks, inserts every identity not imported yet, keeping
///    its account, provider, snapshots and timestamps, then checks that every legacy row is
///    present with its account and provider; rolls back otherwise.
/// 3. Drops the legacy identity table last. The providers table stays (it is the product's).
///
/// Idempotent like the other imports: a rerun after it finished finds no legacy table; a rerun
/// after an interruption between the copy and the drop finds every identity present and only
/// drops the table.
#[derive(Clone, Debug)]
pub struct LegacyIdentityImport {
    legacy_table: String,
    providers_table: String,
}

impl Default for LegacyIdentityImport {
    fn default() -> Self {
        Self {
            legacy_table: "external_auth_identities".to_owned(),
            providers_table: "external_auth_providers".to_owned(),
        }
    }
}

/// One legacy identity, as imported.
struct LegacyIdentity {
    id: i64,
    account: String,
    provider_key: Option<String>,
    identity_namespace: String,
    subject: String,
    email_snapshot: Option<String>,
    display_name_snapshot: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    last_login_at: Option<DateTime<Utc>>,
}

impl LegacyIdentityImport {
    /// The importer for the products' default table names.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the identities from `table` instead of `external_auth_identities`.
    #[must_use]
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.legacy_table = table.into();
        self
    }

    /// Resolves provider keys from `table` (columns `id`, `key`) instead of
    /// `external_auth_providers`.
    #[must_use]
    pub fn providers_table(mut self, table: impl Into<String>) -> Self {
        self.providers_table = table.into();
        self
    }

    /// Imports the identities, then drops the legacy table (see the type docs).
    ///
    /// # Errors
    ///
    /// The [`LegacyImportError`] checks, [`LegacyImportError::UnmappedProviders`] for rows whose
    /// provider does not exist, [`LegacyImportError::Database`] for a failed statement.
    #[expect(
        clippy::disallowed_methods,
        reason = "a migration reports DbErr; the import verifies its rows inside the transaction, \
                  and an unknown commit outcome is safe: a rerun finds the copied rows present"
    )]
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        super::import::refuse_forge_table(&self.legacy_table)?;
        if !manager.has_table(&self.legacy_table).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        if !manager.has_table(names::TABLE).await? {
            return Err(LegacyImportError::TargetMissing {
                target: names::TABLE,
            });
        }
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        self.check_shape(db, backend).await?;
        // Checked before anything changes, then again inside the copy's transaction.
        self.classify(db, backend).await?.refusal(self)?;

        let transaction = db.begin().await?;
        let copied = match self.copy(&transaction, backend).await {
            Ok(copied) => copied,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        };
        transaction.commit().await?;
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.legacy_table.as_str()))
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        Ok(copied)
    }

    /// Reads every legacy row and classifies it against the Forge table.
    async fn classify<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Census, DbErr> {
        let mut census = Census::default();
        let mut scan = Scan::new(self, backend);
        while let Some(batch) = scan.next(db).await? {
            for row in &batch {
                census.count(row, &presence(db, row).await?);
            }
        }
        Ok(census)
    }

    /// In the transaction: refuses what [`Census::refusal`] refuses (the rows may have changed
    /// since the check), inserts the absent identities, then checks that every legacy row is
    /// present as imported.
    async fn copy<C: ConnectionTrait>(
        &self,
        transaction: &C,
        backend: DatabaseBackend,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        self.classify(transaction, backend).await?.refusal(self)?;
        let mut inserted = 0_u64;
        let mut already_present = 0_u64;
        let mut scan = Scan::new(self, backend);
        while let Some(batch) = scan.next(transaction).await? {
            for row in batch {
                match presence(transaction, &row).await? {
                    Presence::Imported => already_present += 1,
                    Presence::Absent(provider_key) => {
                        insert(transaction, row, provider_key).await?;
                        inserted += 1;
                    }
                    // Refused above, in this transaction.
                    Presence::Unmapped | Presence::Conflict => {
                        return Err(LegacyImportError::Incomplete {
                            legacy_table: self.legacy_table.clone(),
                            target: names::TABLE,
                            missing: 1,
                        });
                    }
                }
            }
        }
        let mut missing = 0_u64;
        let mut scan = Scan::new(self, backend);
        while let Some(batch) = scan.next(transaction).await? {
            for row in &batch {
                if presence(transaction, row).await? != Presence::Imported {
                    missing += 1;
                }
            }
        }
        if missing != 0 {
            return Err(LegacyImportError::Incomplete {
                legacy_table: self.legacy_table.clone(),
                target: names::TABLE,
                missing,
            });
        }
        Ok(LegacyImportOutcome::Imported {
            inserted,
            already_present,
        })
    }

    async fn check_shape<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        let present = super::import::table_columns(db, backend, &self.legacy_table).await?;
        let missing: Vec<String> = IDENTITY_COLUMNS
            .iter()
            .filter(|column| !present.contains(**column))
            .map(|column| (*column).to_owned())
            .collect();
        let unexpected: Vec<String> = present
            .iter()
            .filter(|column| !IDENTITY_COLUMNS.contains(&column.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() || !unexpected.is_empty() {
            return Err(LegacyImportError::ShapeMismatch {
                legacy_table: self.legacy_table.clone(),
                missing,
                unexpected,
            });
        }
        Ok(())
    }

    /// The legacy rows from `cursor` on (by `id`), with their provider's key.
    async fn read_batch<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        cursor: Cursor,
    ) -> Result<Vec<LegacyIdentity>, DbErr> {
        let quote = |name: &str| super::import::quote(backend, name);
        let placeholder = |index: usize| match backend {
            DatabaseBackend::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        };
        // The first batch has no lower bound, so every key (`i64::MIN` included) is read.
        let (from, values) = match cursor {
            Cursor::Start => (String::new(), vec![i64::from(BATCH).into()]),
            Cursor::After(after) => (
                format!("WHERE i.{} > {} ", quote("id"), placeholder(1)),
                vec![after.into(), i64::from(BATCH).into()],
            ),
        };
        let sql = format!(
            "SELECT i.{id}, i.{user_id}, p.{key}, i.{namespace}, i.{subject}, i.{email}, \
             i.{display_name}, i.{created_at}, i.{updated_at}, i.{last_login_at} \
             FROM {identities} i LEFT JOIN {providers} p ON p.{id} = i.{provider_id} \
             {from}ORDER BY i.{id} LIMIT {batch}",
            id = quote("id"),
            user_id = quote("user_id"),
            key = quote("key"),
            namespace = quote("identity_namespace"),
            subject = quote("subject"),
            email = quote("email_snapshot"),
            display_name = quote("display_name_snapshot"),
            created_at = quote("created_at"),
            updated_at = quote("updated_at"),
            last_login_at = quote("last_login_at"),
            provider_id = quote("provider_id"),
            identities = quote(&self.legacy_table),
            providers = quote(&self.providers_table),
            batch = placeholder(values.len()),
        );
        db.query_all_raw(crate::forge::statement(backend, &sql, values))
            .await?
            .iter()
            .map(|row| {
                Ok(LegacyIdentity {
                    id: row.try_get_by_index(0)?,
                    account: row.try_get_by_index::<i64>(1)?.to_string(),
                    provider_key: row.try_get_by_index(2)?,
                    identity_namespace: row.try_get_by_index(3)?,
                    subject: row.try_get_by_index(4)?,
                    email_snapshot: row.try_get_by_index(5)?,
                    display_name_snapshot: row.try_get_by_index(6)?,
                    created_at: row.try_get_by_index(7)?,
                    updated_at: row.try_get_by_index(8)?,
                    last_login_at: row.try_get_by_index(9)?,
                })
            })
            .collect()
    }
}

/// Where a scan of the legacy table continues.
#[derive(Clone, Copy)]
enum Cursor {
    /// At the first row.
    Start,
    /// After the row with this `id`.
    After(i64),
}

/// A scan of the legacy table in `id` order, batch by batch.
struct Scan<'a> {
    import: &'a LegacyIdentityImport,
    backend: DatabaseBackend,
    /// `None` once a batch came back short.
    cursor: Option<Cursor>,
}

impl<'a> Scan<'a> {
    const fn new(import: &'a LegacyIdentityImport, backend: DatabaseBackend) -> Self {
        Self {
            import,
            backend,
            cursor: Some(Cursor::Start),
        }
    }

    /// The next batch, or `None` after the last row.
    async fn next<C: ConnectionTrait>(
        &mut self,
        db: &C,
    ) -> Result<Option<Vec<LegacyIdentity>>, DbErr> {
        let Some(cursor) = self.cursor else {
            return Ok(None);
        };
        let batch = self.import.read_batch(db, self.backend, cursor).await?;
        self.cursor = match batch.last() {
            Some(last) if batch.len() == usize::from(BATCH) => Some(Cursor::After(last.id)),
            _ => None,
        };
        Ok((!batch.is_empty()).then_some(batch))
    }
}

/// A legacy row's identity in the Forge table.
#[derive(Debug, PartialEq, Eq)]
enum Presence {
    /// Not there; it is imported with this provider key.
    Absent(String),
    /// There, linked to the same account through the same provider.
    Imported,
    /// The row's provider does not exist.
    Unmapped,
    /// There, linked to another account or through another provider.
    Conflict,
}

/// Where the legacy row's identity stands in the Forge table. An identity signs in only through
/// the provider it was linked with, so one linked through another provider is a conflict, not
/// the same link.
async fn presence<C: ConnectionTrait>(db: &C, row: &LegacyIdentity) -> Result<Presence, DbErr> {
    let Some(provider_key) = &row.provider_key else {
        return Ok(Presence::Unmapped);
    };
    let select = Query::select()
        .columns([Alias::new(names::ACCOUNT), Alias::new(names::PROVIDER_KEY)])
        .from(Alias::new(names::TABLE))
        .and_where(
            Expr::col(Alias::new(names::IDENTITY_HASH)).eq(IdentityHash::of(
                &row.identity_namespace,
                &row.subject,
            )
            .as_str()),
        )
        .to_owned();
    let existing = db
        .query_one_raw(db.get_database_backend().build(&select))
        .await?
        .map(|found| {
            Ok::<_, DbErr>((
                found.try_get_by_index::<String>(0)?,
                found.try_get_by_index::<String>(1)?,
            ))
        })
        .transpose()?;
    Ok(match existing {
        None => Presence::Absent(provider_key.clone()),
        Some((account, provider)) if account == row.account && provider == *provider_key => {
            Presence::Imported
        }
        Some(_) => Presence::Conflict,
    })
}

/// The legacy rows counted by what keeps them from being imported.
#[derive(Default)]
struct Census {
    /// Identity keys seen so far.
    seen: HashSet<IdentityHash>,
    /// Rows whose provider does not exist.
    unmapped: u64,
    /// Rows whose identity is linked to another account or through another provider.
    conflicts: u64,
    /// Rows repeating an identity an earlier row has (the Forge table holds each once).
    duplicates: u64,
}

impl Census {
    fn count(&mut self, row: &LegacyIdentity, presence: &Presence) {
        if !self
            .seen
            .insert(IdentityHash::of(&row.identity_namespace, &row.subject))
        {
            self.duplicates += 1;
        }
        match presence {
            Presence::Unmapped => self.unmapped += 1,
            Presence::Conflict => self.conflicts += 1,
            Presence::Absent(_) | Presence::Imported => {}
        }
    }

    /// The first reason the rows cannot be imported as they are, if any.
    fn refusal(&self, import: &LegacyIdentityImport) -> Result<(), LegacyImportError> {
        let key = || {
            vec![
                names::IDENTITY_NAMESPACE.to_owned(),
                names::SUBJECT.to_owned(),
            ]
        };
        if self.unmapped > 0 {
            return Err(LegacyImportError::UnmappedProviders {
                legacy_table: import.legacy_table.clone(),
                rows: self.unmapped,
            });
        }
        if self.duplicates > 0 {
            return Err(LegacyImportError::DuplicateKeys {
                legacy_table: import.legacy_table.clone(),
                key: key(),
                rows: self.duplicates,
            });
        }
        if self.conflicts > 0 {
            return Err(LegacyImportError::Conflicts {
                legacy_table: import.legacy_table.clone(),
                target: names::TABLE,
                key: key(),
                rows: self.conflicts,
            });
        }
        Ok(())
    }
}

/// Inserts the legacy row's identity, linked through `provider_key`.
async fn insert<C: ConnectionTrait>(
    db: &C,
    row: LegacyIdentity,
    provider_key: String,
) -> Result<(), DbErr> {
    let insert = Query::insert()
        .into_table(Alias::new(names::TABLE))
        .columns(
            [
                names::IDENTITY_HASH,
                names::ACCOUNT,
                names::PROVIDER_KEY,
                names::IDENTITY_NAMESPACE,
                names::SUBJECT,
                names::EMAIL_SNAPSHOT,
                names::DISPLAY_NAME_SNAPSHOT,
                names::CREATED_AT,
                names::UPDATED_AT,
                names::LAST_LOGIN_AT,
            ]
            .map(Alias::new),
        )
        .values_panic([
            IdentityHash::of(&row.identity_namespace, &row.subject)
                .as_str()
                .into(),
            row.account.into(),
            provider_key.into(),
            row.identity_namespace.into(),
            row.subject.into(),
            row.email_snapshot.into(),
            row.display_name_snapshot.into(),
            micros(row.created_at).into(),
            micros(row.updated_at).into(),
            row.last_login_at.map(micros).into(),
        ])
        .to_owned();
    db.execute_raw(db.get_database_backend().build(&insert))
        .await
        .map(drop)
}

/// A time at the stored precision (microseconds), as the store writes it.
fn micros(time: DateTime<Utc>) -> DateTime<Utc> {
    use chrono::SubsecRound as _;
    time.trunc_subsecs(6)
}

#[cfg(test)]
mod tests;
