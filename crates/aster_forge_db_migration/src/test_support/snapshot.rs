//! [`assert_schema_snapshot`]: each table of a domain's migration set matches the snapshot
//! committed in the domain crate, per backend, and released entries never change.
//!
//! A snapshot (`<crate>/schema/<backend>/<table>.sql`) records the entries of the set that produced
//! it, in order, each marked `(released)` once a release shipped it, then the table's
//! [`SchemaCapture`] after the released entries (`-- released schema`) and after all of them
//! (`-- current schema`). The release workflow stamps the marks (`scripts/ci/stamp-schema-snapshots.py`);
//! nothing else writes them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aster_forge_db::schema::TableSpec;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait as _, DatabaseBackend, DatabaseConnection, Statement,
};

use super::capture::{SchemaCapture, capture_schema};
use super::forge_tables;
use crate::forge::requirements::run_order;
use crate::{ForgeMigrationSet, ForgeMigrations};

/// Set to `1` to write the snapshots instead of comparing them. A released schema is never
/// rewritten: a change to it fails either way.
pub const UPDATE_VARIABLE: &str = "ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS";

const ENTRY: &str = "-- entry ";
const RELEASED_MARK: &str = " (released)";
const RELEASED: &str = "-- released schema";
const CURRENT: &str = "-- current schema";

/// Asserts that each table the `sets` of one crate declare matches its snapshot in `directory`
/// (`<directory>/<backend>/<table>.sql`), on the backend of `current` and `released`, two empty
/// databases. The sets of other crates that `sets` require (`required`, usually none) run first on
/// both and are not compared. All entries of `sets` run on `current`, the released ones on
/// `released`:
///
/// - the entry list in a table's snapshot must be its set's (names and order);
/// - the schema after the released entries must equal the snapshot's released schema, so an edit
///   to a released entry fails, with or without a new entry beside it;
/// - the schema after all entries must equal the snapshot's current schema. Before an entry is
///   released, regenerate the snapshot with `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`; once every
///   entry is released, a schema change needs a new entry (`AddForgeColumns`, `CreateForgeTable`);
/// - every snapshot file in the directory belongs to a table of `sets` (pass all of the crate's
///   sets: a snapshot without its table is a removed or renamed table).
///
/// With the variable set, the snapshots are rewritten (entries, current schema), keeping the marks
/// and the released schema, which must still match.
///
/// # Panics
///
/// On any mismatch, a missing or malformed snapshot, or a failed migration or catalog query.
pub async fn assert_schema_snapshot(
    current: &DatabaseConnection,
    released: &DatabaseConnection,
    required: ForgeMigrations,
    sets: impl IntoIterator<Item = ForgeMigrationSet>,
    directory: &Path,
) {
    let update = std::env::var(UPDATE_VARIABLE).is_ok_and(|value| value == "1");
    check(
        current,
        released,
        &required,
        &sets.into_iter().collect::<Vec<_>>(),
        directory,
        update,
    )
    .await;
}

async fn check(
    current: &DatabaseConnection,
    released: &DatabaseConnection,
    required: &ForgeMigrations,
    sets: &[ForgeMigrationSet],
    directory: &Path,
    update: bool,
) {
    let backend = current.get_database_backend();
    assert_eq!(
        released.get_database_backend(),
        backend,
        "both databases use one backend"
    );
    let backend_directory = directory.join(backend_name(backend));
    let declared: Vec<&str> = sets
        .iter()
        .flat_map(|set| set.tables().iter().map(TableSpec::table))
        .collect();
    stray_files(&backend_directory, &declared);
    // The sets share the two databases, in the order a product runs them.
    let ordered = run_order(required.sets.iter().chain(sets))
        .unwrap_or_else(|error| panic!("the sets do not assemble: {error}"));
    let mut failures = Vec::new();
    for set in &ordered {
        if !sets.iter().any(|own| own.domain() == set.domain()) {
            run(current, set.entries()).await;
            run(released, set.entries()).await;
            continue;
        }
        check_set(
            current,
            released,
            set,
            &backend_directory,
            update,
            &mut failures,
        )
        .await;
    }
    if backend == DatabaseBackend::Sqlite {
        undeclared_requirements(current, &ordered, &mut failures).await;
    }
    assert!(
        failures.is_empty(),
        "schema snapshots ({backend:?}):\n{}",
        failures.join("\n")
    );
}

