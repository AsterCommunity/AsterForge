//! `KeyOrdered` on `SQLite`: which rows it writes, in which order, with how many statements.
//! Lock waits and `SKIP LOCKED` on `PostgreSQL` and `MySQL` are in `tests/key_ordered.rs`.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::sync::Arc;

use sea_orm::sea_query::{Expr, ExprTrait as _};
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait as _, DatabaseBackend, DatabaseConnection,
    EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _, Statement,
};

use super::KeyOrdered;
use crate::DbError;
use crate::ExecuteSql as _;
use crate::metrics::DbQueryKind;
use crate::testing::statement_log::{LoggedStatement, StatementLog};
use crate::transaction::with_transaction;

mod pair {
    use sea_orm::entity::prelude::*;

    /// A table with a two-column primary key.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "key_ordered_pairs")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub owner: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub slot: i64,
        pub value: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod tag {
    use sea_orm::entity::prelude::*;

    /// Tags of an owner: joined to the pairs, they repeat each pair once per tag.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "key_ordered_tags")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub owner: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::pair::Entity",
            from = "Column::Owner",
            to = "super::pair::Column::Owner"
        )]
        Pair,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

use pair::{Column, Entity};

/// Six rows over two owners, and a trigger that records each row a statement writes, in order.
const PAIRS: &str = "CREATE TABLE key_ordered_pairs (
         owner TEXT NOT NULL, slot INTEGER NOT NULL, value INTEGER NOT NULL,
         PRIMARY KEY (owner, slot));
     CREATE TABLE key_ordered_log (seq INTEGER PRIMARY KEY AUTOINCREMENT, op TEXT NOT NULL,
         owner TEXT NOT NULL, slot INTEGER NOT NULL);
     CREATE TRIGGER key_ordered_deleted AFTER DELETE ON key_ordered_pairs BEGIN
         INSERT INTO key_ordered_log (op, owner, slot) VALUES ('delete', old.owner, old.slot);
     END;
     CREATE TRIGGER key_ordered_updated AFTER UPDATE ON key_ordered_pairs BEGIN
         INSERT INTO key_ordered_log (op, owner, slot) VALUES ('update', old.owner, old.slot);
     END;
     CREATE TABLE key_ordered_tags (id INTEGER PRIMARY KEY, owner TEXT NOT NULL);
     INSERT INTO key_ordered_tags (id, owner) VALUES (1, 'a'), (2, 'a'), (3, 'b');
     INSERT INTO key_ordered_pairs (owner, slot, value) VALUES
         ('b', 2, 0), ('a', 3, 1), ('b', 1, 1), ('a', 1, 0), ('a', 2, 0), ('c', 1, 0);";

async fn fixture() -> (DatabaseConnection, Arc<StatementLog>) {
    let log = Arc::new(StatementLog::default());
    let db = (crate::connection::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .expect("sqlite memory database should connect")
    .writer()
    .clone();
    db.execute_sql(PAIRS).await.expect("fixture");
    log.clear();
    (db, log)
}

/// What the triggers recorded, in order.
async fn written(db: &DatabaseConnection) -> Vec<(String, String, i64)> {
    let statement = Statement::from_string(
        DatabaseBackend::Sqlite,
        "SELECT op, owner, slot FROM key_ordered_log ORDER BY seq",
    );
    db.query_all_raw(statement)
        .await
        .expect("log")
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index(0).expect("op"),
                row.try_get_by_index(1).expect("owner"),
                row.try_get_by_index(2).expect("slot"),
            )
        })
        .collect()
}

fn rows(written: &[(String, String, i64)]) -> Vec<(&str, &str, i64)> {
    written
        .iter()
        .map(|(op, owner, slot)| (op.as_str(), owner.as_str(), *slot))
        .collect()
}

