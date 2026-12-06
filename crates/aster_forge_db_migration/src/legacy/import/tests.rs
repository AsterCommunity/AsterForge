use sea_orm_migration::sea_orm::DatabaseBackend;

use super::{DerivedColumn, DerivedValue, LegacyImport, LegacyImportError};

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
fn a_source_differing_from_the_target_only_in_case_is_the_same_table_without_case() {
    for backend in CASE_INSENSITIVE {
        let error = import()
            .from_table("ASTER_FORGE_Things")
            .refuse_same_table(backend)
            .expect_err("same table without case");
        assert!(
            matches!(&error, LegacyImportError::SameTable { table } if table == "ASTER_FORGE_Things"),
            "{backend:?}: {error:?}"
        );
        assert!(
            import()
                .from_table("aster_forge_things")
                .refuse_same_table(backend)
                .is_err(),
            "{backend:?}"
        );
        import().refuse_same_table(backend).expect("another table");
    }
    import()
        .from_table("ASTER_FORGE_Things")
        .refuse_same_table(DatabaseBackend::Postgres)
        .expect("another table on PostgreSQL");
    assert!(
        import()
            .from_table("aster_forge_things")
            .refuse_same_table(DatabaseBackend::Postgres)
            .is_err()
    );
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
            import.derived_match(backend, "THING_KEY", false).is_some(),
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
    assert!(import.derived_match(backend, "THING_KEY", false).is_none());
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
            format!("s.{}", super::quote(backend, "digest")),
            "{backend:?}"
        );
    }
}
