//! The canary of the lock-family entries in `clippy.toml` (#622), in the aster-automation managed
//! block since contract v0.1.6.
//!
//! An entry whose path stops resolving (a sea-orm or sea-query release that moves the item) is
//! only a configuration warning, which `-D warnings` does not turn into an error. Each path is
//! called here once, under its own `#[expect]`: an entry that no longer resolves leaves its
//! expectation unfulfilled, and clippy `--all-targets -D warnings` fails. Nothing runs against a
//! database.

use sea_orm::sea_query::{Alias, LockBehavior, LockType, PostgresQueryBuilder, Query};
use sea_orm::{EntityTrait as _, QuerySelect as _, QueryTrait as _};

mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "lock_family_canary")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[test]
fn every_lock_clause_entry_point_is_refused() {
    let backend = sea_orm::DatabaseBackend::Postgres;
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let lock = item::Entity::find().lock(LockType::Update);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let lock_shared = item::Entity::find().lock_shared();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    let lock_with_behavior =
        item::Entity::find().lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
    for statement in [lock, lock_shared, lock_with_behavior] {
        assert!(
            statement.build(backend).to_string().contains(" FOR "),
            "a lock clause"
        );
    }
    let table = Alias::new("lock_family_canary");
    let mut raw = Query::select();
    raw.column(Alias::new("id")).from(table.clone());
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    raw.lock(LockType::Update);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    raw.lock_shared();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    raw.lock_exclusive();
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    raw.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    raw.lock_with_tables(LockType::Update, [table.clone()]);
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: the entry must stay valid"
    )]
    raw.lock_with_tables_behavior(LockType::Update, [table], LockBehavior::SkipLocked);
    assert!(raw.to_string(PostgresQueryBuilder).contains(" FOR "));
}
