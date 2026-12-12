//! The derived columns of [`LegacyImport`], on every backend: a Forge table with a key derived
//! from the legacy row in SQL ([`DerivedValue::PrefixedText`]) and bytes computed by Forge
//! ([`DerivedValue::ComputedBytes`]), one whose primary key is a renamed legacy column
//! ([`DerivedValue::Column`]), configured column names (the legacy table's columns, derived-column
//! lookups) compared as the backend compares them, and Forge tables refused as sources. Every
//! check runs before any write and the legacy table is never altered. `SQLite` always runs (in
//! this container test target); `PostgreSQL` and `MySQL` use the shared test services.

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_db::ExecuteSql as _;

use aster_forge_db_migration::legacy::{
    ByteLimit, DerivedColumn, DerivedValue, LegacyImport, LegacyImportError, LegacyImportOutcome,
    OversizedValue,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement,
};

/// The suite whose shared containers these tests' databases live on.
const SUITE: &str = "aster-forge-db-migration-forge";

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count value")
}

async fn rows(
    db: &DatabaseConnection,
    table: &str,
    columns: &[&str],
    key: &str,
) -> Vec<Vec<Option<String>>> {
    let backend = db.get_database_backend();
    let (quote, text) = match backend {
        DatabaseBackend::MySql => ('`', "CHAR"),
        _ => ('"', "TEXT"),
    };
    let select = columns
        .iter()
        .map(|column| format!("CAST({quote}{column}{quote} AS {text})"))
        .collect::<Vec<_>>()
        .join(", ");
    db.query_all_raw(Statement::from_string(
        backend,
        format!("SELECT {select} FROM {table} ORDER BY {quote}{key}{quote}"),
    ))
    .await
    .expect("rows")
    .iter()
    .map(|row| {
        (0..columns.len())
            .map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
            .collect()
    })
    .collect()
}

/// A legacy `things` table and its Forge table, which has two columns legacy rows lack.
const THINGS: &str = "legacy_things";
const FORGE_THINGS: &str = "aster_forge_things";

/// The computed column: the name's bytes padded to 32 (the column width, so every backend reads
/// back the same bytes). The name `refused` makes the computation fail.
fn name_digest(row: &QueryResult) -> Result<Vec<u8>, DbErr> {
    let name: String = row.try_get("", "name")?;
    if name == "refused" {
        return Err(DbErr::Custom("refused by the computation".to_owned()));
    }
    let mut bytes = name.into_bytes();
    bytes.resize(32, b'.');
    Ok(bytes)
}

fn things_import() -> LegacyImport {
    LegacyImport::new(THINGS, FORGE_THINGS, &["id", "name"], &["id"])
        .unique_keys(&[&["thing_key"]])
        .derived_columns(&[
            DerivedColumn {
                column: "thing_key",
                value: DerivedValue::PrefixedText {
                    prefix: "legacy:",
                    from: "id",
                },
            },
            DerivedColumn {
                column: "digest",
                value: DerivedValue::ComputedBytes {
                    from: &["name"],
                    compute: name_digest,
                },
            },
        ])
}

async fn create_things(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for table in [THINGS, FORGE_THINGS] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
    manager
        .create_table(
            Table::create()
                .table(Alias::new(THINGS))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                .to_owned(),
        )
        .await
        .expect("legacy things");
    manager
        .create_table(
            Table::create()
                .table(Alias::new(FORGE_THINGS))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                .col(
                    ColumnDef::new(Alias::new("thing_key"))
                        .string_len(64)
                        .not_null()
                        .unique_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("digest"))
                        .binary_len(32)
                        .not_null(),
                )
                .to_owned(),
        )
        .await
        .expect("forge things");
    for (id, name) in [(1, "one"), (2, "two")] {
        db.execute(
            Query::insert()
                .into_table(Alias::new(THINGS))
                .columns([Alias::new("id"), Alias::new("name")])
                .values_panic([i64::from(id).into(), name.into()]),
        )
        .await
        .expect("seed legacy thing");
    }
}

