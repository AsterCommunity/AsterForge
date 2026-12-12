#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use std::path::Path;

use aster_forge_db::schema::TableSpec;

use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectOptions, Database, DatabaseBackend, DatabaseConnection};

use super::{Snapshot, SnapshotMode, check};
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

/// Whether [`set`] appends the `ADD_NOTE` entry after `create`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    Added,
    Absent,
}

fn set(create: CreateForgeTable, note: Note) -> ForgeMigrationSet {
    let set = ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<snap::Entity>()]).entry(create);
    match note {
        Note::Added => set.entry(ADD_NOTE),
        Note::Absent => set,
    }
}

async fn sqlite() -> DatabaseConnection {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    Database::connect(options).await.expect("sqlite")
}

/// Whether the check passes for `set` against the snapshots in `directory`.
async fn passes(directory: &Path, set: ForgeMigrationSet, mode: SnapshotMode) -> bool {
    let directory = directory.to_owned();
    tokio::spawn(async move {
        let required = ForgeMigrations::new();
        check(
            &sqlite().await,
            &sqlite().await,
            &required,
            &[set],
            &directory,
            mode,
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
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/ci/stamp-schema-snapshots.py");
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
        !passes(directory, set(CREATE, Note::Absent), SnapshotMode::Check).await,
        "no snapshot yet"
    );
    assert!(
        passes(directory, set(CREATE, Note::Absent), SnapshotMode::Update).await,
        "update writes it"
    );
    assert!(passes(directory, set(CREATE, Note::Absent), SnapshotMode::Check).await);
    // A renamed entry leaves the schema as it was, but the entry list differs: regenerate.
    assert!(
        !passes(
            directory,
            set(CREATE_RENAMED, Note::Absent),
            SnapshotMode::Check
        )
        .await
    );
    // An edit fails until the snapshot is regenerated; before a release that is allowed.
    assert!(
        !passes(
            directory,
            set(CREATE_EDITED, Note::Absent),
            SnapshotMode::Check
        )
        .await
    );
    assert!(
        passes(
            directory,
            set(CREATE_EDITED, Note::Absent),
            SnapshotMode::Update
        )
        .await
    );
    assert!(
        passes(
            directory,
            set(CREATE_EDITED, Note::Absent),
            SnapshotMode::Check
        )
        .await
    );
    // A new entry changes the entry list: regenerate.
    assert!(
        !passes(
            directory,
            set(CREATE_EDITED, Note::Added),
            SnapshotMode::Check
        )
        .await
    );
    assert!(
        passes(
            directory,
            set(CREATE_EDITED, Note::Added),
            SnapshotMode::Update
        )
        .await
    );
    assert!(
        passes(
            directory,
            set(CREATE_EDITED, Note::Added),
            SnapshotMode::Check
        )
        .await
    );
}

#[tokio::test]
async fn after_a_release_an_edit_fails_and_a_change_needs_a_new_entry() {
    let directory = aster_forge_test::temp::TestTempDir::new("snapshot-released");
    let directory = directory.path();
    assert!(passes(directory, set(CREATE, Note::Absent), SnapshotMode::Update).await);
    stamp(directory);
    assert!(
        passes(directory, set(CREATE, Note::Absent), SnapshotMode::Check).await,
        "a stamped snapshot holds"
    );
    // Editing the released entry fails, also with update and also beside a new entry.
    for mode in [SnapshotMode::Check, SnapshotMode::Update] {
        assert!(
            !passes(directory, set(CREATE_EDITED, Note::Absent), mode).await,
            "edit, {mode:?}"
        );
        assert!(
            !passes(directory, set(CREATE_EDITED, Note::Added), mode).await,
            "edit + entry, {mode:?}"
        );
    }
    // Renaming, removing or reordering a released entry fails.
    assert!(
        !passes(
            directory,
            set(CREATE_RENAMED, Note::Absent),
            SnapshotMode::Update
        )
        .await,
        "renamed"
    );
    assert!(
        !passes(
            directory,
            ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<snap::Entity>()]),
            SnapshotMode::Update
        )
        .await,
        "removed"
    );
    // A new entry: fails until regenerated, which keeps the released schema.
    assert!(!passes(directory, set(CREATE, Note::Added), SnapshotMode::Check).await);
    assert!(passes(directory, set(CREATE, Note::Added), SnapshotMode::Update).await);
    assert!(passes(directory, set(CREATE, Note::Added), SnapshotMode::Check).await);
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
    assert!(passes(directory, set(CREATE, Note::Absent), SnapshotMode::Update).await);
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
    assert!(
        !passes(directory, grown(), SnapshotMode::Check).await,
        "no snapshot yet"
    );
    assert!(
        passes(directory, grown(), SnapshotMode::Update).await,
        "update writes it"
    );
    assert!(passes(directory, grown(), SnapshotMode::Check).await);
    let text = std::fs::read_to_string(directory.join("sqlite").join(format!("{EXTRA}.sql")))
        .expect("snapshot");
    assert!(
        text.contains("/m1_create (released)\n-- entry com.astercosm.forge.test.snapshot/m2_create_extra\n-- released schema\n-- current schema\n"),
        "the new table shipped empty:\n{text}"
    );
    // A released table's snapshot is never regenerated from scratch.
    std::fs::remove_file(snapshot(directory)).expect("remove");
    assert!(
        !passes(directory, grown(), SnapshotMode::Update).await,
        "missing released snapshot"
    );
}

#[tokio::test]
async fn a_stray_snapshot_fails() {
    let directory = aster_forge_test::temp::TestTempDir::new("snapshot-stray");
    let directory = directory.path();
    assert!(passes(directory, set(CREATE, Note::Absent), SnapshotMode::Update).await);
    std::fs::write(
        directory.join("sqlite/aster_forge_gone.sql"),
        "-- current schema\n",
    )
    .expect("stray");
    assert!(!passes(directory, set(CREATE, Note::Absent), SnapshotMode::Check).await);
    assert!(!passes(directory, set(CREATE, Note::Absent), SnapshotMode::Update).await);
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
