use sea_orm_migration::sea_orm::sea_query::{
    MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
};

use super::*;

fn names(forge: &ForgeMigrations) -> Vec<String> {
    forge
        .plan()
        .expect("assembled")
        .names()
        .map(str::to_owned)
        .collect()
}

/// The Forge history table's name is a persistent contract.
#[test]
fn the_history_table_name_is_stable() {
    assert_eq!(
        ForgePlan {
            entries: Vec::new(),
            tables: Vec::new()
        }
        .migration_table_name()
        .to_string(),
        FORGE_MIGRATION_TABLE
    );
}

struct Named(&'static str);

impl MigrationName for Named {
    fn name(&self) -> &str {
        self.0
    }
}

#[async_trait]
impl MigrationTrait for Named {
    async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

const ONE: ReverseDns = ReverseDns::new("com.example.one");
const TWO: ReverseDns = ReverseDns::new("com.example.two");

#[test]
fn no_set_and_an_empty_set_plan_nothing() {
    assert_eq!(names(&ForgeMigrations::new()), Vec::<String>::new());
    let empty = ForgeMigrations::new().extend(ForgeMigrationSet::new(ONE, Vec::new()));
    assert_eq!(names(&empty), Vec::<String>::new());
    assert_eq!(empty.plan().expect("assembled").tables, []);
}

#[test]
fn the_order_of_extends_across_domains_does_not_matter() {
    let one = || {
        ForgeMigrationSet::new(ONE, Vec::new())
            .entry(Named("m1"))
            .entry(Named("m2"))
    };
    let two = || ForgeMigrationSet::new(TWO, Vec::new()).entry(Named("m1"));
    let forward = names(&ForgeMigrations::new().extend(one()).extend(two()));
    let backward = names(&ForgeMigrations::new().extend(two()).extend(one()));
    assert_eq!(forward, backward);
    assert_eq!(
        forward,
        [
            "com.example.one/m1",
            "com.example.one/m2",
            "com.example.two/m1"
        ],
        "domain order, then entry order within a set"
    );
}

#[test]
fn extending_a_domain_twice_is_an_error() {
    let error = ForgeMigrations::new()
        .extend(ForgeMigrationSet::new(ONE, Vec::new()))
        .extend(ForgeMigrationSet::new(TWO, Vec::new()))
        .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named("m1")))
        .plan()
        .err()
        .expect("one twice");
    assert_eq!(error, ForgeMigrationsAssemblyError::DuplicateDomain(ONE));
    assert_eq!(
        error.to_string(),
        "the Forge migration domain `com.example.one` is extended twice"
    );
}

/// Two entries of one set with one name would record one history row for two migrations.
#[test]
fn a_prefixed_name_collision_is_an_error() {
    let error = ForgeMigrations::new()
        .extend(
            ForgeMigrationSet::new(ONE, Vec::new())
                .entry(Named("m1"))
                .entry(Named("m1")),
        )
        .plan()
        .err()
        .expect("m1 twice");
    assert_eq!(
        error,
        ForgeMigrationsAssemblyError::DuplicateEntry {
            domain: ONE,
            entry: "m1".to_owned()
        }
    );
    // The same entry name under two domains is two names.
    let names = names(
        &ForgeMigrations::new()
            .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named("m1")))
            .extend(ForgeMigrationSet::new(TWO, Vec::new()).entry(Named("m1"))),
    );
    assert_eq!(names, ["com.example.one/m1", "com.example.two/m1"]);
}

#[test]
fn entry_names_follow_the_entry_name_rule() {
    let at_limit: &'static str = "m".repeat(FORGE_ENTRY_NAME_MAX_LEN).leak();
    let over: &'static str = "m".repeat(FORGE_ENTRY_NAME_MAX_LEN + 1).leak();
    assert!(
        ForgeMigrations::new()
            .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named(at_limit)))
            .plan()
            .is_ok()
    );
    for entry in ["", "M1", "1m", "_m", "m-1", "m/1", "m 1", "m.1", over] {
        let error = ForgeMigrations::new()
            .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named(entry)))
            .plan()
            .err()
            .unwrap_or_else(|| panic!("{entry:?} accepted"));
        assert_eq!(
            error,
            ForgeMigrationsAssemblyError::InvalidEntryName {
                domain: ONE,
                entry: entry.to_owned()
            },
            "{entry:?}"
        );
    }
}

/// On `MySQL` and `PostgreSQL` the binary collation of key columns is part of the column type,
/// before `NOT NULL` and `PRIMARY KEY` (anywhere else it is a syntax error on `MySQL`); `SQLite`
/// keeps its default `BINARY`.
#[test]
fn binary_keys_are_valid_column_definitions() {
    let table = |backend| {
        Table::create()
            .table(Alias::new("aster_forge_keys"))
            .col(
                ddl::binary_key(backend, "lease_id", 191)
                    .not_null()
                    .primary_key(),
            )
            .to_owned()
    };
    let leases = table(DatabaseBackend::MySql).to_string(MysqlQueryBuilder);
    assert!(
        leases.contains(
            "`lease_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL \
             PRIMARY KEY"
        ),
        "{leases}"
    );
    let postgres = table(DatabaseBackend::Postgres).to_string(PostgresQueryBuilder);
    assert!(
        postgres.contains("\"lease_id\" varchar(191) COLLATE \"C\" NOT NULL PRIMARY KEY"),
        "{postgres}"
    );
    let sqlite = table(DatabaseBackend::Sqlite).to_string(SqliteQueryBuilder);
    assert!(
        sqlite.contains("\"lease_id\" varchar(191) NOT NULL PRIMARY KEY"),
        "{sqlite}"
    );
}

/// The text size classes (#713): a short text is `varchar(n)` everywhere, a large text is
/// `mediumtext` on `MySQL`, where `text` holds 65,535 bytes, and `text` elsewhere.
#[test]
fn text_size_classes_render_per_backend() {
    let table = |backend| {
        Table::create()
            .table(Alias::new("aster_forge_docs"))
            .col(ddl::short_text("title", 255).not_null())
            .col(ddl::large_text(backend, "body").not_null())
            .to_owned()
    };
    let mysql = table(DatabaseBackend::MySql).to_string(MysqlQueryBuilder);
    assert!(mysql.contains("`title` varchar(255) NOT NULL"), "{mysql}");
    assert!(mysql.contains("`body` mediumtext NOT NULL"), "{mysql}");
    let postgres = table(DatabaseBackend::Postgres).to_string(PostgresQueryBuilder);
    assert!(
        postgres.contains("\"title\" varchar(255) NOT NULL"),
        "{postgres}"
    );
    assert!(postgres.contains("\"body\" text NOT NULL"), "{postgres}");
    let sqlite = table(DatabaseBackend::Sqlite).to_string(SqliteQueryBuilder);
    assert!(
        sqlite.contains("\"title\" varchar(255) NOT NULL"),
        "{sqlite}"
    );
    assert!(sqlite.contains("\"body\" text NOT NULL"), "{sqlite}");
}
