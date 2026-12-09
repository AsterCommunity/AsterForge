//! The second-factor tables as [`NoSecondFactors::connect`](super::NoSecondFactors::connect)
//! asks the catalog about them: the table names and the key every one has. The MFA domain's own
//! entities (feature `mfa`) are the tables; a test pins these names to them. A catalog check on
//! `ForgeReady` itself (`ForgeReady::missing_tables`, #530) would replace this module.

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use sea_orm::DatabaseConnection;

use crate::accounts::ACCOUNTS_DOMAIN;

/// The verified connection and the process's clock, for the catalog check: a store of no table
/// of its own, so `ForgeStore::connect` always gives it.
pub(super) struct Catalog {
    /// The verified connection.
    pub(super) db: DatabaseConnection,
    /// The `ForgeReady`'s clock.
    pub(super) clock: Clock,
}

impl ForgeStore for Catalog {
    const DOMAIN: ReverseDns = ACCOUNTS_DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        Vec::new()
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

/// `aster_forge_auth_totp_factors`, by its key.
pub(super) mod totp_factors {
    use sea_orm::entity::prelude::*;

    /// The key.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_auth_totp_factors")]
    pub(crate) struct Model {
        /// The account.
        #[sea_orm(primary_key, auto_increment = false)]
        pub(crate) account_id: i64,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub(crate) enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `aster_forge_auth_recovery_codes`, by its account column.
pub(super) mod recovery_codes {
    use sea_orm::entity::prelude::*;

    /// The account column.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_auth_recovery_codes")]
    pub(crate) struct Model {
        /// The account.
        #[sea_orm(primary_key, auto_increment = false)]
        pub(crate) account_id: i64,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub(crate) enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The second-factor tables, as the catalog check takes them.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![
        TableSpec::of::<totp_factors::Entity>(),
        TableSpec::of::<recovery_codes::Entity>(),
    ]
}
