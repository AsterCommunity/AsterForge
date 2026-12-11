use aster_forge_db::ExecuteSql as _;
use sea_orm_migration::sea_orm::sea_query::{Alias, Index, IndexDropStatement};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement};

use crate::is_plain_identifier;

/// Drops an index when it exists across all supported database backends.
///
/// `MySQL` does not support `DROP INDEX IF EXISTS`, so this helper checks
/// `information_schema.statistics` before issuing the backend-specific drop.
///
/// # Errors
///
/// Returns an error when the `MySQL` existence query or backend index-drop statement fails.
pub async fn drop_index_if_exists<C>(
    db: &C,
    table_name: &str,
    index_name: &str,
) -> Result<(), DbErr>
where
    C: ConnectionTrait,
{
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::MySql && !mysql_index_exists(db, table_name, index_name).await? {
        return Ok(());
    }

    db.execute(&drop_index_for_backend(backend, table_name, index_name))
        .await?;
    Ok(())
}

/// Renames a `MySQL` index when the source exists and the target does not.
///
/// Calling it repeatedly is safe.
///
/// # Errors
///
/// Returns an error for invalid identifiers, a non-`MySQL` connection, a failed existence query,
/// or a failed `ALTER TABLE` statement.
pub async fn rename_mysql_index_if_exists<C>(
    db: &C,
    table_name: &str,
    old_index_name: &str,
    new_index_name: &str,
) -> Result<(), DbErr>
where
    C: ConnectionTrait,
{
    validate_mysql_identifier(table_name)?;
    validate_mysql_identifier(old_index_name)?;
    validate_mysql_identifier(new_index_name)?;

    if db.get_database_backend() != DatabaseBackend::MySql {
        return Err(DbErr::Custom(
            "rename_mysql_index_if_exists requires a MySQL connection".to_string(),
        ));
    }

    if !mysql_index_exists(db, table_name, old_index_name).await?
        || mysql_index_exists(db, table_name, new_index_name).await?
    {
        return Ok(());
    }

    db.execute_sql(&format!(
        "ALTER TABLE `{table_name}` RENAME INDEX `{old_index_name}` TO `{new_index_name}`"
    ))
    .await?;
    Ok(())
}

fn drop_index_for_backend(
    backend: DatabaseBackend,
    table_name: &str,
    index_name: &str,
) -> IndexDropStatement {
    let mut statement = Index::drop();
    statement
        .name(index_name.replace(
            if backend == DatabaseBackend::MySql {
                '`'
            } else {
                '"'
            },
            if backend == DatabaseBackend::MySql {
                "``"
            } else {
                "\"\""
            },
        ))
        .table(Alias::new(table_name));
    if backend != DatabaseBackend::MySql {
        statement.if_exists();
    }
    statement.clone()
}

async fn mysql_index_exists<C>(db: &C, table_name: &str, index_name: &str) -> Result<bool, DbErr>
where
    C: ConnectionTrait,
{
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::MySql,
            "SELECT 1 FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND table_name = ? AND index_name = ? LIMIT 1",
            [table_name.into(), index_name.into()],
        ))
        .await?;
    Ok(row.is_some())
}

/// A name written unquoted into `MySQL` DDL: a plain identifier ([`is_plain_identifier`]).
fn validate_mysql_identifier(identifier: &str) -> Result<(), DbErr> {
    if is_plain_identifier(identifier) {
        return Ok(());
    }

    Err(DbErr::Custom(format!(
        "invalid MySQL migration identifier: {identifier:?}"
    )))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "sqlite")]
    use aster_forge_db::ExecuteSql as _;
    #[cfg(feature = "sqlite")]
    use sea_orm_migration::sea_orm::Database;
    use sea_orm_migration::sea_orm::DatabaseBackend;
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };

    use super::{drop_index_for_backend, validate_mysql_identifier};
    #[cfg(feature = "sqlite")]
    use super::{drop_index_if_exists, rename_mysql_index_if_exists};

    #[test]
    fn drop_index_sql_respects_backend_capabilities() {
        let mysql = drop_index_for_backend(DatabaseBackend::MySql, "example_table", "idx_example")
            .to_string(MysqlQueryBuilder);
        assert_eq!(mysql, "DROP INDEX `idx_example` ON `example_table`");

        let postgres =
            drop_index_for_backend(DatabaseBackend::Postgres, "example_table", "idx_example")
                .to_string(PostgresQueryBuilder);
        assert_eq!(postgres, "DROP INDEX IF EXISTS \"idx_example\"");

        let sqlite =
            drop_index_for_backend(DatabaseBackend::Sqlite, "example_table", "idx_example")
                .to_string(SqliteQueryBuilder);
        assert_eq!(sqlite, "DROP INDEX IF EXISTS \"idx_example\"");
    }

    #[test]
    fn mysql_identifier_validation_rejects_raw_sql_fragments() {
        assert!(validate_mysql_identifier("idx_example_2026").is_ok());
        assert!(validate_mysql_identifier("").is_err());
        assert!(validate_mysql_identifier("idx-example").is_err());
        assert!(validate_mysql_identifier("idx` DROP TABLE users").is_err());
        // The one plain-identifier rule (#514): no leading digit, at most 63 bytes.
        assert!(validate_mysql_identifier("2026_idx_example").is_err());
        assert!(validate_mysql_identifier(&"i".repeat(63)).is_ok());
        assert!(validate_mysql_identifier(&"i".repeat(64)).is_err());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn drop_index_if_exists_is_idempotent_on_sqlite() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_sql("CREATE TABLE example_table (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        db.execute_sql("CREATE INDEX idx_example ON example_table (id)")
            .await
            .unwrap();

        drop_index_if_exists(&db, "example_table", "idx_example")
            .await
            .unwrap();
        drop_index_if_exists(&db, "example_table", "idx_example")
            .await
            .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn mysql_index_rename_rejects_non_mysql_connections() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let error = rename_mysql_index_if_exists(
            &db,
            "example_table",
            "idx_example_old",
            "idx_example_new",
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("requires a MySQL connection"));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    #[expect(
        clippy::let_underscore_must_use,
        reason = "test code: the drop may fail; the test checks the table"
    )]
    async fn hostile_index_name_cannot_execute_a_second_statement() {
        let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        db.execute_sql("CREATE TABLE sentinel (id INTEGER)")
            .await
            .unwrap();
        let _ = drop_index_if_exists(&db, "sentinel", "absent\"; DROP TABLE sentinel; --").await;
        db.execute_sql("INSERT INTO sentinel VALUES (1)")
            .await
            .unwrap();
    }
}
