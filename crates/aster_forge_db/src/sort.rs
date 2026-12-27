//! Shared repository helpers for applying whitelisted sort options and their keyset continuation.
//!
//! The helpers accept a caller-provided whitelist of field names and `SeaORM` columns, then apply
//! ascending or descending ordering to a query, with an explicit `NULL` placement for nullable
//! columns (`PostgreSQL`, `SQLite` and `MySQL` disagree on the default), and build the `(value,
//! id)` keyset predicate that continues after a page's last row in the same order. Keeping this
//! logic shared avoids repeating unsafe ad-hoc string-to-column mapping and subtly different
//! cursor predicates in each repository.

use sea_orm::sea_query::{NullOrdering, Order};
use sea_orm::{ColumnTrait, Condition, QueryOrder};

use aster_forge_api::SortOrder;

/// Where rows whose sort column is `NULL` sort, whatever the direction of the key.
///
/// The backends disagree on their default (`PostgreSQL` sorts `NULL` last ascending and first
/// descending; `SQLite` and `MySQL` sort them first ascending and last descending), so a
/// nullable sort column always states its placement explicitly through
/// [`order_by_column_with_nulls`], and the keyset predicate through
/// [`after_optional_value`] uses the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullPlacement {
    /// `NULL` rows sort before every value.
    First,
    /// `NULL` rows sort after every value.
    Last,
}

/// Orders a query by one column.
pub fn order_by_column<Q, C>(query: Q, column: C, order: SortOrder) -> Q
where
    Q: QueryOrder,
    C: ColumnTrait,
{
    match order {
        SortOrder::Asc => query.order_by_asc(column),
        SortOrder::Desc => query.order_by_desc(column),
    }
}

/// Orders a query by one column and then by an id column for stable ordering.
pub fn order_by_column_with_id<E, C, I>(query: E, column: C, order: SortOrder, id_column: I) -> E
where
    E: QueryOrder,
    C: ColumnTrait,
    I: ColumnTrait,
{
    order_by_column(order_by_column(query, column, order), id_column, order)
}

/// Orders a query by a nullable column with `NULL` rows placed at `nulls` in either direction,
/// then by `id_column` in the same direction for stable ordering.
///
/// The placement is identical on `SQLite`, `PostgreSQL` and `MySQL`: `PostgreSQL` and `SQLite`
/// render `NULLS FIRST`/`NULLS LAST`, and `MySQL` an `IS NULL` term before the column. The
/// keyset continuation is [`after_optional_value`] with the same `nulls`.
pub fn order_by_column_with_nulls<E, C, I>(
    query: E,
    column: C,
    order: SortOrder,
    nulls: NullPlacement,
    id_column: I,
) -> E
where
    E: QueryOrder,
    C: ColumnTrait,
    I: ColumnTrait,
{
    let direction = match order {
        SortOrder::Asc => Order::Asc,
        SortOrder::Desc => Order::Desc,
    };
    let ordering = match nulls {
        NullPlacement::First => NullOrdering::First,
        NullPlacement::Last => NullOrdering::Last,
    };
    let query = query.order_by_with_nulls(column, direction, ordering);
    order_by_column(query, id_column, order)
}

/// Restricts to rows strictly after `id` in `order`.
pub fn after_id<C: ColumnTrait>(id_column: C, id: i64, order: SortOrder) -> Condition {
    Condition::all().add(match order {
        SortOrder::Asc => id_column.gt(id),
        SortOrder::Desc => id_column.lt(id),
    })
}

