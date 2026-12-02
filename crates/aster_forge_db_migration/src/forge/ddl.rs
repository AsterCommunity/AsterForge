//! Column helpers shared by the Forge entries. Frozen like the entries: a change here would
//! change what released entries create.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

/// A UTC timestamp: `datetime(6)` on `MySQL` (microseconds, no 2038 limit), `timestamp with time
/// zone` elsewhere.
pub(super) fn timestamp(backend: DatabaseBackend, column: &'static str) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}

/// A `varchar(length)` column compared byte for byte: `utf8mb4_0900_bin` on `MySQL` (binary and
/// `NO PAD`, unlike the case-folding default and the trailing-space-padding `utf8mb4_bin`), the
/// default elsewhere (already binary).
pub(super) fn binary_key(backend: DatabaseBackend, column: &'static str, length: u32) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    if backend == DatabaseBackend::MySql {
        // The character set and collation belong to the type, before NOT NULL and PRIMARY KEY.
        definition.custom(Alias::new(format!(
            "varchar({length}) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin"
        )));
    } else {
        definition.string_len(length);
    }
    definition
}

/// A non-unique index on `columns`.
#[cfg(any(
    feature = "audit-log",
    feature = "mail-outbox",
    feature = "mail-outbox-native-tls",
    feature = "scheduled-task",
    feature = "system-config",
    feature = "verification",
    feature = "external-auth-flows",
))]
pub(super) fn index(
    name: &'static str,
    table: &'static str,
    columns: &[&'static str],
) -> IndexCreateStatement {
    let mut index = Index::create();
    index.name(name).table(Alias::new(table)).if_not_exists();
    for column in columns {
        index.col(Alias::new(*column));
    }
    index.clone()
}
