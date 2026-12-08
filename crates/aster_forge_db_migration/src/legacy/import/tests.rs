use std::collections::BTreeSet;

use sea_orm_migration::sea_orm::DatabaseBackend;

use super::{DerivedColumn, DerivedValue, LegacyImport, LegacyImportError, TextColumns, equal};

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
                .derived_match(
                    backend,
                    &TextColumns::new(BTreeSet::new()),
                    "THING_KEY",
                    false
                )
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
            .derived_match(
                backend,
                &TextColumns::new(BTreeSet::new()),
                "THING_KEY",
                false
            )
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
            format!("s.{}", super::quote(backend, "digest")),
            "{backend:?}"
        );
    }
}

/// On `PostgreSQL` a text target column compares under an explicit `COLLATE "C"` (a byte-collated
/// Forge key against a legacy column of the default collation is an error otherwise, #503);
/// other columns and other backends compare as before.
#[test]
fn postgres_text_columns_compare_under_an_explicit_collation() {
    let import = import();
    let text = TextColumns::new(BTreeSet::from(["name".to_owned(), "thing_key".to_owned()]));
    let backend = DatabaseBackend::Postgres;
    assert_eq!(
        equal(backend, &text, "name", false),
        r#"t."name" = (s."name") COLLATE "C""#
    );
    assert_eq!(
        equal(backend, &text, "name", true),
        r#"t."name" IS NOT DISTINCT FROM (s."name") COLLATE "C""#
    );
    assert_eq!(equal(backend, &text, "id", false), r#"t."id" = s."id""#);
    assert_eq!(
        import.derived_match(backend, &text, "thing_key", false),
        Some(r#"t."thing_key" = ('legacy:' || CAST(s."old_id" AS TEXT)) COLLATE "C""#.to_owned())
    );
    for backend in CASE_INSENSITIVE {
        assert!(
            !equal(backend, &text, "name", false).contains("COLLATE"),
            "{backend:?}"
        );
    }
}
