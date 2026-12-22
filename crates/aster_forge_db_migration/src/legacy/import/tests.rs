use sea_orm_migration::sea_orm::{DatabaseBackend, DbErr};

use super::sql::Nulls;
use super::{
    ByteLimit, DerivedColumn, DerivedValue, LegacyImport, LegacyImportError, OversizedValue,
    preserve_import_error,
};

const CASE_INSENSITIVE: [DatabaseBackend; 2] = [DatabaseBackend::Sqlite, DatabaseBackend::MySql];

fn import() -> LegacyImport {
    LegacyImport::new("legacy_things", "aster_forge_things", &["name"], &["id"])
        .unique_keys(&[&["thing_key"]])
        .derived_columns(&[
            DerivedColumn {
                column: "id",
                value: DerivedValue::Column { from: "old_id" },
            },
            DerivedColumn {
                column: "thing_key",
                value: DerivedValue::PrefixedText {
                    prefix: "legacy:",
                    from: "old_id",
                },
            },
        ])
}

#[test]
fn a_failed_rollback_keeps_the_import_error() {
    let error = LegacyImportError::Incomplete {
        legacy_table: "legacy_things".to_string(),
        target: "aster_forge_things",
        missing: 3,
    };
    let preserved = preserve_import_error(
        error,
        Some(DbErr::Custom(
            "rollback failed after the connection dropped".to_string(),
        )),
    );
    assert!(
        matches!(preserved, LegacyImportError::Incomplete { missing: 3, .. }),
        "the import's check error must win over the rollback error: {preserved:?}"
    );
}

#[test]
fn forge_tables_are_refused_as_sources() {
    for table in [
        "aster_forge_things",
        "aster_forge_audit_logs",
        "ASTER_FORGE_x",
        "Aster_Forge_Things",
        "aster_forge_",
    ] {
        let error = import()
            .from_table(table)
            .refuse_forge_table()
            .expect_err("a Forge table");
        assert!(
            matches!(&error, LegacyImportError::ForgeTable { table: named } if named == table),
            "{table}: {error:?}"
        );
    }
    for table in [
        "legacy_things",
        "audit_logs",
        "aster_forge",
        "my_aster_forge_things",
        "",
    ] {
        import()
            .from_table(table)
            .refuse_forge_table()
            .expect("a legacy table");
    }
}

#[test]
fn derived_lookups_follow_the_backend_case_rules() {
    let import = import();
    for backend in CASE_INSENSITIVE {
        for column in ["id", "ID", "Thing_Key"] {
            assert!(
                import.derived_in_sql(backend, column).is_some(),
                "{backend:?}: {column}"
            );
        }
        // A key column found derived reads the legacy column it comes from.
        assert_eq!(
            import.source_value(backend, "ID"),
            import.source_value(backend, "id"),
            "{backend:?}"
        );
        assert!(
            import
                .derived_match(backend, "THING_KEY", Nulls::Distinct)
                .is_some(),
            "{backend:?}"
        );
        assert!(
            import.derived_in_sql(backend, "name").is_none(),
            "{backend:?}"
        );
    }
    let backend = DatabaseBackend::Postgres;
    assert!(import.derived_in_sql(backend, "id").is_some());
    assert!(import.derived_in_sql(backend, "ID").is_none());
    assert!(import.derived_in_sql(backend, "Thing_Key").is_none());
    assert_eq!(import.source_value(backend, "id"), r#"s."old_id""#);
    assert_eq!(import.source_value(backend, "ID"), r#"s."ID""#);
    assert!(
        import
            .derived_match(backend, "THING_KEY", Nulls::Distinct)
            .is_none()
    );
}

#[test]
fn computed_columns_are_not_derived_in_sql() {
    let import = LegacyImport::new("legacy_things", "aster_forge_things", &["name"], &["id"])
        .derived_columns(&[DerivedColumn {
            column: "digest",
            value: DerivedValue::ComputedBytes {
                from: &["name"],
                compute: |_| Ok(Vec::new()),
            },
        }]);
    for backend in [
        DatabaseBackend::Sqlite,
        DatabaseBackend::MySql,
        DatabaseBackend::Postgres,
    ] {
        assert!(
            import.derived_in_sql(backend, "digest").is_none(),
            "{backend:?}"
        );
        assert_eq!(
            import.source_value(backend, "digest"),
            format!("s.{}", super::sql::quote(backend, "digest")),
            "{backend:?}"
        );
    }
}

/// The refusal names each row, its length and the limit, and tells the operator what to do; it
/// never contains the value.
#[test]
fn an_oversized_value_is_named_without_its_value() {
    let error = LegacyImportError::TooLong {
        legacy_table: "system_config".to_owned(),
        target: "aster_forge_system_config",
        column: "value",
        named_by: "key",
        max_bytes: 65_535,
        values: vec![
            OversizedValue {
                row: "mail_template".to_owned(),
                bytes: 70_000,
            },
            OversizedValue {
                row: "site_banner".to_owned(),
                bytes: 65_536,
            },
        ],
    };
    assert_eq!(
        error.to_string(),
        "system_config.value holds values longer than the 65535 bytes aster_forge_system_config \
         stores (key 'mail_template' is 70000 bytes, key 'site_banner' is 65536 bytes); shorten \
         them in system_config and run the migration again"
    );
}

const fn limit(column: &'static str, named_by: &'static str) -> ByteLimit {
    ByteLimit {
        column,
        max_bytes: 8,
        named_by,
    }
}

/// A byte limit names copied (optional ones included) or SQL-derived columns only: a computed
/// column or one the import does not know is refused before anything is read.
#[test]
fn byte_limits_name_mapped_columns() {
    const MAPPED: [&[ByteLimit]; 3] = [
        &[limit("name", "name")],
        &[limit("thing_key", "name")],
        &[limit("note", "thing_key")],
    ];
    const UNMAPPED: [(&[ByteLimit], &str); 3] = [
        (&[limit("digest", "name")], "digest"),
        (&[limit("name", "unknown")], "unknown"),
        (&[limit("old_id", "name")], "old_id"),
    ];
    let base = || {
        LegacyImport::new("legacy_things", "aster_forge_things", &["name"], &["id"])
            .optional_columns(&["note"])
            .derived_columns(&[
                DerivedColumn {
                    column: "thing_key",
                    value: DerivedValue::PrefixedText {
                        prefix: "legacy:",
                        from: "old_id",
                    },
                },
                DerivedColumn {
                    column: "digest",
                    value: DerivedValue::ComputedBytes {
                        from: &["name"],
                        compute: |_| Ok(Vec::new()),
                    },
                },
            ])
    };
    let backend = DatabaseBackend::Postgres;
    for limits in MAPPED {
        base()
            .byte_limits(limits)
            .check_limits_mapped(backend)
            .expect("mapped");
    }
    for (limits, unmapped) in UNMAPPED {
        let error = base()
            .byte_limits(limits)
            .check_limits_mapped(backend)
            .expect_err("unmapped");
        assert!(
            matches!(
                &error,
                LegacyImportError::UnmappedByteLimit { column, .. } if *column == unmapped
            ),
            "{error:?}"
        );
    }
}