/// Fails each foreign key to a table of a domain its set does not require. Such a key works
/// wherever the parent's domain happens to run first, and breaks in a product that does not extend
/// it. The entries are the same on every backend, so the check reads `SQLite`'s catalog only.
async fn undeclared_requirements(
    db: &DatabaseConnection,
    sets: &[&ForgeMigrationSet],
    failures: &mut Vec<String>,
) {
    let domain_of = |table: &str| {
        sets.iter()
            .find(|set| set.tables().iter().any(|spec| spec.table() == table))
            .map(|set| set.domain())
    };
    for set in sets {
        for table in set.tables().iter().map(TableSpec::table) {
            let rows = db
                .query_all_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "SELECT DISTINCT \"table\" FROM pragma_foreign_key_list(?)",
                    [table.into()],
                ))
                .await
                .unwrap_or_else(|error| panic!("foreign keys of {table}: {error}"));
            for row in rows {
                let parent: String = row
                    .try_get_by_index(0)
                    .unwrap_or_else(|error| panic!("parent of {table}: {error}"));
                let declared = domain_of(&parent)
                    .is_some_and(|domain| domain == set.domain() || set.requires.contains(domain));
                if !declared {
                    failures.push(format!(
                        "{table} has a foreign key to {parent}, but its set ({}) does not require \
                         that table's domain; add `.requires(..)` to the set",
                        set.domain()
                    ));
                }
            }
        }
    }
}

async fn check_set(
    current: &DatabaseConnection,
    released: &DatabaseConnection,
    set: &ForgeMigrationSet,
    backend_directory: &Path,
    update: bool,
    failures: &mut Vec<String>,
) {
    let domain = set.domain().to_string();
    let entries: Vec<String> = set
        .entries()
        .iter()
        .map(|entry| format!("{domain}/{}", entry.name()))
        .collect();
    let snapshots: Vec<(&str, PathBuf, Option<Snapshot>)> = set
        .tables()
        .iter()
        .map(|table| {
            let path = backend_directory.join(format!("{}.sql", table.table()));
            let snapshot = std::fs::read_to_string(&path).ok().map(|text| {
                Snapshot::parse(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            });
            (table.table(), path, snapshot)
        })
        .collect();
    let released_count = released_prefix(&entries, &snapshots);
    run(current, set.entries()).await;
    run(released, &set.entries()[..released_count]).await;
    let released_tables = if released_count > 0 {
        forge_tables(released).await
    } else {
        Vec::new()
    };
    for (table, path, snapshot) in snapshots {
        let current_capture = capture_schema(current, table).await;
        // A table the released entries did not create (added after the release) shipped empty.
        let released_capture = if released_count == 0 {
            None
        } else if released_tables.iter().any(|name| name == table) {
            Some(capture_schema(released, table).await)
        } else {
            Some(SchemaCapture::from_lines(table, Vec::new()))
        };
        let table = Table {
            path,
            entries: &entries,
            released_count,
            current: current_capture,
            released: released_capture,
        };
        failures.extend(table.compare(snapshot, update));
    }
}

/// How many entries of the set are released: the same prefix in every table's snapshot (the
/// release stamps the whole set), with the released names still the set's first entries, in
/// order (the history records them).
fn released_prefix(entries: &[String], snapshots: &[(&str, PathBuf, Option<Snapshot>)]) -> usize {
    let recorded: Vec<(&PathBuf, &Snapshot)> = snapshots
        .iter()
        .filter_map(|(_, path, snapshot)| snapshot.as_ref().map(|snapshot| (path, snapshot)))
        .collect();
    let count = |snapshot: &Snapshot| snapshot.released.iter().filter(|mark| **mark).count();
    let released_count = recorded.first().map_or(0, |(_, snapshot)| count(snapshot));
    for (path, snapshot) in &recorded {
        assert!(
            count(snapshot) == released_count,
            "{}: the released entries are the same for every table of a set",
            path.display()
        );
        assert!(
            snapshot.entries.get(..released_count) == entries.get(..released_count),
            "{}: released entries {:?} are never renamed, removed or reordered; the set has \
             {entries:?}",
            path.display(),
            &snapshot.entries[..released_count.min(snapshot.entries.len())]
        );
    }
    released_count
}

/// One table of a set, captured after all entries and after the released ones (empty when the
/// released entries did not create it).
struct Table<'a> {
    path: PathBuf,
    entries: &'a [String],
    released_count: usize,
    current: SchemaCapture,
    released: Option<SchemaCapture>,
}

