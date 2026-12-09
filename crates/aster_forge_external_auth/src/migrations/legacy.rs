//! The products' legacy (pre-`aster_forge_`) external auth tables and their adoption (feature
//! `migrations`).
//!
//! `AsterDrive` and `AsterYggdrasil` created `external_auth_identities`,
//! `external_auth_login_flows` and `external_auth_email_verification_flows` in their own
//! migrations. A product adopts the Forge tables with ordinary product migrations appended to its
//! own list (they run after the Forge migrations, which `run_product_migrations` always runs
//! first):
//!
//! - [`identities()`]`.run(manager)` copies the identities into
//!   `aster_forge_external_auth_identities`, keeping their ids (`user_id` becomes `account_id`),
//!   and drops the legacy table. It refuses before changing anything when a legacy row would
//!   collide on a unique key with a different Forge row; the Forge keys compare byte for byte,
//!   which is as strict as or stricter than the legacy ones, so legacy rows never collide with
//!   each other.
//! - [`login_flows()`]`.discard(manager)` and [`pending_flows()`]`.discard(manager)` drop the
//!   short-lived flow tables without copying: sign-ins in progress at the upgrade start over
//!   (their secrets, binding and shape differ from the Forge tables).
//!
//! The legacy tables had foreign keys to the product's `users` and `external_auth_providers`. The
//! Forge identity table references the account table instead (`ON DELETE RESTRICT`), so the
//! product's account import (`aster_forge_auth::accounts::import`) runs **before**
//! [`identities()`]: an identity whose account is not in the account table is refused before
//! anything changes, listing the missing account ids
//! (`LegacyImportError::MissingParents`). Account rows are never deleted, so the key never blocks a deletion: the product
//! removes an account's identities in the deleting transaction, and a provider's when it deletes
//! the provider (`ExternalIdentityStore::delete_account_in`,
//! `ExternalIdentityStore::delete_for_provider_in`); the provider has no key. The adoption release needs a hard cutover:
//! old instances must be stopped before the new one migrates. See
//! `aster_forge_db_migration::legacy` for the import's guarantees.
//!
//! TODO(1.0): this module keeps the frozen legacy `external_auth_*` builders and their import for
//! products' shipped migrations, together with `aster_forge_db_migration::legacy`; remove when
//! every product has squashed its migration history into a baseline (#399).

use aster_forge_db_migration::legacy::{DerivedColumn, DerivedValue, LegacyImport, ParentKey};

use super::names::{identities, login_flows as login, pending_flows as pending};

/// The products' identity table.
pub const IDENTITIES_TABLE: &str = "external_auth_identities";
/// The products' login flow table.
pub const LOGIN_FLOWS_TABLE: &str = "external_auth_login_flows";
/// The products' pending flow table (email verification, password link).
pub const PENDING_FLOWS_TABLE: &str = "external_auth_email_verification_flows";
/// The legacy name of the account column.
const LEGACY_USER_ID: &str = "user_id";

/// `external_auth_identities` into `aster_forge_external_auth_identities`, ids kept (on
/// `PostgreSQL` the id sequence moves past them) and `user_id` copied into `account_id`, every
/// account present in the account table first. Call [`LegacyImport::run`] from a product
/// migration, after the account import.
#[must_use]
pub fn identities() -> LegacyImport {
    LegacyImport::new(
        IDENTITIES_TABLE,
        identities::TABLE,
        &[
            identities::ID,
            identities::PROVIDER_ID,
            identities::IDENTITY_NAMESPACE,
            identities::SUBJECT,
            identities::EMAIL_SNAPSHOT,
            identities::DISPLAY_NAME_SNAPSHOT,
            identities::CREATED_AT,
            identities::UPDATED_AT,
            identities::LAST_LOGIN_AT,
        ],
        &[identities::ID],
    )
    .derived_columns(&[DerivedColumn {
        column: identities::ACCOUNT_ID,
        value: DerivedValue::Column {
            from: LEGACY_USER_ID,
        },
    }])
    .unique_keys(&[
        &[identities::IDENTITY_NAMESPACE, identities::SUBJECT],
        &[identities::PROVIDER_ID, identities::SUBJECT],
        &[identities::ACCOUNT_ID, identities::PROVIDER_ID],
    ])
    .parents(&[ParentKey {
        column: identities::ACCOUNT_ID,
        table: aster_forge_auth::shared::ACCOUNTS_TABLE,
        parent_column: "id",
    }])
    .serial(identities::ID)
}

/// `external_auth_login_flows`, for [`LegacyImport::discard`] only: the rows are short-lived and
/// have no Forge mapping, so [`LegacyImport::run`] refuses the table's shape before changing
/// anything.
#[must_use]
pub fn login_flows() -> LegacyImport {
    LegacyImport::new(LOGIN_FLOWS_TABLE, login::TABLE, &[], &[])
}

/// `external_auth_email_verification_flows`, for [`LegacyImport::discard`] only, as
/// [`login_flows`].
#[must_use]
pub fn pending_flows() -> LegacyImport {
    LegacyImport::new(PENDING_FLOWS_TABLE, pending::TABLE, &[], &[])
}