/// The columns of `table`, as the import reads them.
async fn column_names(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let manager = SchemaManager::new(db);
    let mut names = Vec::new();
    for column in ["id", "name", "thing_key", "digest"] {
        if manager
            .has_column(table, column)
            .await
            .expect("column check")
        {
            names.push(column.to_owned());
        }
    }
    names
}

async fn digests(db: &DatabaseConnection, table: &str) -> Vec<(i64, Vec<u8>)> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT id, digest FROM {table} ORDER BY id"),
    ))
    .await
    .expect("digests")
    .iter()
    .map(|row| {
        (
            row.try_get_by_index::<i64>(0).expect("id"),
            row.try_get_by_index::<Vec<u8>>(1).expect("digest"),
        )
    })
    .collect()
}

/// A Forge row written directly, as a product or an earlier interrupted import left it.
async fn insert_forge_thing(db: &DatabaseConnection, id: i64, name: &str, key: &str) {
    db.execute(
        Query::insert()
            .into_table(Alias::new(FORGE_THINGS))
            .columns(["id", "name", "thing_key", "digest"].map(Alias::new))
            .values_panic([id.into(), name.into(), key.into(), padded(name).into()]),
    )
    .await
    .expect("forge row");
}

fn padded(name: &str) -> Vec<u8> {
    let mut bytes = name.as_bytes().to_vec();
    bytes.resize(32, b'.');
    bytes
}

/// The last step of [`derived_columns`]: more legacy rows than one computation batch reads,
/// next to row 1 already imported, so the computed values span batches.
async fn imports_across_compute_batches(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    let mut more = Query::insert();
    more.into_table(Alias::new(THINGS))
        .columns([Alias::new("id"), Alias::new("name")]);
    for id in 3..=1203_i64 {
        more.values_panic([id.into(), format!("n{id}").into()]);
    }
    db.execute(&more).await.expect("more legacy things");
    assert_eq!(
        things_import().run(&manager).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 1202,
            already_present: 1
        }
    );
    assert!(!has_table(db, THINGS).await);
    let expected: Vec<Vec<Option<String>>> = (1..=1203_i64)
        .map(|id| {
            let name = match id {
                1 => "one".to_owned(),
                2 => "two".to_owned(),
                _ => format!("n{id}"),
            };
            vec![
                Some(id.to_string()),
                Some(name),
                Some(format!("legacy:{id}")),
            ]
        })
        .collect();
    // `rows` orders by the text form on PostgreSQL; compare in id order.
    let mut imported = rows(db, FORGE_THINGS, &["id", "name", "thing_key"], "id").await;
    imported.sort_by_key(|row| row[0].as_deref().and_then(|id| id.parse::<i64>().ok()));
    assert_eq!(imported, expected);
    assert_eq!(
        digests(db, FORGE_THINGS).await,
        expected
            .iter()
            .map(|row| {
                let id = row[0]
                    .as_deref()
                    .and_then(|id| id.parse().ok())
                    .expect("id");
                (id, padded(row[1].as_deref().expect("name")))
            })
            .collect::<Vec<_>>()
    );
}

