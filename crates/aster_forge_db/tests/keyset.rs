//! Nullable ordering and keyset predicates against real servers: `NULL` placement, ties and the
//! `(value, id)` continuation run the same way on `PostgreSQL` and `MySQL` as the `SQLite`
//! kernels in `sort`'s unit tests. Tests `NULL`s in both placements, ties on values and on the
//! id tie-breaker, and both `(value, id)` and id-only cursors.

#![cfg(feature = "database-container-tests")]

use aster_forge_api::SortOrder;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{DatabaseConnection, EntityTrait, QueryFilter as _, QuerySelect as _};

mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "sortable_items")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub score: i32,
        pub note: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

use item::{Column, Entity};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-keyset")
}

async fn seed(db: &DatabaseConnection) {
    db.execute_sql(
        "CREATE TABLE sortable_items (id BIGINT PRIMARY KEY, score INTEGER NOT NULL, note VARCHAR(16) NULL)",
    )
    .await
    .expect("table");
    for (id, score, note) in [
        (1, 3, Some("a")),
        (2, 1, Some("b")),
        (3, 2, None),
        (4, 2, Some("a")),
        (5, 1, None),
        (6, 3, Some("b")),
        (7, 1, Some("a")),
        (8, 2, None),
    ] {
        let note = note.map_or_else(|| "NULL".to_owned(), |value| format!("'{value}'"));
        db.execute_sql(&format!(
            "INSERT INTO sortable_items (id, score, note) VALUES ({id}, {score}, {note})"
        ))
        .await
        .expect("row");
    }
}

fn expected_optional_order(
    rows: &[(i64, i32, Option<&str>)],
    direction: SortOrder,
    nulls: NullPlacement,
) -> Vec<i64> {
    let value_order = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => match nulls {
            NullPlacement::First => std::cmp::Ordering::Less,
            NullPlacement::Last => std::cmp::Ordering::Greater,
        },
        (Some(_), None) => match nulls {
            NullPlacement::First => std::cmp::Ordering::Greater,
            NullPlacement::Last => std::cmp::Ordering::Less,
        },
        (Some(a), Some(b)) => match direction {
            SortOrder::Asc => a.cmp(b),
            SortOrder::Desc => b.cmp(a),
        },
    };
    let mut rows = rows.to_vec();
    rows.sort_by(|a, b| {
        let ids = match direction {
            SortOrder::Asc => a.0.cmp(&b.0),
            SortOrder::Desc => b.0.cmp(&a.0),
        };
        value_order(a.2, b.2).then(ids)
    });
    rows.into_iter().map(|row| row.0).collect()
}

/// The rows every ordering test runs over: values, ties and `NULL`s.
const ROWS: &[(i64, i32, Option<&str>)] = &[
    (1, 3, Some("a")),
    (2, 1, Some("b")),
    (3, 2, None),
    (4, 2, Some("a")),
    (5, 1, None),
    (6, 3, Some("b")),
    (7, 1, Some("a")),
    (8, 2, None),
];

/// Every placement and direction orders and pages by the nullable key exactly as expected.
async fn nullable_pages(db: &DatabaseConnection) {
    for nulls in [NullPlacement::First, NullPlacement::Last] {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let expected = expected_optional_order(ROWS, direction, nulls);
            let ordered: Vec<i64> = order_by_column_with_nulls(
                Entity::find(),
                Column::Note,
                direction,
                nulls,
                Column::Id,
            )
            .all(db)
            .await
            .expect("ordered rows")
            .into_iter()
            .map(|row| row.id)
            .collect();
            assert_eq!(ordered, expected, "{direction:?} {nulls:?}");

            let mut cursor: Option<(Option<String>, i64)> = None;
            let mut paged = Vec::new();
            loop {
                let mut query = Entity::find();
                if let Some((value, id)) = &cursor {
                    query = query.filter(after_optional_value(
                        Column::Note,
                        Column::Id,
                        value.clone(),
                        *id,
                        direction,
                        nulls,
                    ));
                }
                let page =
                    order_by_column_with_nulls(query, Column::Note, direction, nulls, Column::Id)
                        .limit(2_u64)
                        .all(db)
                        .await
                        .expect("page");
                if page.is_empty() {
                    break;
                }
                cursor = page.last().map(|row| (row.note.clone(), row.id));
                paged.extend(page.into_iter().map(|row| row.id));
            }
            assert_eq!(paged, expected, "{direction:?} {nulls:?}");
        }
    }
}

/// Both directions page by the non-null `(score, id)` cursor through ties.
async fn non_null_pages(db: &DatabaseConnection) {
    for direction in [SortOrder::Asc, SortOrder::Desc] {
        let mut expected: Vec<(i32, i64)> = ROWS.iter().map(|row| (row.1, row.0)).collect();
        expected.sort_by(|a, b| {
            let score = match direction {
                SortOrder::Asc => a.0.cmp(&b.0),
                SortOrder::Desc => b.0.cmp(&a.0),
            };
            let id = match direction {
                SortOrder::Asc => a.1.cmp(&b.1),
                SortOrder::Desc => b.1.cmp(&a.1),
            };
            score.then(id)
        });
        let expected: Vec<i64> = expected.into_iter().map(|row| row.1).collect();
        let mut seen = Vec::new();
        let mut cursor: Option<(i32, i64)> = None;
        loop {
            let mut query = Entity::find();
            if let Some((score, id)) = cursor {
                query = query.filter(after_value(Column::Score, Column::Id, score, id, direction));
            }
            let page = order_by_column_with_id(query, Column::Score, direction, Column::Id)
                .limit(3_u64)
                .all(db)
                .await
                .expect("page");
            if page.is_empty() {
                break;
            }
            cursor = page.last().map(|row| (row.score, row.id));
            seen.extend(page.into_iter().map(|row| row.id));
        }
        assert_eq!(seen, expected, "{direction:?}");
    }
}

/// Both directions page one id at a time with the id-only cursor.
async fn id_only_pages(db: &DatabaseConnection) {
    for direction in [SortOrder::Asc, SortOrder::Desc] {
        let mut ids: Vec<i64> = Vec::new();
        let mut after: Option<i64> = None;
        loop {
            let mut query = Entity::find();
            if let Some(id) = after {
                query = query.filter(after_id(Column::Id, id, direction));
            }
            let page = order_by_column(query, Column::Id, direction)
                .limit(1_u64)
                .all(db)
                .await
                .expect("page");
            let Some(row) = page.first() else {
                break;
            };
            ids.push(row.id);
            after = Some(row.id);
        }
        let mut expected_ids: Vec<i64> = ROWS.iter().map(|row| row.0).collect();
        expected_ids.sort_by(|a, b| match direction {
            SortOrder::Asc => a.cmp(b),
            SortOrder::Desc => b.cmp(a),
        });
        assert_eq!(ids, expected_ids, "{direction:?}");
    }
}

async fn run(db: &DatabaseConnection) {
    seed(db).await;
    nullable_pages(db).await;
    non_null_pages(db).await;
    id_only_pages(db).await;
}

#[tokio::test]
async fn postgres_keyset() {
    let container = PostgresTestContainer::start(&suite()).await;
    let database = container.create_database("keyset").await;
    let db = database.connect().await;
    run(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_keyset() {
    let container = MysqlTestContainer::start(&suite()).await;
    let database = container
        .create_database(&format!("keyset_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let db = database.connect().await;
    run(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}
