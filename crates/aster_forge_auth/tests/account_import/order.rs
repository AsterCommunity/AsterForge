//! The import's place in the adoption: once a later migration references accounts, the account
//! table is the truth; and a legacy table larger than one statement.

use std::num::NonZeroUsize;

use aster_forge_auth::accounts::import::{AccountImportError, AccountImportOutcome};
use aster_forge_db::interleave::{InterleaveError, Scenario};

use super::*;

/// A product table that references accounts, as an import after the account import fills one.
const NOTES: &str = "product_notes";

/// The migration after the account import: a table that references accounts, and a row in it.
/// Rerunnable, as each product migration is on `MySQL`.
async fn notes_migration(db: &DatabaseConnection) {
    execute(
        db,
        &format!(
            "CREATE TABLE IF NOT EXISTS {NOTES} (id BIGINT NOT NULL PRIMARY KEY, \
             account_id BIGINT NOT NULL, \
             FOREIGN KEY (account_id) REFERENCES {TABLE} (id) ON DELETE RESTRICT)"
        ),
    )
    .await;
    if scalar::<i64>(db, &format!("SELECT COUNT(*) FROM {NOTES}")).await == Some(0) {
        execute(
            db,
            &format!("INSERT INTO {NOTES} (id, account_id) VALUES (1, 1)"),
        )
        .await;
    }
    aster_forge_db::pause_point!("test.notes_written");
}

/// The account import ran (its migration recorded); the next migration, which references
/// accounts, is killed after its row is written. The next start runs that migration again and
/// completes. Running the account import again instead is refused, naming the table, and changes
/// nothing, also when the legacy table changed.
pub(super) async fn a_later_step_makes_the_account_table_the_truth(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    seed(
        &db,
        Shape::Drive,
        &[Legacy::new(1, "anna"), Legacy::new(2, "bert")],
    )
    .await;
    let manager = SchemaManager::new(&db);
    import(Shape::Drive).run(&manager).await.expect("import");

    let scenario = Scenario::new();
    let written = scenario.arm("test.notes_written").expect("arm");
    let task_db = db.clone();
    let killed = scenario.spawn("notes", async move { notes_migration(&task_db).await });
    let paused = written.reached().await.expect("the row is written");
    killed.abort();
    drop(paused);
    assert!(matches!(
        killed.join().await,
        Err(InterleaveError::TaskCancelled { .. })
    ));
    written.disarm();
    notes_migration(&db).await;
    assert_eq!(
        scalar::<i64>(&db, &format!("SELECT COUNT(*) FROM {NOTES}")).await,
        Some(1),
        "the next start completes the migration"
    );

    execute(
        &db,
        &format!("UPDATE {USERS} SET username = 'annie' WHERE id = 1"),
    )
    .await;
    let Err(AccountImportError::Referenced { tables }) = import(Shape::Drive).run(&manager).await
    else {
        panic!("a rerun of the account import is refused");
    };
    assert_eq!(tables, [NOTES]);
    assert!(
        matches!(
            import(Shape::Drive).check(&manager).await,
            Err(AccountImportError::Referenced { .. })
        ),
        "the check says so too"
    );
    assert_eq!(
        account(&store(&db).await, &db, 1).await.username(),
        "anna",
        "nothing changed"
    );
    execute(&db, &format!("DROP TABLE {NOTES}")).await;
    close(database, db).await;
}

/// More legacy rows than one insert binds: every one is copied, the last statement's included.
pub(super) async fn many_rows_take_several_statements(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    let per_statement = aster_forge_db::bind_limit::items_per_statement(
        db.get_database_backend(),
        NonZeroUsize::new(14).expect("columns"),
    )
    .get();
    let count = per_statement + 5;
    seed_many(&db, count).await;
    let outcome = import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    let copied: u64 = TryFrom::try_from(count).expect("count");
    assert!(
        matches!(outcome, AccountImportOutcome::Copied { accounts, .. } if accounts == copied),
        "{outcome:?}"
    );
    assert_eq!(
        account_rows(&db).await,
        <i64 as TryFrom<usize>>::try_from(count).expect("count")
    );
    let last: i64 = TryFrom::try_from(count).expect("count");
    assert_eq!(
        account(&store(&db).await, &db, last).await.username(),
        format!("u{last:06}")
    );
    close(database, db).await;
}

/// `count` confirmed legacy users `u000001` and up, ids 1 and up, inserted 1000 to a statement.
async fn seed_many(db: &DatabaseConnection, count: usize) {
    let last: i64 = TryFrom::try_from(count).expect("count");
    let ids: Vec<i64> = (1..=last).collect();
    for chunk in ids.chunks(1000) {
        let mut insert = Query::insert();
        insert.into_table(Alias::new(USERS)).columns(
            [
                "id",
                "username",
                "email",
                "password_hash",
                "email_verified_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        );
        for id in chunk {
            insert.values_panic([
                (*id).into(),
                format!("u{id:06}").into(),
                format!("u{id}@x.example").into(),
                "$argon2id$x".into(),
                at(T0).into(),
                at(T0).into(),
                at(T0).into(),
            ]);
        }
        db.execute(&insert).await.expect("legacy users");
    }
}
