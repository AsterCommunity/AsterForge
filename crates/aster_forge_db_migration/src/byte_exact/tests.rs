//! The pure parts of [`ByteExactColumns`]: the configuration checks and the `MODIFY COLUMN`
//! clause built from `SHOW CREATE TABLE`.

use sea_orm_migration::prelude::DbErr;

use super::definition::modify_clause;
use super::*;

/// `SHOW CREATE TABLE` as `MySQL` 8 prints it: columns in the table's default character set have
/// no `CHARACTER SET`; others have it, with or without `COLLATE`.
const CREATE: &str = "CREATE TABLE `files` (
  `id` bigint NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `Title` varchar(64) COLLATE utf8mb4_bin DEFAULT 'it''s \\\\ new' COMMENT 'shown, not compared',
  `token` char(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci DEFAULT NULL,
  `body` text CHARACTER SET utf8mb4 NOT NULL,
  `lower_name` varchar(255) GENERATED ALWAYS AS (lower(`name`)) VIRTUAL,
  `secret` varchar(16) DEFAULT NULL /*!80023 INVISIBLE */,
  `nametag` varchar(8) NOT NULL,
  `rank` varchar(8) NOT NULL DEFAULT 'x' COMMENT 'it''s `ranked` \"high\", a b',
  `code` varchar(36) NOT NULL DEFAULT (uuid()),
  `upper_name` varchar(255) GENERATED ALWAYS AS (upper(`name`)) STORED,
  PRIMARY KEY (`id`),
  UNIQUE KEY `idx_files_name` (`name`),
  FULLTEXT KEY `idx_files_text` (`name`,`body`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci";

#[test]
fn the_clause_replaces_only_the_character_set_and_collation() {
    for (column, expected) in [
        (
            "name",
            "MODIFY COLUMN `name` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin \
             NOT NULL",
        ),
        (
            "title",
            "MODIFY COLUMN `Title` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin \
             DEFAULT 'it''s \\\\ new' COMMENT 'shown, not compared'",
        ),
        (
            "token",
            "MODIFY COLUMN `token` char(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin \
             DEFAULT NULL",
        ),
        (
            "body",
            "MODIFY COLUMN `body` text CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL",
        ),
        (
            "lower_name",
            "MODIFY COLUMN `lower_name` varchar(255) CHARACTER SET utf8mb4 COLLATE \
             utf8mb4_0900_bin GENERATED ALWAYS AS (lower(`name`)) VIRTUAL",
        ),
        (
            "rank",
            "MODIFY COLUMN `rank` varchar(8) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin \
             NOT NULL DEFAULT 'x' COMMENT 'it''s `ranked` \"high\", a b'",
        ),
        (
            "code",
            "MODIFY COLUMN `code` varchar(36) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin \
             NOT NULL DEFAULT (uuid())",
        ),
        (
            "upper_name",
            "MODIFY COLUMN `upper_name` varchar(255) CHARACTER SET utf8mb4 COLLATE \
             utf8mb4_0900_bin GENERATED ALWAYS AS (upper(`name`)) STORED",
        ),
        (
            "secret",
            "MODIFY COLUMN `secret` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin \
             DEFAULT NULL /*!80023 INVISIBLE */",
        ),
    ] {
        assert_eq!(
            modify_clause(CREATE, column).as_deref(),
            Some(expected),
            "{column}"
        );
    }
}

#[test]
fn a_column_the_text_does_not_print_has_no_clause() {
    // `name` is a prefix of `nametag`: only the exact name matches.
    assert!(modify_clause(CREATE, "nam").is_none());
    assert!(modify_clause(CREATE, "missing").is_none());
    assert!(modify_clause(CREATE, "idx_files_name").is_none());
    assert!(modify_clause("", "name").is_none());
    assert!(modify_clause("  `name` ", "name").is_none());
}

#[test]
fn configuration_errors_come_before_any_database_access() {
    let cases = [
        (ByteExactColumns::new(), "NoColumns"),
        (ByteExactColumns::new().table("files", &[]), "NoColumns"),
        (
            ByteExactColumns::new().table("files", &["na-me"]),
            "InvalidName",
        ),
        (
            ByteExactColumns::new().table("2files", &["name"]),
            "InvalidName",
        ),
        (
            ByteExactColumns::new()
                .table("files", &["name"])
                .table("Files", &["token"]),
            "DuplicateTable",
        ),
        (
            ByteExactColumns::new().table("files", &["name", "NAME"]),
            "DuplicateColumn",
        ),
    ];
    for (columns, expected) in cases {
        let kind = match columns.check_names() {
            Err(ByteExactColumnsError::NoColumns) => "NoColumns",
            Err(ByteExactColumnsError::InvalidName { .. }) => "InvalidName",
            Err(ByteExactColumnsError::DuplicateTable { .. }) => "DuplicateTable",
            Err(ByteExactColumnsError::DuplicateColumn { .. }) => "DuplicateColumn",
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(kind, expected);
    }
    ByteExactColumns::new()
        .table("files", &["name", "token"])
        .table("shares", &["token"])
        .check_names()
        .expect("valid");
}

#[test]
fn a_refusal_names_the_column_and_the_problem() {
    let error = ByteExactColumnsError::Unsupported {
        table: "files",
        column: "name",
        problem: ByteExactProblem::FulltextPartner,
    };
    assert_eq!(
        error.to_string(),
        "MySQL column files.name cannot be made byte-exact: it shares a FULLTEXT index with a \
         column that is not listed and not byte-exact"
    );
    let DbErr::Migration(text) = DbErr::from(error) else {
        panic!("a refusal becomes DbErr::Migration");
    };
    assert!(text.contains("files.name"), "{text}");
    for problem in [
        ByteExactProblem::NotAString,
        ByteExactProblem::NotUtf8mb4,
        ByteExactProblem::ForeignKey,
        ByteExactProblem::FulltextPartner,
        ByteExactProblem::DefinitionUnreadable,
    ] {
        assert!(!problem.as_str().is_empty());
        assert!(!problem.to_string().is_empty());
    }
}