/// Derived columns: every check runs before any write and the legacy table is never altered. A
/// derived key taken by another Forge row and a failing computation both refuse with nothing
/// changed; once fixed, the copy fills the derived key in SQL and the computed bytes in its
/// transaction, and a rerun after an interrupted drop finds the rows present.
async fn derived_columns(db: &DatabaseConnection) {
    create_things(db).await;
    let manager = SchemaManager::new(db);
    let legacy_before = rows(db, THINGS, &["id", "name"], "id").await;
    // A Forge row already holds the key the legacy row 2 derives.
    insert_forge_thing(db, 90, "product", "legacy:2").await;
    let error = things_import()
        .run(&manager)
        .await
        .expect_err("the taken derived key");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &["thing_key".to_owned()]
        ),
        "{error:?}"
    );
    assert_eq!(rows(db, THINGS, &["id", "name"], "id").await, legacy_before);
    assert_eq!(column_names(db, THINGS).await, ["id", "name"]);
    assert_eq!(count(db, FORGE_THINGS).await, 1);
    db.execute_sql(&format!("DELETE FROM {FORGE_THINGS}"))
        .await
        .expect("remove the product row");
    // A computation that fails refuses inside the copy transaction, before the insert.
    db.execute_sql(&format!(
        "UPDATE {THINGS} SET name = 'refused' WHERE id = 2"
    ))
    .await
    .expect("a row the computation refuses");
    let error = things_import()
        .run(&manager)
        .await
        .expect_err("the computation fails");
    assert!(
        matches!(
            &error,
            LegacyImportError::Database(driver)
                if matches!(driver.driver(), DbErr::Custom(message)
                    if message == "refused by the computation")
        ),
        "{error:?}"
    );
    assert_eq!(count(db, FORGE_THINGS).await, 0);
    assert_eq!(count(db, THINGS).await, 2);
    assert_eq!(column_names(db, THINGS).await, ["id", "name"]);
    db.execute_sql(&format!("UPDATE {THINGS} SET name = 'two' WHERE id = 2"))
        .await
        .expect("restore");
    // A Forge row with a legacy row's id but another derived key is not that row imported.
    insert_forge_thing(db, 1, "one", "product:1").await;
    let error = things_import()
        .run(&manager)
        .await
        .expect_err("same id, other derived key");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &["id".to_owned()]
        ),
        "{error:?}"
    );
    db.execute_sql(&format!("DELETE FROM {FORGE_THINGS}"))
        .await
        .expect("remove it");
    // An interrupted earlier run: row 1 was copied, with its derived values, but the drop
    // didn't happen.
    insert_forge_thing(db, 1, "one", "legacy:1").await;
    imports_across_compute_batches(db).await;
    db.execute_sql(&format!("DROP TABLE {FORGE_THINGS}"))
        .await
        .expect("drop");
}

/// A legacy table whose primary key the Forge table renames (`old_id` becomes `id`).
const RENAMED: &str = "legacy_renamed";
const FORGE_RENAMED: &str = "aster_forge_renamed";

fn renamed_import() -> LegacyImport {
    LegacyImport::new(RENAMED, FORGE_RENAMED, &["name"], &["id"]).derived_columns(&[
        DerivedColumn {
            column: "id",
            value: DerivedValue::Column { from: "old_id" },
        },
        DerivedColumn {
            column: "digest",
            value: DerivedValue::ComputedBytes {
                from: &["name"],
                compute: name_digest,
            },
        },
    ])
}

async fn insert_forge_renamed(db: &DatabaseConnection, id: i64, name: &str) {
    db.execute(
        Query::insert()
            .into_table(Alias::new(FORGE_RENAMED))
            .columns(["id", "name", "digest"].map(Alias::new))
            .values_panic([id.into(), name.into(), padded(name).into()]),
    )
    .await
    .expect("forge row");
}