async fn remaining(db: &DatabaseConnection) -> Vec<(String, i64, i64)> {
    Entity::find()
        .order_by_asc(Column::Owner)
        .order_by_asc(Column::Slot)
        .all(db)
        .await
        .expect("rows")
        .into_iter()
        .map(|row| (row.owner, row.slot, row.value))
        .collect()
}

/// The select's order and limit choose the rows; they are written in key order (owner, then
/// slot), one statement each after one read of the keys.
#[tokio::test]
async fn it_writes_the_selected_rows_in_key_order_one_statement_each() {
    let (db, log) = fixture().await;
    let deleted = with_transaction(&db, async |txn| {
        KeyOrdered::rows(
            Entity::find()
                .filter(Column::Owner.ne("c"))
                .order_by_desc(Column::Owner)
                .order_by_desc(Column::Slot)
                .limit(4),
        )
        .delete(txn)
        .await
        .map_err(DbError::from)
    })
    .await
    .expect("delete");
    assert_eq!(deleted, 4);
    let statements = log.take();
    assert_eq!(
        rows(&written(&db).await),
        [
            ("delete", "a", 2),
            ("delete", "a", 3),
            ("delete", "b", 1),
            ("delete", "b", 2),
        ],
        "the four the select chose (b2, b1, a3, a2), in key order"
    );
    assert_eq!(
        statements
            .iter()
            .filter(|statement| !matches!(
                statement,
                LoggedStatement::Succeeded(DbQueryKind::Transaction)
            ))
            .copied()
            .collect::<Vec<_>>(),
        [
            LoggedStatement::Succeeded(DbQueryKind::Select),
            LoggedStatement::Succeeded(DbQueryKind::Delete),
            LoggedStatement::Succeeded(DbQueryKind::Delete),
            LoggedStatement::Succeeded(DbQueryKind::Delete),
            LoggedStatement::Succeeded(DbQueryKind::Delete),
        ],
        "one read of the keys, then one statement per key"
    );
    assert_eq!(
        remaining(&db).await,
        [("a".to_owned(), 1, 0), ("c".to_owned(), 1, 0)]
    );
}

