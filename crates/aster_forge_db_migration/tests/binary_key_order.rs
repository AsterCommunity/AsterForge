//! `ddl::binary_key` orders by bytes on every backend (#503): the same `ORDER BY`, keyset
//! comparison and prefix range give the same rows in the same order on `SQLite`, `PostgreSQL`
//! (`COLLATE "C"`, where the default collation would order by the test server's `en_US.utf8`
//! locale) and `MySQL` (`utf8mb4_0900_bin`). `LIKE` is left out: `SQLite`'s ignores ASCII case
//! whatever the collation.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::ddl;
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection};

/// The suite whose shared containers these tests' databases live on.
const SUITE: &str = "aster-forge-db-migration-forge";

/// Values a locale orders differently from bytes: case, punctuation, digits, accents, a
/// trailing space and a prefix.
const VALUES: &[&str] = &[
    "abc", "Abc", "ABC", "a-b", "a_b", "a b", "ab", "abc ", "a.b", "a/b", "0a", "Z", "z",
    "\u{e1}bc", "\u{c1}bc", "~", "_",
];

async fn sorted(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    db.query_all_raw(sea_orm_migration::sea_orm::Statement::from_string(
        db.get_database_backend(),
        sql,
    ))
    .await
    .expect(sql)
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("a key"))
    .collect()
}

async fn byte_order(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    manager
        .create_table(
            Table::create()
                .table(Alias::new("binary_key_order"))
                .col(
                    ddl::binary_key(db.get_database_backend(), "k", 64)
                        .not_null()
                        .primary_key(),
                )
                .to_owned(),
        )
        .await
        .expect("create");
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("binary_key_order"))
        .columns([Alias::new("k")]);
    for value in VALUES {
        insert.values_panic([(*value).into()]);
    }
    db.execute_raw(db.get_database_backend().build(&insert))
        .await
        .expect("insert");

    let mut expected: Vec<String> = VALUES.iter().map(|value| (*value).to_owned()).collect();
    expected.sort();
    assert_eq!(
        sorted(db, "SELECT k FROM binary_key_order ORDER BY k").await,
        expected,
        "ORDER BY"
    );
    let after_abc: Vec<String> = expected
        .iter()
        .filter(|value| value.as_str() > "abc")
        .cloned()
        .collect();
    assert_eq!(
        sorted(
            db,
            "SELECT k FROM binary_key_order WHERE k > 'abc' ORDER BY k"
        )
        .await,
        after_abc,
        "keyset continuation"
    );
    let prefixed: Vec<String> = expected
        .iter()
        .filter(|value| value.starts_with("ab"))
        .cloned()
        .collect();
    assert_eq!(
        sorted(
            db,
            "SELECT k FROM binary_key_order WHERE k >= 'ab' AND k < 'ac' ORDER BY k"
        )
        .await,
        prefixed,
        "prefix range"
    );
}

/// On `PostgreSQL` a `"C"` key compares with a column of the default collation (a product's
/// plain `varchar`) without naming a collation: the non-default implicit collation wins, so the
/// comparison runs under `"C"`. What `LegacyImport` relies on when it matches a Forge key with a
/// legacy product table.
async fn postgres_compares_with_a_default_collation_column(db: &DatabaseConnection) {
    for sql in [
        "CREATE TABLE plain_names (k varchar(64) NOT NULL)",
        "INSERT INTO plain_names (k) VALUES ('abc'), ('ABC'), ('a.b')",
    ] {
        db.execute_sql(sql).await.expect(sql);
    }
    assert_eq!(
        sorted(
            db,
            "SELECT b.k FROM binary_key_order b JOIN plain_names p ON b.k = p.k ORDER BY b.k"
        )
        .await,
        ["ABC", "a.b", "abc"]
    );
    assert_eq!(
        sorted(
            db,
            "SELECT p.k FROM plain_names p WHERE NOT EXISTS \
             (SELECT 1 FROM binary_key_order b WHERE b.k = p.k) ORDER BY p.k"
        )
        .await,
        Vec::<String>::new()
    );
    // An ordering comparison tells the collations apart: under "C" every key whose bytes sort
    // before `abc` (upper case first), under the default only those its locale puts first.
    let mut before_abc: Vec<String> = VALUES
        .iter()
        .filter(|value| **value < "abc")
        .map(|value| (*value).to_owned())
        .collect();
    before_abc.sort();
    assert!(before_abc.iter().any(|value| value == "ABC"));
    assert_eq!(
        sorted(
            db,
            "SELECT b.k FROM binary_key_order b JOIN plain_names p ON b.k < p.k \
             WHERE p.k = 'abc' ORDER BY b.k"
        )
        .await,
        before_abc,
        "the comparison runs under \"C\""
    );
}

/// The `PostgreSQL` tests prove something only when the database's default collation is not byte
/// order (the test image's `en_US.utf8`): under it `a` sorts before `B`. Fails loudly if a
/// future image makes them vacuous.
async fn postgres_default_collation_is_not_byte_order(db: &DatabaseConnection) {
    assert_eq!(
        sorted(
            db,
            "SELECT CASE WHEN CAST('a' AS varchar) < CAST('B' AS varchar) THEN 'locale' \
             ELSE 'bytes' END"
        )
        .await,
        ["locale"],
        "the test database's default collation orders by bytes, so these tests prove nothing; \
         run them on a database with a linguistic default collation"
    );
}

async fn on(handle: TestDatabase) {
    let db = handle.connect().await;
    byte_order(&db).await;
    db.close().await.expect("close");
    handle.cleanup().await;
}

#[tokio::test]
async fn sqlite_binary_keys_order_by_bytes() {
    on(TestDatabase::sqlite("binary-key-order")).await;
}

#[tokio::test]
async fn postgres_binary_keys_order_by_bytes() {
    let handle = TestDatabase::postgres(&TestContainerSuite::new(SUITE), "binary_key_order").await;
    let db = handle.connect().await;
    postgres_default_collation_is_not_byte_order(&db).await;
    byte_order(&db).await;
    postgres_compares_with_a_default_collation_column(&db).await;
    db.close().await.expect("close");
    handle.cleanup().await;
}

#[tokio::test]
async fn mysql_binary_keys_order_by_bytes() {
    on(TestDatabase::mysql(&TestContainerSuite::new(SUITE), "binary_key_order").await).await;
}
