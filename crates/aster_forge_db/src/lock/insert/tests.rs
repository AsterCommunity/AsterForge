#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::sync::Arc;

use aster_forge_utils::time::{LATEST_STORABLE, ManualClock, TimestampProblem};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{EntityTrait, NotSet, Set};

use super::{StampError, ensure_locked, insert_locked};
use crate::clock::Clock;
use crate::lock::tests::sqlite;

/// A table keyed by a text it is given, with a second unique key.
pub(crate) mod keyed {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "witness_keyed")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub key: String,
        #[sea_orm(unique)]
        pub alias: String,
        pub created_at: DateTimeUtc,
        pub expires_at: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// A table with a generated key and a unique name.
pub(crate) mod counted {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "witness_counted")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(unique)]
        pub name: String,
        pub hits: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SCHEMA: &str =
    "CREATE TABLE witness_keyed (key TEXT PRIMARY KEY, alias TEXT NOT NULL UNIQUE, \
     created_at TEXT NOT NULL, expires_at TEXT NOT NULL);
     CREATE TABLE witness_counted (id INTEGER PRIMARY KEY AUTOINCREMENT, \
     name TEXT NOT NULL UNIQUE, hits INTEGER NOT NULL);";

const T0: i64 = 1_800_000_000;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

fn keyed_row(key: &str, alias: &str) -> keyed::ActiveModel {
    keyed::ActiveModel {
        key: Set(key.to_owned()),
        alias: Set(alias.to_owned()),
        created_at: Set(DateTime::UNIX_EPOCH),
        expires_at: Set(DateTime::UNIX_EPOCH),
    }
}

fn counted_row(name: &str, hits: i64) -> counted::ActiveModel {
    counted::ActiveModel {
        id: NotSet,
        name: Set(name.to_owned()),
        hits: Set(hits),
    }
}

fn clock(manual: &ManualClock) -> Clock {
    Clock::new(Arc::new(manual.clone()))
}

/// An insert reports its key; a taken primary or secondary key reports `None`, writes nothing
/// and leaves the transaction usable; the stamp writes the reading and its offsets.
#[tokio::test]
async fn inserts_stamp_and_conflicts_write_nothing() {
    let db = sqlite(SCHEMA).await;
    let manual = ManualClock::new(at(T0) + TimeDelta::microseconds(3));
    let clock = clock(&manual);
    let stamped = crate::transaction::with_transaction(&db, async |txn| {
        let inserted = insert_locked(txn, keyed_row("a", "alias-a"))
            .await?
            .expect("a fresh key");
        assert_eq!(inserted.key(), "a");
        manual.advance(TimeDelta::seconds(60));
        let stamped = inserted
            .stamp(
                &clock,
                [
                    (keyed::Column::CreatedAt, TimeDelta::zero()),
                    (keyed::Column::ExpiresAt, TimeDelta::seconds(300)),
                ],
            )
            .await
            .expect("stamp");
        assert!(
            insert_locked(txn, keyed_row("a", "alias-b"))
                .await?
                .is_none()
        );
        assert!(
            insert_locked(txn, keyed_row("b", "alias-a"))
                .await?
                .is_none()
        );
        let counted = insert_locked(txn, counted_row("one", 1))
            .await?
            .expect("a fresh name");
        assert!(insert_locked(txn, counted_row("one", 2)).await?.is_none());
        let next = insert_locked(txn, counted_row("two", 2))
            .await?
            .expect("the transaction goes on after a conflict");
        assert!(next.key() > counted.key());
        drop((counted, next));
        Ok::<_, crate::DbError>(stamped)
    })
    .await
    .expect("transaction");
    let reading = at(T0 + 60) + TimeDelta::microseconds(3);
    assert_eq!(stamped, [reading, reading + TimeDelta::seconds(300)]);
    let rows = keyed::Entity::find().all(&db).await.expect("rows");
    assert_eq!(
        rows,
        [keyed::Model {
            key: "a".to_owned(),
            alias: "alias-a".to_owned(),
            created_at: stamped[0],
            expires_at: stamped[1],
        }]
    );
    let names: Vec<(String, i64)> = counted::Entity::find()
        .all(&db)
        .await
        .expect("rows")
        .into_iter()
        .map(|row| (row.name, row.hits))
        .collect();
    assert_eq!(names, [("one".to_owned(), 1), ("two".to_owned(), 2)]);
}

/// A reading or an offset past what every backend stores is `Clock`, after the row was written:
/// the row keeps its epoch placeholders until the transaction rolls back.
#[tokio::test]
async fn an_unstorable_stamp_is_a_clock_error_after_the_write() {
    let db = sqlite(SCHEMA).await;
    let manual = ManualClock::new(LATEST_STORABLE - TimeDelta::seconds(10));
    let clock = clock(&manual);
    let (late, kept) = crate::transaction::with_transaction(&db, async |txn| {
        let inserted = insert_locked(txn, keyed_row("late", "late"))
            .await?
            .expect("fresh");
        let late = inserted
            .stamp(
                &clock,
                [
                    (keyed::Column::CreatedAt, TimeDelta::zero()),
                    (keyed::Column::ExpiresAt, TimeDelta::seconds(11)),
                ],
            )
            .await
            .expect_err("the expiry passes the stored range");
        let kept = keyed::Entity::find_by_id("late".to_owned())
            .one(txn)
            .await?;
        Ok::<_, crate::DbError>((late, kept))
    })
    .await
    .expect("transaction");
    assert!(
        matches!(late, StampError::Clock(TimestampProblem::AfterYear9999)),
        "{late:?}"
    );
    let kept = kept.expect("the row was written");
    assert_eq!(kept.created_at, DateTime::UNIX_EPOCH);
    assert_eq!(kept.expires_at, DateTime::UNIX_EPOCH);

    manual.set(at(-1));
    let early = crate::transaction::with_transaction(&db, async |txn| {
        let inserted = insert_locked(txn, keyed_row("early", "early"))
            .await?
            .expect("fresh");
        Ok::<_, crate::DbError>(
            inserted
                .stamp(&clock, [(keyed::Column::CreatedAt, TimeDelta::zero())])
                .await,
        )
    })
    .await
    .expect("transaction");
    assert!(
        matches!(
            early,
            Err(StampError::Clock(TimestampProblem::BeforeUnixEpoch))
        ),
        "{early:?}"
    );
}

