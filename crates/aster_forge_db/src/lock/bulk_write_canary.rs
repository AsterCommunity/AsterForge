//! The canary of the Forge-local `disallowed-methods` entries in `clippy.toml` (#543).
//!
//! Those entries carry `allow-invalid`, so one that stops resolving (a typo, or a sea-orm release
//! that moves the item) would be dropped without a word. Each path is called here once, under its
//! own `#[expect]`: an entry that no longer resolves leaves its expectation unfulfilled, and
//! clippy `--all-targets -D warnings` fails. Nothing runs against a database.

use sea_orm::{EntityTrait as _, QueryTrait as _};

mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "bulk_write_canary")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[test]
fn every_bulk_write_entry_point_is_refused() {
    let backend = sea_orm::DatabaseBackend::Sqlite;
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let delete_many = item::Entity::delete_many();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let update_many = item::Entity::update_many();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let delete = sea_orm::Delete::many(item::Entity);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let update = sea_orm::Update::many(item::Entity);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let query_delete = sea_orm::sea_query::Query::delete();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let query_update = sea_orm::sea_query::Query::update();
    for statement in [
        delete_many.build(backend).to_string(),
        delete.build(backend).to_string(),
    ] {
        assert!(statement.starts_with("DELETE FROM"), "{statement}");
    }
    for statement in [
        update_many.build(backend).to_string(),
        update.build(backend).to_string(),
    ] {
        assert!(statement.starts_with("UPDATE"), "{statement}");
    }
    drop((query_delete, query_update));
}
