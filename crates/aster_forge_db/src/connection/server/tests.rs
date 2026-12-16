//! Reading a `MySQL` `VERSION()` and the refusals it leads to. Real servers (below the minimum, at
//! it, `MariaDB`, `TiDB`) are in `tests/server_version.rs`.

use super::{AriaEngine, MYSQL_MINIMUM, ServerVersion, UnsupportedServer, mysql_refusal};
use crate::ServerProblem;

#[test]
fn the_version_is_its_leading_three_numbers() {
    for (text, version) in [
        ("8.0.19", ServerVersion::new(8, 0, 19)),
        ("8.4.3", ServerVersion::new(8, 4, 3)),
        ("8.0.36-0ubuntu0.22.04.1", ServerVersion::new(8, 0, 36)),
        ("8.0.36-28", ServerVersion::new(8, 0, 36)),
        ("5.7.44-log", ServerVersion::new(5, 7, 44)),
        ("9.1.0-commercial", ServerVersion::new(9, 1, 0)),
        ("8.0.40 ", ServerVersion::new(8, 0, 40)),
        ("65535.0.0", ServerVersion::new(u16::MAX, 0, 0)),
    ] {
        assert_eq!(ServerVersion::parse_mysql(text), Some(version), "{text}");
    }
}

#[test]
fn a_version_without_three_numbers_is_not_read() {
    for text in [
        "",
        "8",
        "8.0",
        "8.0.",
        "8..19",
        ".8.0.19",
        "v8.0.19",
        "8.0.mysql_aurora.3.05.2",
        "8.0-19",
        "65536.0.0",
        "8.0.99999999999999999999",
    ] {
        assert_eq!(ServerVersion::parse_mysql(text), None, "{text:?}");
    }
}

#[test]
fn versions_order_by_number_not_text() {
    assert!(ServerVersion::new(8, 0, 9) < ServerVersion::new(8, 0, 19));
    assert!(ServerVersion::new(8, 0, 19) < ServerVersion::new(8, 1, 0));
    assert!(ServerVersion::new(8, 4, 0) < ServerVersion::new(10, 0, 0));
    assert_eq!(MYSQL_MINIMUM.to_string(), "8.0.19");
    assert_eq!(
        (
            MYSQL_MINIMUM.major(),
            MYSQL_MINIMUM.minor(),
            MYSQL_MINIMUM.patch()
        ),
        (8, 0, 19)
    );
}

#[test]
fn the_minimum_and_later_are_supported() {
    for text in [
        "8.0.19",
        "8.0.20",
        "8.0.36-0ubuntu0.22.04.1",
        "8.4.0",
        "9.0.1",
    ] {
        assert!(
            mysql_refusal(Some(text), AriaEngine::Absent).is_none(),
            "{text}"
        );
    }
}

#[test]
fn a_server_one_step_below_the_minimum_is_too_old() {
    for (text, found) in [
        ("8.0.18", ServerVersion::new(8, 0, 18)),
        ("8.0.16-log", ServerVersion::new(8, 0, 16)),
        ("5.7.44", ServerVersion::new(5, 7, 44)),
        ("7.99.99", ServerVersion::new(7, 99, 99)),
    ] {
        let refusal = mysql_refusal(Some(text), AriaEngine::Absent);
        assert!(
            matches!(
                refusal,
                Some(ServerProblem::TooOld { found: f, minimum }) if f == found && minimum == MYSQL_MINIMUM
            ),
            "{text}: {refusal:?}"
        );
    }
}

#[test]
fn mariadb_is_refused_whatever_its_version() {
    for text in [
        "10.11.6-MariaDB-0+deb12u1",
        "11.4.2-MariaDB",
        "5.5.5-10.6.12-MariaDB-log",
    ] {
        let refusal = mysql_refusal(Some(text), AriaEngine::Absent);
        assert!(
            matches!(
                refusal,
                Some(ServerProblem::Unsupported {
                    server: UnsupportedServer::MariaDb,
                    minimum: MYSQL_MINIMUM,
                })
            ),
            "{text}: {refusal:?}"
        );
    }
}

#[test]
fn mariadb_without_its_suffix_is_known_by_its_aria_engine() {
    for version in [Some("11.4.2"), Some("8.0.19"), Some("garbage"), None] {
        let refusal = mysql_refusal(version, AriaEngine::Present);
        assert!(
            matches!(
                refusal,
                Some(ServerProblem::Unsupported {
                    server: UnsupportedServer::MariaDb,
                    minimum: MYSQL_MINIMUM,
                })
            ),
            "{version:?}: {refusal:?}"
        );
    }
}