impl Table<'_> {
    /// Compares the table with its `snapshot`, or writes the snapshot when `update`; the failure,
    /// if any.
    fn compare(self, snapshot: Option<Snapshot>, update: bool) -> Option<String> {
        let path = self.path.display();
        let recorded_released = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.released_schema.clone());
        if let (Some(captured), Some(recorded)) = (&self.released, &recorded_released)
            && captured.lines() != recorded.as_slice()
        {
            return Some(format!(
                "{path}: a released entry changed the schema it shipped; released entries never \
                 change, a change is a new entry (AddForgeColumns, CreateForgeTable). - snapshot, \
                 + now:\n{}",
                diff(recorded, captured.lines())
            ));
        }
        // The released schema the snapshot keeps: the recorded one, or empty for a table added
        // after the release. A released table without a snapshot has none to keep.
        let released_schema = match (recorded_released, &self.released) {
            (Some(recorded), _) => Some(recorded),
            (None, None) => None,
            (None, Some(captured)) if captured.lines().is_empty() => Some(Vec::new()),
            (None, Some(_)) => {
                return Some(format!(
                    "{path}: the snapshot of a released table is missing; restore it, a \
                     regenerated one would not know the schema it shipped"
                ));
            }
        };
        let Some(snapshot) = snapshot.filter(|_| !update) else {
            if update {
                write(
                    &self.path,
                    self.entries,
                    self.released_count,
                    released_schema.as_deref(),
                    &self.current,
                );
                return None;
            }
            return Some(format!(
                "{path}: no snapshot; create it with {UPDATE_VARIABLE}=1"
            ));
        };
        if snapshot.entries != self.entries {
            return Some(format!(
                "{path}: the snapshot lists {:?}, the set has {:?}; regenerate it with \
                 {UPDATE_VARIABLE}=1 (released entries are never renamed, removed or reordered)",
                snapshot.entries, self.entries
            ));
        }
        if self.current.lines() != snapshot.current_schema.as_slice() {
            let advice = if self.released_count == self.entries.len() {
                "every entry is released, so a schema change needs a new entry (AddForgeColumns, \
                 CreateForgeTable)"
            } else {
                "if the change is intended, regenerate the snapshot"
            };
            return Some(format!(
                "{path}: the schema differs from the snapshot; {advice} ({UPDATE_VARIABLE}=1). \
                 - snapshot, + now:\n{}",
                diff(&snapshot.current_schema, self.current.lines())
            ));
        }
        None
    }
}

/// Runs `entries` in order, without recording them: only the schema they leave matters.
async fn run(db: &DatabaseConnection, entries: &[Arc<dyn MigrationTrait>]) {
    let manager = SchemaManager::new(db);
    for entry in entries {
        entry
            .up(&manager)
            .await
            .unwrap_or_else(|error| panic!("entry {}: {error}", entry.name()));
    }
}

fn backend_name(backend: DatabaseBackend) -> &'static str {
    match backend {
        DatabaseBackend::Postgres => "postgres",
        DatabaseBackend::MySql => "mysql",
        _ => "sqlite",
    }
}

/// Fails on a snapshot file of a table the set does not declare (a removed or renamed table).
fn stray_files(directory: &Path, tables: &[&str]) {
    let Ok(files) = std::fs::read_dir(directory) else {
        return;
    };
    for file in files {
        let path = file
            .unwrap_or_else(|error| panic!("{}: {error}", directory.display()))
            .path();
        let table = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        assert!(
            tables.contains(&table),
            "{}: no declared table {table}; a released table is never removed or renamed",
            path.display()
        );
    }
}

fn diff(snapshot: &[String], now: &[String]) -> String {
    let before = SchemaCapture::from_lines("", snapshot.to_vec());
    let after = SchemaCapture::from_lines("", now.to_vec());
    before.diff(&after)
}

/// A parsed snapshot file.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    entries: Vec<String>,
    released: Vec<bool>,
    released_schema: Option<Vec<String>>,
    current_schema: Vec<String>,
}

