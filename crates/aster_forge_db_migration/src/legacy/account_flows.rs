//! The products' own account-flow tables, before the account-flow kernels owned them: their
//! linked external identities are imported, their short-lived state is discarded.
//!
//! `AsterDrive` and `AsterYggdrasil` keep linked identities in `external_auth_identities` (an `id`
//! key, `user_id`, `provider_id` into `external_auth_providers`, and the identity's
//! `identity_namespace` and `subject`), sign-in flows in `external_auth_login_flows`, pending
//! email verifications in `external_auth_email_verification_flows`, and verification tokens in
//! `contact_verification_tokens`. Every identity row carries its namespace and subject, and its
//! provider's key is one join away, so the import needs no configuration.

use std::collections::BTreeSet;

use aster_forge_db::external_auth::{IdentityHash, identity};
use aster_forge_db::schema::external_auth_identities as names;
use chrono::{DateTime, Utc};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ActiveModelTrait as _, ConnectionTrait, DatabaseBackend, EntityTrait as _, Set,
    TransactionTrait as _,
};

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
const BATCH: i64 = 500;

/// Imports a product's linked external identities into `aster_forge_external_auth_identities`.
///
/// The Forge key is a hash of the namespace and subject computed here, in Rust (`SQLite` has no
/// SHA-256), so this importer reads the legacy rows in batches instead of copying them
/// server-side. Its contract is [`super::LegacyImport::run`]'s:
///
/// 1. Checks before changing anything: the Forge table exists, the legacy table has exactly the
///    expected columns, every row's provider exists (its key is the provider key the identity is
///    linked through), and no row's identity is already linked to another account.
/// 2. In one transaction: inserts every identity not imported yet, keeping its account,
///    provider, snapshots and timestamps, then checks that every legacy row is present with its
///    account; rolls back otherwise.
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
        if self.legacy_table.eq_ignore_ascii_case(names::TABLE) {
            return Err(LegacyImportError::SameTable {
                table: self.legacy_table.clone(),
            });
        }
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

        self.precheck(db, backend).await?;

        let transaction = db.begin().await?;
        let (inserted, already_present, total, missing) = self.copy(&transaction, backend).await?;
        if inserted + already_present != total {
            transaction.rollback().await?;
            return Err(LegacyImportError::CountMismatch {
                legacy_table: self.legacy_table.clone(),
                expected: total - already_present,
                inserted,
            });
        }
        if missing != 0 {
            transaction.rollback().await?;
            return Err(LegacyImportError::Incomplete {
                legacy_table: self.legacy_table.clone(),
                target: names::TABLE,
                missing,
            });
        }
        transaction.commit().await?;
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.legacy_table.as_str()))
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        Ok(LegacyImportOutcome::Imported {
            inserted,
            already_present,
        })
    }

    /// Refuses unmapped providers and identities linked to another account, batch by batch,
    /// before anything changes.
    async fn precheck<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        let mut unmapped = 0_u64;
        let mut conflicts = 0_u64;
        let mut after = i64::MIN;
        loop {
            let batch = self.read_batch(db, backend, after).await?;
            let Some(last) = batch.last() else { break };
            after = last.id;
            for row in &batch {
                if row.provider_key.is_none() {
                    unmapped += 1;
                }
                if owner(db, row)
                    .await?
                    .is_some_and(|account| account != row.account)
                {
                    conflicts += 1;
                }
            }
        }
        if unmapped > 0 {
            return Err(LegacyImportError::UnmappedProviders {
                legacy_table: self.legacy_table.clone(),
                rows: unmapped,
            });
        }
        if conflicts > 0 {
            return Err(LegacyImportError::Conflicts {
                legacy_table: self.legacy_table.clone(),
                target: names::TABLE,
                key: vec![
                    names::IDENTITY_NAMESPACE.to_owned(),
                    names::SUBJECT.to_owned(),
                ],
                rows: conflicts,
            });
        }
        Ok(())
    }

    /// Inserts the identities not imported yet and counts what is missing afterwards: inserted,
    /// already present, total and missing rows.
    async fn copy<C: ConnectionTrait>(
        &self,
        transaction: &C,
        backend: DatabaseBackend,
    ) -> Result<(u64, u64, u64, u64), DbErr> {
        let mut inserted = 0_u64;
        let mut already_present = 0_u64;
        let mut seen = BTreeSet::new();
        let mut after = i64::MIN;
        loop {
            let batch = self.read_batch(transaction, backend, after).await?;
            let Some(last) = batch.last() else { break };
            after = last.id;
            for row in batch {
                let hash = IdentityHash::of(&row.identity_namespace, &row.subject);
                seen.insert(hash.as_str().to_owned());
                if owner(transaction, &row).await?.is_some() {
                    already_present += 1;
                    continue;
                }
                identity::ActiveModel {
                    identity_hash: Set(hash.as_str().to_owned()),
                    account: Set(row.account),
                    provider_key: Set(row.provider_key.unwrap_or_default()),
                    identity_namespace: Set(row.identity_namespace),
                    subject: Set(row.subject),
                    email_snapshot: Set(row.email_snapshot),
                    display_name_snapshot: Set(row.display_name_snapshot),
                    created_at: Set(row.created_at),
                    updated_at: Set(row.updated_at),
                    last_login_at: Set(row.last_login_at),
                }
                .insert(transaction)
                .await?;
                inserted += 1;
            }
        }
        // Every legacy identity is now present, with its own account.
        let mut missing = 0_u64;
        let mut after = i64::MIN;
        loop {
            let batch = self.read_batch(transaction, backend, after).await?;
            let Some(last) = batch.last() else { break };
            after = last.id;
            for row in &batch {
                if owner(transaction, row).await?.as_deref() != Some(row.account.as_str()) {
                    missing += 1;
                }
            }
        }
        let total = <u64 as TryFrom<usize>>::try_from(seen.len()).unwrap_or(u64::MAX);
        Ok((inserted, already_present, total, missing))
    }

    async fn check_shape<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        let present: BTreeSet<String> =
            super::import::table_columns(db, backend, &self.legacy_table)
                .await?
                .into_iter()
                .map(|column| column.to_ascii_lowercase())
                .collect();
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

    /// The next legacy rows after `after` (by `id`), with their provider's key.
    async fn read_batch<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        after: i64,
    ) -> Result<Vec<LegacyIdentity>, DbErr> {
        let quote = |name: &str| super::import::quote(backend, name);
        let placeholder = |index: usize| match backend {
            DatabaseBackend::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        };
        let sql = format!(
            "SELECT i.{id}, i.{user_id}, p.{key}, i.{namespace}, i.{subject}, i.{email}, \
             i.{display_name}, i.{created_at}, i.{updated_at}, i.{last_login_at} \
             FROM {identities} i LEFT JOIN {providers} p ON p.{id} = i.{provider_id} \
             WHERE i.{id} > {after} ORDER BY i.{id} LIMIT {batch}",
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
            after = placeholder(1),
            batch = placeholder(2),
        );
        db.query_all_raw(crate::forge::statement(
            backend,
            &sql,
            vec![after.into(), BATCH.into()],
        ))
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

/// The account the row's identity is linked to in the Forge table, if any.
async fn owner<C: ConnectionTrait>(db: &C, row: &LegacyIdentity) -> Result<Option<String>, DbErr> {
    Ok(identity::Entity::find_by_id(
        IdentityHash::of(&row.identity_namespace, &row.subject).as_str(),
    )
    .one(db)
    .await?
    .map(|found| found.account))
}

/// Drops a product's legacy account-flow table of short-lived state without importing it:
/// sign-in flows, pending email verifications and verification tokens expire within minutes, and
/// the adoption release stops every old instance, so nothing in flight survives anyway.
#[derive(Clone, Debug)]
pub struct LegacyDiscard {
    legacy_table: String,
    target: &'static str,
}

impl LegacyDiscard {
    /// `contact_verification_tokens`, superseded by `aster_forge_verification_tokens`.
    #[cfg(feature = "verification")]
    #[must_use]
    pub fn contact_verification_tokens() -> Self {
        Self {
            legacy_table: "contact_verification_tokens".to_owned(),
            target: aster_forge_db::schema::verification_tokens::TABLE,
        }
    }

    /// `external_auth_login_flows`, superseded by `aster_forge_external_auth_login_flows`.
    #[must_use]
    pub fn external_auth_login_flows() -> Self {
        Self {
            legacy_table: "external_auth_login_flows".to_owned(),
            target: aster_forge_db::schema::external_auth_login_flows::TABLE,
        }
    }

    /// `external_auth_email_verification_flows`, superseded by
    /// `aster_forge_external_auth_pending_flows`.
    #[must_use]
    pub fn external_auth_pending_flows() -> Self {
        Self {
            legacy_table: "external_auth_email_verification_flows".to_owned(),
            target: aster_forge_db::schema::external_auth_pending_flows::TABLE,
        }
    }

    /// Drops `table` instead of the default legacy name.
    #[must_use]
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.legacy_table = table.into();
        self
    }

    /// Drops the legacy table. Idempotent.
    ///
    /// # Errors
    ///
    /// [`LegacyImportError::SameTable`] when the legacy name is the Forge table's;
    /// [`LegacyImportError::Database`] when the catalog query or the drop fails.
    pub async fn discard(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        if self.legacy_table.eq_ignore_ascii_case(self.target) {
            return Err(LegacyImportError::SameTable {
                table: self.legacy_table.clone(),
            });
        }
        if !manager.has_table(&self.legacy_table).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.legacy_table.as_str()))
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        Ok(LegacyImportOutcome::Discarded)
    }
}

#[cfg(test)]
mod tests;
