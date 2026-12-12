//! The second-factor tables `NoSecondFactors::connect` looks for are the MFA domain's own, and
//! either of them refuses it.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_db::schema::{ForgeStore as _, TableSpec};

use crate::mfa::MfaStore;

#[test]
fn the_second_factor_tables_are_the_mfa_tables() {
    assert_eq!(
        super::SECOND_FACTOR_TABLES.as_slice(),
        MfaStore::tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        "the same tables, in the same order"
    );
}

/// Either second-factor table alone is enough to refuse, and a database with neither connects.
#[tokio::test]
async fn either_second_factor_table_refuses() {
    use std::sync::Arc;

    use aster_forge_db::ExecuteSql as _;
    use aster_forge_db::clock::Clock;
    use aster_forge_utils::time::SystemClock;
    use sea_orm::{ConnectOptions, Database};

    use super::{NoSecondFactors, NoSecondFactorsError, SECOND_FACTOR_TABLES};

    for present in [None, Some(0), Some(1)] {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.expect("sqlite");
        if let Some(index) = present {
            db.execute_sql(&format!(
                "CREATE TABLE {} (account_id integer PRIMARY KEY)",
                SECOND_FACTOR_TABLES[index]
            ))
            .await
            .expect("create");
        }
        let ready =
            aster_forge_db::schema::verify(&db, Vec::new(), Clock::new(Arc::new(SystemClock)))
                .await
                .expect("nothing to verify");
        let connected = NoSecondFactors::connect(&ready).await;
        match present {
            None => assert!(connected.is_ok(), "{connected:?}"),
            Some(index) => assert!(
                matches!(connected, Err(NoSecondFactorsError::SecondFactorsMigrated)),
                "{}: {connected:?}",
                SECOND_FACTOR_TABLES[index]
            ),
        }
        db.close().await.expect("close");
    }
}