impl Snapshot {
    fn parse(text: &str) -> Result<Self, String> {
        let mut snapshot = Self {
            entries: Vec::new(),
            released: Vec::new(),
            released_schema: None,
            current_schema: Vec::new(),
        };
        let mut section: Option<&mut Vec<String>> = None;
        let mut seen_current = false;
        let mut released_schema = None;
        let mut in_released = false;
        for line in text.lines() {
            if let Some(entry) = line.strip_prefix(ENTRY) {
                if in_released || seen_current {
                    return Err(format!("entry after the schema: {line}"));
                }
                let (name, released) = match entry.strip_suffix(RELEASED_MARK) {
                    Some(name) => (name, true),
                    None => (entry, false),
                };
                if snapshot.released.last() == Some(&false) && released {
                    return Err(format!("{name} is released after an unreleased entry"));
                }
                snapshot.entries.push(name.to_owned());
                snapshot.released.push(released);
            } else if line == RELEASED {
                if released_schema.is_some() || seen_current {
                    return Err(format!("a misplaced `{RELEASED}` section"));
                }
                released_schema = Some(Vec::new());
                in_released = true;
                section = None;
            } else if line == CURRENT {
                in_released = false;
                seen_current = true;
                section = Some(&mut snapshot.current_schema);
            } else if line.starts_with("--") {
                // A comment of the header.
            } else if let Some(lines) = released_schema.as_mut().filter(|_| in_released) {
                lines.push(line.to_owned());
            } else if let Some(lines) = section.as_mut() {
                lines.push(line.to_owned());
            } else if !line.is_empty() {
                return Err(format!("a line outside a schema section: {line}"));
            }
        }
        if !seen_current {
            return Err(format!("no `{CURRENT}` section"));
        }
        let any_released = snapshot.released.iter().any(|mark| *mark);
        if any_released != released_schema.is_some() {
            return Err(format!(
                "a `{RELEASED}` section exactly when an entry is released"
            ));
        }
        snapshot.released_schema = released_schema;
        Ok(snapshot)
    }
}

/// Writes a snapshot: the entries (the first `released` marked), the recorded released schema, and
/// the current schema.
fn write(
    path: &Path,
    entries: &[String],
    released: usize,
    released_schema: Option<&[String]>,
    current: &SchemaCapture,
) {
    let mut text = format!(
        "-- Schema of {} as test_support::capture_schema reports it, after the entries below.\n\
         -- Generated: {UPDATE_VARIABLE}=1. Entries marked (released) shipped; the release workflow \
         marks them\n-- and records the released schema, which never changes.\n",
        current.table()
    );
    for (index, entry) in entries.iter().enumerate() {
        let mark = if index < released { RELEASED_MARK } else { "" };
        let _ = writeln!(text, "{ENTRY}{entry}{mark}");
    }
    if let Some(lines) = released_schema {
        let _ = writeln!(text, "{RELEASED}");
        for line in lines {
            let _ = writeln!(text, "{line}");
        }
    }
    let _ = writeln!(text, "{CURRENT}");
    for line in current.lines() {
        let _ = writeln!(text, "{line}");
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .unwrap_or_else(|error| panic!("{}: {error}", parent.display()));
    }
    std::fs::write(path, text).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}