/// Every recheck is checked by each row's write: a row the select chose that fails one is left,
/// and only written rows count. Without a recheck, every row the select chose is written.
#[tokio::test]
async fn every_recheck_decides_and_only_written_rows_count() {
    let (db, _log) = fixture().await;
    let updated = with_transaction(&db, async |txn| {
        KeyOrdered::rows(Entity::find().filter(Column::Owner.eq("a")))
            .recheck(Condition::all().add(Column::Value.eq(0)))
            .recheck(Condition::all().add(Column::Slot.ne(2)))
            .update(txn, |update| {
                update.col_expr(Column::Value, Expr::col(Column::Value).add(10))
            })
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("update");
    assert_eq!(
        updated, 1,
        "a1 alone: a2 fails the second recheck, a3 the first"
    );
    assert_eq!(rows(&written(&db).await), [("update", "a", 1)]);

    let deleted = with_transaction(&db, async |txn| {
        KeyOrdered::rows(Entity::find().filter(Column::Value.eq(1)))
            .delete(txn)
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("delete");
    assert_eq!(deleted, 2);
    assert_eq!(
        remaining(&db).await,
        [
            ("a".to_owned(), 1, 10),
            ("a".to_owned(), 2, 0),
            ("b".to_owned(), 2, 0),
            ("c".to_owned(), 1, 0),
        ]
    );
}

/// `skip_locked` on `SQLite` runs no lock statement: the writer lock excludes every other writer,
/// so nothing is held by another transaction.
#[tokio::test]
async fn skip_locked_on_sqlite_runs_no_lock_statement() {
    let (db, log) = fixture().await;
    let deleted = with_transaction(&db, async |txn| {
        KeyOrdered::rows(Entity::find().filter(Column::Owner.eq("b")))
            .skip_locked()
            .delete(txn)
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("delete");
    assert_eq!(deleted, 2);
    assert_eq!(
        log.take()
            .into_iter()
            .filter(|statement| *statement == LoggedStatement::Succeeded(DbQueryKind::Select))
            .count(),
        1,
        "the read of the keys only"
    );
}

/// No row selected: the read of the keys, nothing else, and nothing written.
#[tokio::test]
async fn nothing_selected_writes_nothing() {
    let (db, log) = fixture().await;
    let deleted = with_transaction(&db, async |txn| {
        KeyOrdered::rows(Entity::find().filter(Column::Owner.eq("z")))
            .delete(txn)
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("delete");
    assert_eq!(deleted, 0);
    assert!(
        !log.take()
            .contains(&LoggedStatement::Succeeded(DbQueryKind::Delete)),
        "no delete ran"
    );
    assert_eq!(remaining(&db).await.len(), 6);
}

/// An update that sets nothing runs no `UPDATE` and counts no row, as sea-orm's
/// `Updater::is_noop` skips it; the rows stay as they were.
#[tokio::test]
async fn an_update_that_sets_nothing_runs_no_statement() {
    let (db, log) = fixture().await;
    let before = remaining(&db).await;
    let updated = with_transaction(&db, async |txn| {
        KeyOrdered::rows(Entity::find().filter(Column::Owner.eq("a")))
            .update(txn, |update| update)
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("update");
    assert_eq!(updated, 0);
    assert!(
        !log.take()
            .contains(&LoggedStatement::Succeeded(DbQueryKind::Update)),
        "no update ran"
    );
    assert_eq!(remaining(&db).await, before);
}

/// A select that names a row more than once (a join) writes it once: each of owner `a`'s rows
/// comes back twice through its two tags, and is incremented once, by one statement.
#[tokio::test]
async fn a_key_selected_twice_is_written_once() {
    use sea_orm::{JoinType, RelationTrait as _};

    let (db, log) = fixture().await;
    let updated = with_transaction(&db, async |txn| {
        KeyOrdered::rows(
            Entity::find()
                .join(JoinType::InnerJoin, tag::Relation::Pair.def().rev())
                .filter(Column::Owner.eq("a")),
        )
        .update(txn, |update| {
            update.col_expr(Column::Value, Expr::col(Column::Value).add(1))
        })
        .await
        .map_err(DbError::from)
    })
    .await
    .expect("update");
    assert_eq!(updated, 3);
    assert_eq!(
        log.take()
            .into_iter()
            .filter(|statement| *statement == LoggedStatement::Succeeded(DbQueryKind::Update))
            .count(),
        3,
        "one statement per row, not per selected repeat"
    );
    assert_eq!(
        rows(&written(&db).await),
        [("update", "a", 1), ("update", "a", 2), ("update", "a", 3)]
    );
    assert_eq!(
        remaining(&db).await[..3],
        [
            ("a".to_owned(), 1, 1),
            ("a".to_owned(), 2, 1),
            ("a".to_owned(), 3, 2),
        ],
        "each row incremented once"
    );
}

/// `KeyOrdered::update` and `delete` are `Send` futures when the caller's `set` closure is, so a
/// product can write through them inside `tokio::spawn` (#688), which does not compile otherwise.
#[tokio::test]
async fn key_ordered_writes_run_inside_a_spawned_task() {
    let (db, _log) = fixture().await;
    let written = tokio::spawn(async move {
        with_transaction(&db, async |txn| {
            let updated = KeyOrdered::rows(Entity::find().filter(Column::Owner.eq("a")))
                .update(txn, |update| update.col_expr(Column::Value, Expr::value(7)))
                .await
                .map_err(DbError::from)?;
            let deleted = KeyOrdered::rows(Entity::find().filter(Column::Owner.eq("b")))
                .delete(txn)
                .await
                .map_err(DbError::from)?;
            Ok::<_, DbError>((updated, deleted))
        })
        .await
    })
    .await
    .expect("the task")
    .expect("the writes");
    assert!(written.0 > 0 && written.1 > 0, "{written:?}");
}