/// The legacy table keyed by `old_id` with four rows (one keyed `i64::MIN`), and its empty Forge
/// table keyed by `id`.
async fn create_renamed(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for table in [RENAMED, FORGE_RENAMED] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
    manager
        .create_table(
            Table::create()
                .table(Alias::new(RENAMED))
                .col(
                    ColumnDef::new(Alias::new("old_id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                .to_owned(),
        )
        .await
        .expect("legacy renamed");
    manager
        .create_table(
            Table::create()
                .table(Alias::new(FORGE_RENAMED))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                .col(
                    ColumnDef::new(Alias::new("digest"))
                        .binary_len(32)
                        .not_null(),
                )
                .to_owned(),
        )
        .await
        .expect("forge renamed");
    let mut legacy = Query::insert();
    legacy
        .into_table(Alias::new(RENAMED))
        .columns([Alias::new("old_id"), Alias::new("name")]);
    for (id, name) in [(i64::MIN, "min"), (1, "one"), (2, "two"), (3, "three")] {
        legacy.values_panic([id.into(), name.into()]);
    }
    db.execute(&legacy).await.expect("seed legacy");
}

/// A primary key copied from a renamed legacy column: the key comparisons (rows already
/// imported, conflicting rows, the computed values' rows) read the legacy column. A Forge row
/// with a legacy row's key but other content is a conflict; an interrupted run's row is found
/// present and the rest is imported with its computed bytes.
async fn mapped_primary_key(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    create_renamed(db).await;
    // A Forge row with legacy row 2's key and other content.
    insert_forge_renamed(db, 2, "product").await;
    let error = renamed_import()
        .run(&manager)
        .await
        .expect_err("same key, other content");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &["id".to_owned()]
        ),
        "{error:?}"
    );
    assert_eq!(count(db, RENAMED).await, 4);
    db.execute_sql(&format!("DELETE FROM {FORGE_RENAMED}"))
        .await
        .expect("remove it");
    // An interrupted earlier run copied row 2.
    insert_forge_renamed(db, 2, "two").await;
    assert_eq!(
        renamed_import().run(&manager).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 3,
            already_present: 1
        }
    );
    assert!(!has_table(db, RENAMED).await);
    // `rows` orders by the text form on PostgreSQL; compare in id order.
    let mut imported = rows(db, FORGE_RENAMED, &["id", "name"], "id").await;
    imported.sort_by_key(|row| row[0].as_deref().and_then(|id| id.parse::<i64>().ok()));
    assert_eq!(
        imported,
        [(i64::MIN, "min"), (1, "one"), (2, "two"), (3, "three")]
            .map(|(id, name)| vec![Some(id.to_string()), Some(name.to_owned())])
    );
    assert_eq!(
        digests(db, FORGE_RENAMED).await,
        [(i64::MIN, "min"), (1, "one"), (2, "two"), (3, "three")]
            .map(|(id, name)| (id, padded(name)))
    );
    db.execute_sql(&format!("DROP TABLE {FORGE_RENAMED}"))
        .await
        .expect("drop");
}

/// A legacy table whose columns the import names in upper case.
const CASED: &str = "legacy_cased";
const FORGE_CASED: &str = "aster_forge_cased";

/// Every configured name in upper case: a copied column, an optional one and a renamed key's
/// legacy source.
fn cased_import() -> LegacyImport {
    LegacyImport::new(CASED, FORGE_CASED, &["NAME"], &["id"])
        .optional_columns(&["NOTE"])
        .derived_columns(&[DerivedColumn {
            column: "id",
            value: DerivedValue::Column { from: "OLD_ID" },
        }])
}

/// The legacy table (`old_id`, `name`, `note`, all lower case) with two rows, and its empty Forge
/// table.
async fn create_cased(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for table in [CASED, FORGE_CASED] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
    for (table, key) in [(CASED, "old_id"), (FORGE_CASED, "id")] {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(table))
                    .col(
                        ColumnDef::new(Alias::new(key))
                            .big_integer()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                    .col(ColumnDef::new(Alias::new("note")).string_len(64).null())
                    .to_owned(),
            )
            .await
            .expect("cased table");
    }
    db.execute(
        Query::insert()
            .into_table(Alias::new(CASED))
            .columns(["old_id", "name", "note"].map(Alias::new))
            .values_panic([1_i64.into(), "one".into(), "first".into()])
            .values_panic([2_i64.into(), "two".into(), Option::<String>::None.into()]),
    )
    .await
    .expect("seed legacy");
}