/// Restricts to rows strictly after `(value, id)` in `order` on a column without `NULL`s, in
/// the order [`order_by_column_with_id`] gives.
pub fn after_value<C, I, V>(
    column: C,
    id_column: I,
    value: V,
    id: i64,
    order: SortOrder,
) -> Condition
where
    C: ColumnTrait,
    I: ColumnTrait,
    V: Into<sea_orm::Value> + Clone,
{
    let beyond = match order {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    Condition::any().add(beyond).add(
        Condition::all()
            .add(column.eq(value))
            .add(after_id(id_column, id, order)),
    )
}

/// Restricts to rows strictly after `(value, id)` in `order` on a nullable column ordered with
/// [`order_by_column_with_nulls`] using the same `nulls`; pass the cursor row's `NULL` as
/// `value: None`.
///
/// With [`NullPlacement::Last`] a value cursor continues through the values after it and then
/// the `NULL` rows; a `None` cursor continues among the `NULL` rows. With
/// [`NullPlacement::First`] a value cursor continues among the values only, and a `None` cursor
/// continues among the `NULL` rows and then every value.
pub fn after_optional_value<C, I, V>(
    column: C,
    id_column: I,
    value: Option<V>,
    id: i64,
    order: SortOrder,
    nulls: NullPlacement,
) -> Condition
where
    C: ColumnTrait,
    I: ColumnTrait,
    V: Into<sea_orm::Value> + Clone,
{
    let id_after = after_id(id_column, id, order);
    let Some(value) = value else {
        let among_nulls = Condition::all().add(column.is_null()).add(id_after);
        return match nulls {
            NullPlacement::Last => among_nulls,
            NullPlacement::First => Condition::any().add(among_nulls).add(column.is_not_null()),
        };
    };
    let beyond = match order {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    let past = Condition::any()
        .add(beyond)
        .add(Condition::all().add(column.eq(value)).add(id_after));
    match nulls {
        NullPlacement::Last => Condition::any().add(past).add(column.is_null()),
        NullPlacement::First => past,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NullPlacement, SortOrder, order_by_column, order_by_column_with_id,
        order_by_column_with_nulls,
    };
    #[cfg(feature = "sqlite")]
    use super::{after_id, after_optional_value, after_value};
    use sea_orm::{
        ActiveModelBehavior, DbBackend, DeriveEntityModel, DerivePrimaryKey, DeriveRelation,
        EntityTrait, EnumIter, PrimaryKeyTrait, QueryTrait,
    };
    #[cfg(feature = "sqlite")]
    use sea_orm::{QueryFilter as _, QuerySelect as _};

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "sortable_items")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub score: i32,
        pub note: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}

    #[test]
    fn order_by_column_applies_requested_direction() {
        let asc_sql = order_by_column(Entity::find(), Column::Score, SortOrder::Asc)
            .build(DbBackend::Sqlite)
            .to_string();
        let desc_sql = order_by_column(Entity::find(), Column::Score, SortOrder::Desc)
            .build(DbBackend::Sqlite)
            .to_string();

        assert!(asc_sql.contains(r#"ORDER BY "sortable_items"."score" ASC"#));
        assert!(desc_sql.contains(r#"ORDER BY "sortable_items"."score" DESC"#));
    }

    #[test]
    fn order_by_column_with_id_adds_stable_tiebreaker() {
        let sql =
            order_by_column_with_id(Entity::find(), Column::Score, SortOrder::Desc, Column::Id)
                .build(DbBackend::Sqlite)
                .to_string();

        assert!(sql.contains(r#""sortable_items"."score" DESC"#));
        assert!(sql.contains(r#""sortable_items"."id" DESC"#));
    }

    #[test]
    fn order_by_column_orders_by_the_primary_key_too() {
        let sql = order_by_column(Entity::find(), Column::Id, SortOrder::Asc)
            .build(DbBackend::Sqlite)
            .to_string();

        assert!(sql.contains(r#"ORDER BY "sortable_items"."id" ASC"#));
    }

    #[test]
    fn order_by_column_with_nulls_puts_nulls_where_asked_on_every_backend() {
        for (backend, last, first) in [
            (DbBackend::Sqlite, "NULLS LAST", "NULLS FIRST"),
            (DbBackend::Postgres, "NULLS LAST", "NULLS FIRST"),
            (DbBackend::MySql, "IS NULL ASC", "IS NULL DESC"),
        ] {
            for direction in [SortOrder::Asc, SortOrder::Desc] {
                let last_sql = order_by_column_with_nulls(
                    Entity::find(),
                    Column::Note,
                    direction,
                    NullPlacement::Last,
                    Column::Id,
                )
                .build(backend)
                .to_string();
                let first_sql = order_by_column_with_nulls(
                    Entity::find(),
                    Column::Note,
                    direction,
                    NullPlacement::First,
                    Column::Id,
                )
                .build(backend)
                .to_string();
                assert!(
                    last_sql.contains(last),
                    "{backend:?} {direction:?}: {last_sql}"
                );
                assert!(
                    first_sql.contains(first),
                    "{backend:?} {direction:?}: {first_sql}"
                );
            }
        }
    }

    /// The backend-independent expectation: `NULL`s in their placement group, values in the
    /// direction, ties broken by id in the same direction.
    #[cfg(feature = "sqlite")]
    fn expected_optional_order(
        rows: &[(i32, i32, Option<&str>)],
        direction: SortOrder,
        nulls: NullPlacement,
    ) -> Vec<i32> {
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
        let mut ids: Vec<(i32, i32, Option<&str>)> = rows.to_vec();
        ids.sort_by(|a, b| {
            let ids = match direction {
                SortOrder::Asc => a.0.cmp(&b.0),
                SortOrder::Desc => b.0.cmp(&a.0),
            };
            value_order(a.2, b.2).then(ids)
        });
        ids.into_iter().map(|row| row.0).collect()
    }

    #[cfg(feature = "sqlite")]
    const SQLITE_ROWS: &[(i32, i32, Option<&str>)] = &[
        (1, 3, Some("a")),
        (2, 1, Some("b")),
        (3, 2, None),
        (4, 2, Some("a")),
        (5, 1, None),
        (6, 3, Some("b")),
        (7, 1, Some("a")),
        (8, 2, None),
    ];

    #[cfg(feature = "sqlite")]
    async fn seeded_sqlite() -> sea_orm::DatabaseConnection {
        use crate::ExecuteSql as _;
        use sea_orm::Database;

        let db = Database::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        db.execute_sql(
            "CREATE TABLE sortable_items (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, note TEXT)",
        )
        .await
        .expect("table");
        for (id, score, note) in SQLITE_ROWS {
            let note = note.map_or_else(|| "NULL".to_owned(), |v| format!("'{v}'"));
            db.execute_sql(&format!(
                "INSERT INTO sortable_items (id, score, note) VALUES ({id}, {score}, {note})"
            ))
            .await
            .expect("row");
        }
        db
    }

    #[cfg(feature = "sqlite")]
    async fn nullable_pages(db: &sea_orm::DatabaseConnection) {
        for nulls in [NullPlacement::First, NullPlacement::Last] {
            for direction in [SortOrder::Asc, SortOrder::Desc] {
                let expected = expected_optional_order(SQLITE_ROWS, direction, nulls);
                let mut cursor: Option<(Option<String>, i32)> = None;
                let mut paged = Vec::new();
                loop {
                    let mut query = Entity::find();
                    if let Some((value, id)) = &cursor {
                        query = query.filter(after_optional_value(
                            Column::Note,
                            Column::Id,
                            value.clone(),
                            i64::from(*id),
                            direction,
                            nulls,
                        ));
                    }
                    let page = order_by_column_with_nulls(
                        query,
                        Column::Note,
                        direction,
                        nulls,
                        Column::Id,
                    )
                    .limit(2)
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

    #[cfg(feature = "sqlite")]
    async fn non_null_pages(db: &sea_orm::DatabaseConnection) {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let mut expected: Vec<(i32, i32)> = SQLITE_ROWS.iter().map(|r| (r.1, r.0)).collect();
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
            let expected: Vec<i32> = expected.into_iter().map(|row| row.1).collect();
            let mut seen = Vec::new();
            let mut cursor: Option<(i32, i32)> = None;
            while seen.len() < expected.len() {
                let mut query = Entity::find();
                if let Some((score, id)) = cursor {
                    query = query.filter(after_value(
                        Column::Score,
                        Column::Id,
                        score,
                        i64::from(id),
                        direction,
                    ));
                }
                let page = order_by_column_with_id(query, Column::Score, direction, Column::Id)
                    .limit(3)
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

    #[cfg(feature = "sqlite")]
    async fn id_pages(db: &sea_orm::DatabaseConnection) {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let mut seen = Vec::new();
            let mut after: Option<i32> = None;
            loop {
                let mut query = Entity::find();
                if let Some(id) = after {
                    query = query.filter(after_id(Column::Id, i64::from(id), direction));
                }
                let page = order_by_column(query, Column::Id, direction)
                    .limit(1)
                    .all(db)
                    .await
                    .expect("page");
                let Some(row) = page.first() else {
                    break;
                };
                seen.push(row.id);
                after = Some(row.id);
            }
            let mut expected: Vec<i32> = SQLITE_ROWS.iter().map(|row| row.0).collect();
            expected.sort_by(|a, b| match direction {
                SortOrder::Asc => a.cmp(b),
                SortOrder::Desc => b.cmp(a),
            });
            assert_eq!(seen, expected, "{direction:?}");
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn nullable_order_and_after_predicate_page_through_every_row_on_sqlite() {
        let db = seeded_sqlite().await;
        nullable_pages(&db).await;
        non_null_pages(&db).await;
        id_pages(&db).await;
    }
}
