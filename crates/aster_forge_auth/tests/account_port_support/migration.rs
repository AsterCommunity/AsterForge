//! The fixture product's migrations: its account table, created through
//! `run_product_migrations` after Forge's (here empty) sets, as a product's would be.

use aster_forge_db_migration::ddl;
use sea_orm_migration::prelude::*;

/// The fixture product's migrator.
pub struct FixtureProduct;

impl MigratorTrait for FixtureProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateAccounts)]
    }
}

struct CreateAccounts;

impl MigrationName for CreateAccounts {
    fn name(&self) -> &'static str {
        "m20261203_000001_fixture_accounts"
    }
}

const TABLE: &str = "fixture_accounts";

#[async_trait::async_trait]
impl MigrationTrait for CreateAccounts {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(TABLE))
                    .col(
                        ColumnDef::new(Alias::new("id"))
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    // Every compared column is byte-exact on MySQL too: canonical values never
                    // collide under a case- or accent-insensitive collation.
                    .col(ddl::binary_key(backend, "public_id", 36).not_null())
                    .col(ddl::binary_key(backend, "username", 64).not_null())
                    .col(ddl::binary_key(backend, "email", 254).not_null())
                    .col(ddl::binary_key(backend, "pending_email", 254).null())
                    .col(ddl::timestamp(backend, "email_verified_at").null())
                    .col(
                        ColumnDef::new(Alias::new("password_hash"))
                            .string_len(255)
                            .null(),
                    )
                    .col(
                        ColumnDef::new(Alias::new("status"))
                            .string_len(16)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Alias::new("must_change_password"))
                            .boolean()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Alias::new("session_version"))
                            .big_integer()
                            .not_null(),
                    )
                    .col(ddl::timestamp(backend, "created_at").not_null())
                    .col(ddl::timestamp(backend, "updated_at").not_null())
                    .to_owned(),
            )
            .await?;
        for column in ["public_id", "username", "email"] {
            manager
                .create_index(
                    Index::create()
                        .name(format!("idx_{TABLE}_{column}"))
                        .table(Alias::new(TABLE))
                        .col(Alias::new(column))
                        .unique()
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