/// The stamp writes in the transaction the row was inserted in, whatever else is open: a row with
/// the same key in another database, inside a transaction of its own, keeps its times, and the
/// inserted row gets the reading.
#[tokio::test]
async fn a_stamp_never_rewrites_the_same_key_elsewhere() {
    let db = sqlite(SCHEMA).await;
    let other = sqlite(SCHEMA).await;
    let clock = clock(&ManualClock::new(at(T0)));
    let theirs = keyed::ActiveModel {
        created_at: Set(at(1)),
        expires_at: Set(at(2)),
        ..keyed_row("k", "k")
    };
    keyed::Entity::insert(theirs)
        .exec(&other)
        .await
        .expect("their row");
    let first = crate::transaction::begin_write(&db).await.expect("begin");
    let elsewhere = crate::transaction::begin_write(&other)
        .await
        .expect("begin");
    let inserted = insert_locked(&first, keyed_row("k", "k"))
        .await
        .expect("insert")
        .expect("fresh");
    let stamped = inserted
        .stamp(&clock, [(keyed::Column::CreatedAt, TimeDelta::zero())])
        .await
        .expect("stamp");
    assert_eq!(stamped, [at(T0)]);
    let there = keyed::Entity::find_by_id("k".to_owned())
        .one(&elsewhere)
        .await
        .expect("read")
        .expect("their row");
    assert_eq!((there.created_at, there.expires_at), (at(1), at(2)));
    crate::transaction::commit(elsewhere).await.expect("commit");
    crate::transaction::commit(first).await.expect("commit");
    let mine = keyed::Entity::find_by_id("k".to_owned())
        .one(&db)
        .await
        .expect("read")
        .expect("my row");
    assert_eq!(
        (mine.created_at, mine.expires_at),
        (at(T0), DateTime::UNIX_EPOCH)
    );
    let theirs = keyed::Entity::find_by_id("k".to_owned())
        .one(&other)
        .await
        .expect("read")
        .expect("their row");
    assert_eq!((theirs.created_at, theirs.expires_at), (at(1), at(2)));
}

/// A row the transaction deleted between its insert and its stamp is `RowGone`, not a success.
#[tokio::test]
async fn a_stamp_after_the_row_is_deleted_is_row_gone() {
    let db = sqlite(SCHEMA).await;
    let clock = clock(&ManualClock::new(at(T0)));
    let error = crate::transaction::with_transaction(&db, async |txn| {
        let inserted = insert_locked(txn, keyed_row("k", "k"))
            .await?
            .expect("fresh");
        keyed::Entity::delete_by_id("k".to_owned())
            .exec(txn)
            .await?;
        Ok::<_, crate::DbError>(
            inserted
                .stamp(&clock, [(keyed::Column::CreatedAt, TimeDelta::zero())])
                .await,
        )
    })
    .await
    .expect("transaction");
    assert!(matches!(error, Err(StampError::RowGone)), "{error:?}");
}

/// Ensure-and-lock inserts the placeholder once and leaves an existing row as it is, both times
/// a witness the clock reads after.
#[tokio::test]
async fn ensure_inserts_the_placeholder_or_keeps_the_row() {
    let db = sqlite(SCHEMA).await;
    let clock = clock(&ManualClock::new(at(T0)));
    let placeholder = || keyed::Model {
        key: "n".to_owned(),
        alias: "alias-n".to_owned(),
        created_at: DateTime::UNIX_EPOCH,
        expires_at: DateTime::UNIX_EPOCH,
    };
    let now = crate::transaction::with_transaction(&db, async |txn| {
        let ensured = ensure_locked(txn, placeholder()).await?;
        let first = clock.now(&ensured);
        #[expect(
            clippy::disallowed_methods,
            reason = "test fixture: changes the one row the transaction already holds"
        )]
        keyed::Entity::update_many()
            .col_expr(
                keyed::Column::ExpiresAt,
                sea_orm::sea_query::Expr::value(at(T0)),
            )
            .exec(txn)
            .await?;
        let again = ensure_locked(txn, placeholder()).await?;
        Ok::<_, crate::DbError>((first, clock.now(&again)))
    })
    .await
    .expect("transaction");
    assert_eq!(now, (Ok(at(T0)), Ok(at(T0))));
    let rows = keyed::Entity::find().all(&db).await.expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].key.as_str(), rows[0].expires_at), ("n", at(T0)));
}
