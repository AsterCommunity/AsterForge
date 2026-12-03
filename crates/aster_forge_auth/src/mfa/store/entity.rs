//! The `SeaORM` entities of the MFA tables: current state, crate-private. Products use
//! [`super::MfaStore`]; the migration entries carry the frozen DDL.

/// `aster_forge_auth_totp_factors`: one row per account with a TOTP factor or an enrolment.
pub(crate) mod totp_factor {
    use sea_orm::entity::prelude::*;

    /// One account's TOTP factor.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_auth_totp_factors")]
    pub(crate) struct Model {
        /// The product's account id.
        #[sea_orm(primary_key, auto_increment = false)]
        pub(crate) account_id: i64,
        /// The active secret, sealed; `None` until an enrolment is confirmed.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub(crate) secret_envelope: Option<String>,
        /// When the active secret was confirmed.
        pub(crate) enabled_at: Option<DateTimeUtc>,
        /// The latest step accepted for the active secret: the replay marker.
        pub(crate) last_used_step: Option<i64>,
        /// A secret being enrolled, sealed; replaces the active one when confirmed.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub(crate) pending_envelope: Option<String>,
        /// When the pending secret stops being confirmable.
        pub(crate) pending_expires_at: Option<DateTimeUtc>,
        /// Last change.
        pub(crate) updated_at: DateTimeUtc,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub(crate) enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `aster_forge_auth_recovery_codes`: the hashes of an account's recovery codes.
pub(crate) mod recovery_code {
    use sea_orm::entity::prelude::*;

    /// One recovery code of one account.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_auth_recovery_codes")]
    pub(crate) struct Model {
        /// Row id.
        #[sea_orm(primary_key)]
        pub(crate) id: i64,
        /// The product's account id.
        pub(crate) account_id: i64,
        /// The code's hash (lowercase hex SHA-256).
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub(crate) code_hash: String,
        /// When the code was used; `None` while it is unused.
        pub(crate) used_at: Option<DateTimeUtc>,
        /// When the code was generated.
        pub(crate) created_at: DateTimeUtc,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub(crate) enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
