//! The `SQLite` URL `mode=rwc` rule (#91): only a query-less `sqlite://` file URL gets `mode=rwc`
//! added; a URL that already has a query keeps it, and a missing file without a `mode=` logs the
//! hint that `mode=rwc` is what the configuration lacks.

use crate::DbOpenErrorKind;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::super::{DatabaseConfig, sqlite_url_lacks_mode};
use aster_forge_test::temp::SqliteTestDatabase;

fn config(url: &str) -> DatabaseConfig {
    DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: 0,
    }
}

#[test]
fn a_sqlite_file_url_lacks_mode_until_the_query_states_one() {
    assert!(sqlite_url_lacks_mode("sqlite://data/app.db"));
    assert!(sqlite_url_lacks_mode("sqlite://data/app.db?cache=private"));
    assert!(sqlite_url_lacks_mode("sqlite://data/app.db?"));
    assert!(sqlite_url_lacks_mode("sqlite://data/app.db?&cache=shared"));
    assert!(sqlite_url_lacks_mode("sqlite:data/app.db"));
    assert!(sqlite_url_lacks_mode(
        "sqlite://data/app.db?xmode=rwc&cache=private"
    ));
    assert!(!sqlite_url_lacks_mode("sqlite://data/app.db?mode=rwc"));
    assert!(!sqlite_url_lacks_mode(
        "sqlite://data/app.db?cache=private&mode=rw"
    ));
    assert!(!sqlite_url_lacks_mode(
        "sqlite://data/app.db?mode=ro&cache=shared"
    ));
    assert!(!sqlite_url_lacks_mode("sqlite::memory:"));
    assert!(!sqlite_url_lacks_mode(
        "sqlite://memory?mode=memory&cache=shared"
    ));
    assert!(!sqlite_url_lacks_mode("postgres://db.example/app"));
}

/// A missing file opened through a URL that already has a query and no `mode=` fails as
/// `Unreachable`, and the DEBUG hint names the missing `mode=rwc`.
#[tokio::test]
async fn a_missing_file_without_mode_rwc_logs_the_hint() {
    let database = SqliteTestDatabase::new("mode-hint-missing");
    let url = database.url().replace("mode=rwc", "cache=private");
    let logs = CapturedLogs::new();
    let error = logs
        .capture_future(async {
            config(&url)
                .opener()
                .open()
                .await
                .expect_err("the file does not exist and mode=rw cannot create it")
        })
        .await;
    assert_eq!(error.kind(), DbOpenErrorKind::Unreachable);
    let events = logs.events();
    let hint = events
        .iter()
        .find(|event| event.message.contains("mode=rwc"))
        .unwrap_or_else(|| panic!("no mode=rwc hint: {}", logs.text()));
    assert_eq!(hint.level, Level::Debug, "{}", logs.text());
    assert_eq!(hint.field("backend"), Some("sqlite"));
    assert_eq!(hint.field("reason"), Some("sqlite_url_missing_mode_rwc"));
}

/// The hint stays off when the URL states a mode (the operator chose `ro`/`rw`) and when the
/// file already exists (the query URL opens without `mode=rwc`).
#[tokio::test]
async fn no_hint_when_the_url_states_a_mode_or_the_file_exists() {
    let database = SqliteTestDatabase::new("mode-hint-none");
    let read_only = database.url().replace("mode=rwc", "mode=ro");
    let logs = CapturedLogs::new();
    let error = logs
        .capture_future(async {
            config(&read_only)
                .opener()
                .open()
                .await
                .expect_err("mode=ro cannot create the file")
        })
        .await;
    assert_eq!(error.kind(), DbOpenErrorKind::Unreachable);
    assert!(
        logs.events()
            .iter()
            .all(|event| event.field("reason") != Some("sqlite_url_missing_mode_rwc")),
        "{}",
        logs.text()
    );

    let writer = config(database.url())
        .opener()
        .open()
        .await
        .expect("mode=rwc creates the file");
    writer.close().await.expect("close writer");

    let existing = database.url().replace("mode=rwc", "cache=private");
    let logs = CapturedLogs::new();
    let writer = logs
        .capture_future(async { config(&existing).opener().open().await })
        .await
        .expect("an existing file opens in mode=rw with a query");
    writer.close().await.expect("close writer");
    assert!(
        logs.events()
            .iter()
            .all(|event| event.field("reason") != Some("sqlite_url_missing_mode_rwc")),
        "{}",
        logs.text()
    );
}
