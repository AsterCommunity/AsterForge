//! Dropping the products' account-flow tables of short-lived state, each available with the
//! feature that owns its replacement table.

use sea_orm_migration::prelude::*;

use super::{LegacyImportError, LegacyImportOutcome};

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
    #[cfg(feature = "external-auth-flows")]
    #[must_use]
    pub fn external_auth_login_flows() -> Self {
        Self {
            legacy_table: "external_auth_login_flows".to_owned(),
            target: aster_forge_db::schema::external_auth_login_flows::TABLE,
        }
    }

    /// `external_auth_email_verification_flows`, superseded by
    /// `aster_forge_external_auth_pending_flows`.
    #[cfg(feature = "external-auth-flows")]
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