#[test]
fn tidb_is_refused_whatever_its_version() {
    // `8.0.11` is below the minimum and would be refused as an old MySQL; `8.4.0` would pass it.
    for text in [
        "8.0.11-TiDB-v8.5.3-serverless",
        "8.0.11-TiDB-v7.5.1",
        "5.7.25-TiDB-v6.5.0",
        "8.4.0-TiDB-v9.0.0",
    ] {
        let refusal = mysql_refusal(Some(text), AriaEngine::Absent);
        assert!(
            matches!(
                refusal,
                Some(ServerProblem::Unsupported {
                    server: UnsupportedServer::TiDb,
                    minimum: MYSQL_MINIMUM,
                })
            ),
            "{text}: {refusal:?}"
        );
    }
}

#[test]
fn an_unreadable_or_missing_version_is_refused() {
    for version in [None, Some(""), Some("8.0"), Some("unknown")] {
        let refusal = mysql_refusal(version, AriaEngine::Absent);
        assert!(
            matches!(
                refusal,
                Some(ServerProblem::VersionUnreadable {
                    minimum: MYSQL_MINIMUM
                })
            ),
            "{version:?}: {refusal:?}"
        );
    }
}

#[test]
fn the_refusals_are_unsupported_servers_and_name_the_versions() {
    let too_old = mysql_refusal(Some("8.0.18"), AriaEngine::Absent).expect("refused");
    assert_eq!(
        crate::DbOpenError::Server(too_old.clone()).kind(),
        crate::DbOpenErrorKind::UnsupportedServer
    );
    assert_eq!(
        too_old.to_string(),
        "the MySQL server is version 8.0.18, and Forge requires MySQL 8.0.19 or later: upgrade the server"
    );
    let mariadb = mysql_refusal(Some("11.4.2-MariaDB"), AriaEngine::Absent).expect("refused");
    assert_eq!(
        crate::DbOpenError::Server(mariadb.clone()).kind(),
        crate::DbOpenErrorKind::UnsupportedServer
    );
    assert_eq!(
        mariadb.to_string(),
        "the server behind the mysql:// URL is MariaDB, which Forge does not support: use MySQL 8.0.19 or later, or PostgreSQL"
    );
    let tidb =
        mysql_refusal(Some("8.0.11-TiDB-v8.5.3-serverless"), AriaEngine::Absent).expect("refused");
    assert_eq!(
        crate::DbOpenError::Server(tidb.clone()).kind(),
        crate::DbOpenErrorKind::UnsupportedServer
    );
    assert_eq!(
        tidb.to_string(),
        "the server behind the mysql:// URL is TiDB, which Forge does not support: use MySQL 8.0.19 or later, or PostgreSQL"
    );
    let unreadable = mysql_refusal(None, AriaEngine::Absent).expect("refused");
    assert_eq!(
        crate::DbOpenError::Server(unreadable.clone()).kind(),
        crate::DbOpenErrorKind::UnsupportedServer
    );
    assert_eq!(
        unreadable.to_string(),
        "the MySQL server's version could not be read, and Forge requires MySQL 8.0.19 or later"
    );
}

#[test]
fn a_statement_binary_log_is_refused() {
    use super::{BinaryLog, binlog_refusal};
    assert_eq!(BinaryLog::of(1, Some("STATEMENT")), BinaryLog::Statements);
    assert_eq!(BinaryLog::of(1, Some("statement")), BinaryLog::Statements);
    for (log_bin, format) in [
        (1, Some("ROW")),
        (1, Some("MIXED")),
        (0, Some("STATEMENT")),
        (0, None),
        (1, None),
    ] {
        assert_eq!(
            BinaryLog::of(log_bin, format),
            BinaryLog::Rows,
            "{log_bin} {format:?}"
        );
    }
    let refusal = binlog_refusal(BinaryLog::Statements).expect("refused");
    assert_eq!(refusal, ServerProblem::StatementBinlog);
    assert!(
        refusal.to_string().contains("binlog_format=ROW"),
        "{refusal}"
    );
    assert_eq!(binlog_refusal(BinaryLog::Rows), None);
}