/// Configured names are compared as the backend compares column names. On `SQLite` and `MySQL`
/// (no case) the upper-case names match the legacy columns: the import copies every row, the
/// optional column included. On `PostgreSQL` quoted names keep their case, so the same import is
/// refused with the configured spelling missing and the legacy spelling unexpected.
async fn configured_names_follow_the_backend_case_rules(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    create_cased(db).await;
    if db.get_database_backend() == DatabaseBackend::Postgres {
        let error = cased_import()
            .run(&manager)
            .await
            .expect_err("case-sensitive names");
        assert!(
            matches!(
                &error,
                LegacyImportError::ShapeMismatch { missing, unexpected, .. }
                    if missing == &["NAME".to_owned(), "OLD_ID".to_owned()]
                        && unexpected == &["name".to_owned(), "note".to_owned(), "old_id".to_owned()]
            ),
            "{error:?}"
        );
        assert_eq!(count(db, CASED).await, 2, "the legacy table is kept");
        assert_eq!(count(db, FORGE_CASED).await, 0);
    } else {
        assert_eq!(
            cased_import().run(&manager).await.expect("import"),
            LegacyImportOutcome::Imported {
                inserted: 2,
                already_present: 0
            }
        );
        assert!(!has_table(db, CASED).await);
        assert_eq!(
            rows(db, FORGE_CASED, &["id", "name", "note"], "id").await,
            [
                vec![
                    Some("1".to_owned()),
                    Some("one".to_owned()),
                    Some("first".to_owned())
                ],
                vec![Some("2".to_owned()), Some("two".to_owned()), None],
            ]
        );
    }
    for table in [CASED, FORGE_CASED] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
}

/// The cased tables' import with lower-case column names and the primary key spelled `key`.
fn lower_case_import(key: &'static [&'static str]) -> LegacyImport {
    LegacyImport::new(CASED, FORGE_CASED, &["name"], key)
        .optional_columns(&["note"])
        .derived_columns(&[DerivedColumn {
            column: "id",
            value: DerivedValue::Column { from: "old_id" },
        }])
}

/// A source named as any Forge table (`aster_forge_` in any case) is refused by `run` and
/// `discard` alike, on every backend, with nothing changed: this import's target, another
/// domain's table and an upper-case spelling. A legacy name passes.
async fn forge_tables_are_refused_as_sources(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    create_cased(db).await;
    for table in [FORGE_CASED, "aster_forge_audit_logs", "ASTER_FORGE_x"] {
        let import = lower_case_import(&["id"]).from_table(table);
        for error in [
            import.run(&manager).await.expect_err("run: a Forge table"),
            import
                .discard(&manager)
                .await
                .expect_err("discard: a Forge table"),
        ] {
            assert!(
                matches!(&error, LegacyImportError::ForgeTable { table: named } if named == table),
                "{table}: {error:?}"
            );
        }
    }
    assert!(has_table(db, FORGE_CASED).await, "the Forge table is kept");
    assert_eq!(count(db, CASED).await, 2, "the legacy table is kept");
    assert_eq!(count(db, FORGE_CASED).await, 0);
    assert_eq!(
        lower_case_import(&["id"])
            .from_table(CASED)
            .run(&manager)
            .await
            .expect("a legacy table"),
        LegacyImportOutcome::Imported {
            inserted: 2,
            already_present: 0
        }
    );
}

/// A primary key spelled `ID` next to the derived column `id`: on `SQLite` and `MySQL` the lookup
/// finds the derived column, so the key compares with the legacy `old_id` and the import copies
/// every row. On `PostgreSQL` `ID` is another column: no derived column matches, the key is read
/// as `s."ID"`, which the legacy table lacks, and the import fails before any write.
async fn derived_lookups_follow_the_backend_case_rules(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    create_cased(db).await;
    if db.get_database_backend() == DatabaseBackend::Postgres {
        let error = lower_case_import(&["ID"])
            .run(&manager)
            .await
            .expect_err("no derived column named ID");
        assert!(
            matches!(&error, LegacyImportError::Database(_)),
            "{error:?}"
        );
        assert_eq!(count(db, CASED).await, 2, "the legacy table is kept");
        assert_eq!(count(db, FORGE_CASED).await, 0);
    } else {
        assert_eq!(
            lower_case_import(&["ID"])
                .run(&manager)
                .await
                .expect("import"),
            LegacyImportOutcome::Imported {
                inserted: 2,
                already_present: 0
            }
        );
        assert!(!has_table(db, CASED).await);
        assert_eq!(
            rows(db, FORGE_CASED, &["id", "name"], "id").await,
            [(1, "one"), (2, "two")]
                .map(|(id, name)| vec![Some(id.to_string()), Some(name.to_owned())])
        );
    }
}