// The check runs on SQLite, so these cases, the parser's included, need its driver.
#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use std::path::Path;

    use aster_forge_db::schema::{ReverseDns, TableSpec};
    use sea_orm_migration::prelude::*;
    use sea_orm_migration::sea_orm::{
        ConnectOptions, Database, DatabaseBackend, DatabaseConnection,
    };

    use super::{Snapshot, check};
    use crate::{
        AddForgeColumns, AddedColumn, CreateForgeTable, ForgeMigrationSet, ForgeMigrations,
        ForgeTableName,
    };

    const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.snapshot");
    const TABLE: &str = "aster_forge_snap";
    const EXTRA: &str = "aster_forge_snap_extra";

    /// The table's entity: only its name and columns matter here (`TableSpec`).
    mod snap {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "aster_forge_snap")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// A second table of the set, added after its first release.
    mod extra {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "aster_forge_snap_extra")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    fn create(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new(TABLE))
            .if_not_exists()
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .primary_key(),
            )
            .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
            .to_owned()
    }

    /// The same entry, edited: `name` grew.
    fn create_edited(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new(TABLE))
            .if_not_exists()
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(Alias::new("name"))
                    .string_len(128)
                    .not_null(),
            )
            .to_owned()
    }

    fn create_extra(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new(EXTRA))
            .if_not_exists()
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .primary_key(),
            )
            .to_owned()
    }

    fn note(_: DatabaseBackend) -> Vec<AddedColumn> {
        vec![AddedColumn::nullable("note", ColumnType::Text)]
    }

    const CREATE: CreateForgeTable =
        CreateForgeTable::new("m1_create", ForgeTableName::new(TABLE), create, &[]);
    const CREATE_EDITED: CreateForgeTable =
        CreateForgeTable::new("m1_create", ForgeTableName::new(TABLE), create_edited, &[]);
    const ADD_NOTE: AddForgeColumns =
        AddForgeColumns::new("m2_add_note", ForgeTableName::new(TABLE), note, &[]);
    const CREATE_EXTRA: CreateForgeTable = CreateForgeTable::new(
        "m2_create_extra",
        ForgeTableName::new(EXTRA),
        create_extra,
        &[],
    );
    const CREATE_RENAMED: CreateForgeTable =
        CreateForgeTable::new("m1_create_table", ForgeTableName::new(TABLE), create, &[]);

    fn set(create: CreateForgeTable, add: bool) -> ForgeMigrationSet {
        let set =
            ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<snap::Entity>()]).entry(create);
        if add { set.entry(ADD_NOTE) } else { set }
    }

    async fn sqlite() -> DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        Database::connect(options).await.expect("sqlite")
    }

    /// Whether the check passes for `set` against the snapshots in `directory`.
    async fn passes(directory: &Path, set: ForgeMigrationSet, update: bool) -> bool {
        let directory = directory.to_owned();
        tokio::spawn(async move {
            let required = ForgeMigrations::new();
            check(
                &sqlite().await,
                &sqlite().await,
                &required,
                &[set],
                &directory,
                update,
            )
            .await;
        })
        .await
        .is_ok()
    }

    fn snapshot(directory: &Path) -> std::path::PathBuf {
        directory.join("sqlite").join(format!("{TABLE}.sql"))
    }

    /// Stamps the snapshot as the release workflow does: with its script.
    fn stamp(directory: &Path) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/ci/stamp-schema-snapshots.py");
        let status = std::process::Command::new("python3")
            .arg(script)
            .arg("--snapshot")
            .arg(snapshot(directory))
            .status()
            .expect("python3");
        assert!(status.success(), "the stamp script failed");
    }

    #[tokio::test]
    async fn before_a_release_a_snapshot_is_created_and_regenerated_freely() {
        let directory = aster_forge_test::temp::TestTempDir::new("snapshot-unreleased");
        let directory = directory.path();
        assert!(
            !passes(directory, set(CREATE, false), false).await,
            "no snapshot yet"
        );
        assert!(
            passes(directory, set(CREATE, false), true).await,
            "update writes it"
        );
        assert!(passes(directory, set(CREATE, false), false).await);
        // A renamed entry leaves the schema as it was, but the entry list differs: regenerate.
        assert!(!passes(directory, set(CREATE_RENAMED, false), false).await);
        // An edit fails until the snapshot is regenerated; before a release that is allowed.
        assert!(!passes(directory, set(CREATE_EDITED, false), false).await);
        assert!(passes(directory, set(CREATE_EDITED, false), true).await);
        assert!(passes(directory, set(CREATE_EDITED, false), false).await);
        // A new entry changes the entry list: regenerate.
        assert!(!passes(directory, set(CREATE_EDITED, true), false).await);
        assert!(passes(directory, set(CREATE_EDITED, true), true).await);
        assert!(passes(directory, set(CREATE_EDITED, true), false).await);
    }

    #[tokio::test]
    async fn after_a_release_an_edit_fails_and_a_change_needs_a_new_entry() {
        let directory = aster_forge_test::temp::TestTempDir::new("snapshot-released");
        let directory = directory.path();
        assert!(passes(directory, set(CREATE, false), true).await);
        stamp(directory);
        assert!(
            passes(directory, set(CREATE, false), false).await,
            "a stamped snapshot holds"
        );
        // Editing the released entry fails, also with update and also beside a new entry.
        for update in [false, true] {
            assert!(
                !passes(directory, set(CREATE_EDITED, false), update).await,
                "edit, update={update}"
            );
            assert!(
                !passes(directory, set(CREATE_EDITED, true), update).await,
                "edit + entry, update={update}"
            );
        }
        // Renaming, removing or reordering a released entry fails.
        assert!(
            !passes(directory, set(CREATE_RENAMED, false), true).await,
            "renamed"
        );
        assert!(
            !passes(
                directory,
                ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<snap::Entity>()]),
                true
            )
            .await,
            "removed"
        );
        // A new entry: fails until regenerated, which keeps the released schema.
        assert!(!passes(directory, set(CREATE, true), false).await);
        assert!(passes(directory, set(CREATE, true), true).await);
        assert!(passes(directory, set(CREATE, true), false).await);
        let text = std::fs::read_to_string(snapshot(directory)).expect("snapshot");
        assert!(text.contains("-- entry com.astercosm.forge.test.snapshot/m1_create (released)\n"));
        assert!(text.contains("-- entry com.astercosm.forge.test.snapshot/m2_add_note\n"));
        let (header, current) = text.split_once("-- current schema").expect("sections");
        let (_, released) = header
            .split_once("-- released schema")
            .expect("released section");
        assert!(
            !released.contains("\"note\""),
            "the released schema stays as shipped"
        );
        assert!(
            current.contains("\"note\""),
            "the current schema has the new column"
        );
    }

    #[tokio::test]
    async fn a_table_added_after_a_release_shipped_empty() {
        let directory = aster_forge_test::temp::TestTempDir::new("snapshot-added-table");
        let directory = directory.path();
        assert!(passes(directory, set(CREATE, false), true).await);
        stamp(directory);
        let grown = || {
            ForgeMigrationSet::new(
                DOMAIN,
                vec![
                    TableSpec::of::<snap::Entity>(),
                    TableSpec::of::<extra::Entity>(),
                ],
            )
            .entry(CREATE)
            .entry(CREATE_EXTRA)
        };
        assert!(!passes(directory, grown(), false).await, "no snapshot yet");
        assert!(passes(directory, grown(), true).await, "update writes it");
        assert!(passes(directory, grown(), false).await);
        let text = std::fs::read_to_string(directory.join("sqlite").join(format!("{EXTRA}.sql")))
            .expect("snapshot");
        assert!(
            text.contains("/m1_create (released)\n-- entry com.astercosm.forge.test.snapshot/m2_create_extra\n-- released schema\n-- current schema\n"),
            "the new table shipped empty:\n{text}"
        );
        // A released table's snapshot is never regenerated from scratch.
        std::fs::remove_file(snapshot(directory)).expect("remove");
        assert!(
            !passes(directory, grown(), true).await,
            "missing released snapshot"
        );
    }

    #[tokio::test]
    async fn a_stray_snapshot_fails() {
        let directory = aster_forge_test::temp::TestTempDir::new("snapshot-stray");
        let directory = directory.path();
        assert!(passes(directory, set(CREATE, false), true).await);
        std::fs::write(
            directory.join("sqlite/aster_forge_gone.sql"),
            "-- current schema\n",
        )
        .expect("stray");
        assert!(!passes(directory, set(CREATE, false), false).await);
        assert!(!passes(directory, set(CREATE, false), true).await);
    }

    const ONE_RELEASED: &str = "-- header\n-- entry d/m1 (released)\n-- entry d/m2\n\
                                -- released schema\ncolumn a\n-- current schema\ncolumn a\ncolumn b\n";

    #[test]
    fn a_snapshot_parses_into_entries_marks_and_sections() {
        let snapshot = Snapshot::parse(ONE_RELEASED).expect("parses");
        assert_eq!(snapshot.entries, ["d/m1", "d/m2"]);
        assert_eq!(snapshot.released, [true, false]);
        assert_eq!(
            snapshot.released_schema.as_deref(),
            Some(&["column a".to_owned()][..])
        );
        assert_eq!(snapshot.current_schema, ["column a", "column b"]);
        let unreleased =
            Snapshot::parse("-- entry d/m1\n-- current schema\ncolumn a\n").expect("parses");
        assert_eq!(unreleased.released_schema, None);
        let shipped_empty = Snapshot::parse(
            "-- entry d/m1 (released)\n-- released schema\n-- current schema\ncolumn a\n",
        )
        .expect("parses");
        assert_eq!(shipped_empty.released_schema, Some(Vec::new()));
    }

    #[test]
    fn malformed_snapshots_are_refused() {
        for (text, problem) in [
            ("-- entry d/m1\ncolumn a\n", "outside a schema section"),
            ("-- entry d/m1\n", "no `-- current schema`"),
            (
                "-- entry d/m1\n-- entry d/m2 (released)\n-- released schema\na\n-- current schema\na\n",
                "after an unreleased",
            ),
            (
                "-- entry d/m1 (released)\n-- current schema\na\n",
                "exactly when",
            ),
            (
                "-- entry d/m1\n-- released schema\na\n-- current schema\na\n",
                "exactly when",
            ),
            (
                "-- entry d/m1\n-- current schema\na\n-- entry d/m2\n",
                "entry after the schema",
            ),
            (
                "-- entry d/m1 (released)\n-- current schema\na\n-- released schema\na\n",
                "misplaced",
            ),
        ] {
            let error = Snapshot::parse(text).expect_err(text);
            assert!(error.contains(problem), "{text}: {error}");
        }
    }
}