/// On `PostgreSQL` a quoted `"NAME"` next to `name` is another column: the import maps `name`,
/// so `NAME` is a column no Forge column takes and the import is refused with nothing changed.
async fn postgres_case_variant_columns_are_unexpected(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    create_cased(db).await;
    db.execute_sql(&format!(
        r#"ALTER TABLE {CASED} ADD COLUMN "NAME" varchar(64)"#
    ))
    .await
    .expect("a case variant column");
    let error = lower_case_import(&["id"])
        .run(&manager)
        .await
        .expect_err("the case variant is unexpected");
    assert!(
        matches!(
            &error,
            LegacyImportError::ShapeMismatch { missing, unexpected, .. }
                if missing.is_empty() && unexpected == &["NAME".to_owned()]
        ),
        "{error:?}"
    );
    assert_eq!(count(db, CASED).await, 2, "the legacy table is kept");
    assert_eq!(count(db, FORGE_CASED).await, 0);
}

/// Every name check, each from fresh cased tables, dropped afterwards.
async fn names_follow_the_backend_case_rules(db: &DatabaseConnection) {
    configured_names_follow_the_backend_case_rules(db).await;
    forge_tables_are_refused_as_sources(db).await;
    derived_lookups_follow_the_backend_case_rules(db).await;
    if db.get_database_backend() == DatabaseBackend::Postgres {
        postgres_case_variant_columns_are_unexpected(db).await;
    }
    for table in [CASED, FORGE_CASED] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
}

/// A byte limit on a derived column measures the value the copy writes (`legacy:` and the id,
/// 8 bytes), not a legacy column of that name (there is none), and names the rows by a copied
/// column. One byte over refuses before anything changes; at the limit the import runs.
async fn byte_limits_measure_derived_values(db: &DatabaseConnection) {
    create_things(db).await;
    let error = things_import()
        .byte_limits(&[ByteLimit {
            column: "thing_key",
            max_bytes: 7,
            named_by: "name",
        }])
        .run(&SchemaManager::new(db))
        .await
        .expect_err("derived keys over the limit");
    let LegacyImportError::TooLong { column, values, .. } = &error else {
        panic!("expected an oversized value, got {error:?}");
    };
    assert_eq!(*column, "thing_key");
    assert_eq!(
        values,
        &[
            OversizedValue {
                row: "one".to_owned(),
                bytes: 8
            },
            OversizedValue {
                row: "two".to_owned(),
                bytes: 8
            },
        ]
    );
    assert_eq!(count(db, FORGE_THINGS).await, 0, "nothing changed");
    things_import()
        .byte_limits(&[ByteLimit {
            column: "thing_key",
            max_bytes: 8,
            named_by: "name",
        }])
        .run(&SchemaManager::new(db))
        .await
        .expect("at the limit");
    assert_eq!(count(db, FORGE_THINGS).await, 2);
}

#[tokio::test]
async fn sqlite_derived_columns() {
    derived_columns_on(TestDatabase::sqlite("forge-derived-columns")).await;
}

async fn derived_columns_on(database: TestDatabase) {
    let db = database.connect().await;
    derived_columns(&db).await;
    byte_limits_measure_derived_values(&db).await;
    mapped_primary_key(&db).await;
    names_follow_the_backend_case_rules(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn postgres_derived_columns() {
    derived_columns_on(
        TestDatabase::postgres(&TestContainerSuite::new(SUITE), "forge_derived").await,
    )
    .await;
}

#[tokio::test]
async fn mysql_derived_columns() {
    derived_columns_on(TestDatabase::mysql(&TestContainerSuite::new(SUITE), "forge_derived").await)
        .await;
}
