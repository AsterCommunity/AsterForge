//! The import of a product's legacy `background_tasks` table.

#![expect(
    clippy::too_many_lines,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::ddl::timestamp;
use aster_forge_db_migration::legacy::{LegacyImportError, LegacyImportOutcome};
use sea_orm::ConnectionTrait as _;
use sea_orm_migration::SchemaManager;
use sea_orm_migration::sea_orm::sea_query::{Alias, ColumnDef, Query, Table};

use super::executor::lane;
use super::*;
use crate::legacy::{LegacyTaskTable, SubjectColumn, import_tasks};
use crate::{ProcessingToken, TaskFailureRetry, TaskPhase};

pub(super) async fn contract(backend: Backend) {
    tasks_keep_their_ids_states_and_history(backend).await;
    a_missing_or_misnamed_table_is_reported(backend).await;
    an_id_another_namespace_holds_is_a_conflict(backend).await;
}

/// A legacy task whose id a task of another namespace already holds is refused as a conflict on
/// `id`, before anything is written.
async fn an_id_another_namespace_holds_is_a_conflict(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let store = tasks.at(at(0));
    let other = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store
            .enqueue_in(txn, &OTHER_NAMESPACE, task("archive"))
            .await
    })
    .await
    .expect("enqueue");
    let crate::queue::ensure::TaskEnqueueOutcome::Inserted(other) = other else {
        panic!("{other:?}")
    };
    let manager = SchemaManager::new(&tasks.db);
    create_legacy(&tasks.db, None).await;
    insert_legacy(&tasks.db, &legacy(other.row.id, "pending")).await;
    insert_legacy(&tasks.db, &legacy(other.row.id + 100, "pending")).await;
    let error = import_tasks(&manager, &LEGACY)
        .await
        .expect_err("a conflict");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &["id".to_owned()]
        ),
        "{error:?}"
    );
    let mine = tasks
        .store
        .list(
            &NAMESPACE,
            &crate::queue::store::query::TaskListFilter::default(),
            None,
            page(10),
        )
        .await
        .expect("list");
    assert!(mine.tasks().is_empty(), "nothing was written: {mine:?}");
    tasks.close().await;
}

const LEGACY: LegacyTaskTable = LegacyTaskTable {
    table: "background_tasks",
    namespace: NAMESPACE,
    subject: &[
        SubjectColumn::new("team_id", "team:"),
        SubjectColumn::new("creator_user_id", "user:"),
    ],
};

/// The template's table, as both products created it, with Drive's ownership columns;
/// `without` leaves one column out.
async fn create_legacy(db: &DatabaseConnection, without: Option<&str>) {
    let backend = db.get_database_backend();
    let text = |name: &'static str| ColumnDef::new(Alias::new(name)).text().null().to_owned();
    let big = |name: &'static str| {
        ColumnDef::new(Alias::new(name))
            .big_integer()
            .null()
            .to_owned()
    };
    let columns = vec![
        ColumnDef::new(Alias::new("id"))
            .big_integer()
            .not_null()
            .auto_increment()
            .primary_key()
            .to_owned(),
        ColumnDef::new(Alias::new("kind"))
            .string_len(64)
            .not_null()
            .to_owned(),
        ColumnDef::new(Alias::new("status"))
            .string_len(32)
            .not_null()
            .to_owned(),
        big("creator_user_id"),
        big("team_id"),
        ColumnDef::new(Alias::new("display_name"))
            .string_len(255)
            .not_null()
            .to_owned(),
        ColumnDef::new(Alias::new("dedupe_key"))
            .string_len(191)
            .null()
            .to_owned(),
        ColumnDef::new(Alias::new("payload_json"))
            .text()
            .not_null()
            .to_owned(),
        text("result_json"),
        text("runtime_json"),
        text("steps_json"),
        ColumnDef::new(Alias::new("progress_current"))
            .big_integer()
            .not_null()
            .to_owned(),
        ColumnDef::new(Alias::new("progress_total"))
            .big_integer()
            .not_null()
            .to_owned(),
        ColumnDef::new(Alias::new("status_text"))
            .string_len(255)
            .null()
            .to_owned(),
        ColumnDef::new(Alias::new("attempt_count"))
            .integer()
            .not_null()
            .to_owned(),
        ColumnDef::new(Alias::new("max_attempts"))
            .integer()
            .not_null()
            .to_owned(),
        timestamp(backend, "next_run_at").not_null().to_owned(),
        ColumnDef::new(Alias::new("processing_token"))
            .big_integer()
            .not_null()
            .to_owned(),
        timestamp(backend, "processing_started_at")
            .null()
            .to_owned(),
        timestamp(backend, "last_heartbeat_at").null().to_owned(),
        timestamp(backend, "lease_expires_at").null().to_owned(),
        timestamp(backend, "started_at").null().to_owned(),
        timestamp(backend, "finished_at").null().to_owned(),
        text("last_error"),
        ColumnDef::new(Alias::new("failure_can_retry"))
            .boolean()
            .null()
            .to_owned(),
        timestamp(backend, "expires_at").not_null().to_owned(),
        timestamp(backend, "created_at").not_null().to_owned(),
        timestamp(backend, "updated_at").not_null().to_owned(),
    ];
    let mut create = Table::create();
    create.table(Alias::new("background_tasks"));
    for mut column in columns {
        if Some(column.get_column_name().as_str()) != without {
            create.col(&mut column);
        }
    }
    db.execute(&create).await.expect("create the legacy table");
}

/// One legacy row.
struct Legacy {
    id: i64,
    kind: &'static str,
    status: &'static str,
    creator: Option<i64>,
    team: Option<i64>,
    token: i64,
    attempts: i32,
    lease: Option<DateTime<Utc>>,
    finished: Option<DateTime<Utc>>,
    can_retry: Option<bool>,
}

async fn insert_legacy(db: &DatabaseConnection, row: &Legacy) {
    let insert = Query::insert()
        .into_table(Alias::new("background_tasks"))
        .columns(
            [
                "id",
                "kind",
                "status",
                "creator_user_id",
                "team_id",
                "display_name",
                "dedupe_key",
                "payload_json",
                "result_json",
                "runtime_json",
                "steps_json",
                "progress_current",
                "progress_total",
                "status_text",
                "attempt_count",
                "max_attempts",
                "next_run_at",
                "processing_token",
                "processing_started_at",
                "last_heartbeat_at",
                "lease_expires_at",
                "started_at",
                "finished_at",
                "last_error",
                "failure_can_retry",
                "expires_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        )
        .values_panic([
            row.id.into(),
            row.kind.into(),
            row.status.into(),
            row.creator.into(),
            row.team.into(),
            format!("Task {}", row.id).into(),
            Some(format!("key:{}", row.id)).into(),
            r#"{"p":1}"#.into(),
            Option::<String>::None.into(),
            Some(r#"{"cursor":2}"#.to_owned()).into(),
            Some("[]".to_owned()).into(),
            2_i64.into(),
            5_i64.into(),
            Some("halfway".to_owned()).into(),
            row.attempts.into(),
            3_i32.into(),
            at(-50).into(),
            row.token.into(),
            Some(at(-40)).into(),
            Some(at(-30)).into(),
            row.lease.into(),
            Some(at(-40)).into(),
            row.finished.into(),
            Some("boom".to_owned()).into(),
            row.can_retry.into(),
            at(1000).into(),
            at(-60).into(),
            at(-20).into(),
        ])
        .to_owned();
    db.execute(&insert).await.expect("insert a legacy row");
}

fn legacy(id: i64, status: &'static str) -> Legacy {
    Legacy {
        id,
        kind: "archive",
        status,
        creator: Some(7),
        team: None,
        token: 3,
        attempts: 1,
        lease: None,
        finished: None,
        can_retry: None,
    }
}

/// Every task but the scheduled-run history is copied with its id, token, attempts, state, steps
/// and times; the lifecycle columns are made consistent; a rerun copies nothing; the store then
/// works on the imported tasks, and new tasks get later ids.
async fn tasks_keep_their_ids_states_and_history(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let manager = SchemaManager::new(&tasks.db);
    assert_eq!(
        import_tasks(&manager, &LEGACY).await.expect("no table"),
        LegacyImportOutcome::NoLegacyTable
    );
    create_legacy(&tasks.db, None).await;
    let rows = [
        legacy(5, "pending"),
        Legacy {
            team: Some(9),
            lease: Some(at(60)),
            ..legacy(6, "processing")
        },
        Legacy {
            creator: None,
            ..legacy(7, "processing")
        },
        Legacy {
            can_retry: Some(true),
            ..legacy(8, "failed")
        },
        legacy(9, "failed"),
        Legacy {
            lease: Some(at(-10)),
            finished: Some(at(-15)),
            ..legacy(10, "succeeded")
        },
        Legacy {
            kind: "system_runtime",
            finished: Some(at(-15)),
            ..legacy(11, "succeeded")
        },
        Legacy {
            finished: Some(at(-15)),
            can_retry: Some(true),
            ..legacy(12, "retry")
        },
        Legacy {
            lease: Some(at(30)),
            ..legacy(13, "canceling")
        },
    ];
    for row in &rows {
        insert_legacy(&tasks.db, row).await;
    }
    assert_eq!(
        import_tasks(&manager, &LEGACY).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 8,
            already_present: 0
        }
    );
    assert!(
        manager
            .has_table("background_tasks")
            .await
            .expect("has table"),
        "the product drops it"
    );
    assert_eq!(
        import_tasks(&manager, &LEGACY).await.expect("rerun"),
        LegacyImportOutcome::Imported {
            inserted: 0,
            already_present: 8
        }
    );

    let pending = tasks.row(5).await;
    assert_eq!(pending.namespace, NAMESPACE.as_str());
    assert_eq!(pending.kind, "archive");
    assert_eq!(pending.display_name, "Task 5");
    assert_eq!(pending.dedupe_key.as_deref(), Some("key:5"));
    assert_eq!(pending.subject.as_deref(), Some("user:7"));
    assert_eq!(pending.target, None);
    assert_eq!(pending.state_json.as_deref(), Some(r#"{"cursor":2}"#));
    assert_eq!(pending.steps_json.as_deref(), Some("[]"));
    assert_eq!((pending.progress_current, pending.progress_total), (2, 5));
    assert_eq!(pending.status_text.as_deref(), Some("halfway"));
    assert_eq!((pending.processing_token, pending.attempt_count), (3, 1));
    assert_eq!(pending.next_run_at, at(-50));
    assert_eq!((pending.created_at, pending.updated_at), (at(-60), at(-20)));
    assert_eq!(pending.started_at, Some(at(-40)));
    assert_eq!(pending.last_error.as_deref(), Some("boom"));
    assert_eq!((pending.error_code, pending.claimed_by), (None, None));
    assert_eq!(
        tasks.row(6).await.subject.as_deref(),
        Some("team:9"),
        "the team wins"
    );
    assert_eq!(tasks.row(7).await.subject, None);

    let state = |id| {
        let store = &tasks.store;
        async move {
            store
                .find(&NAMESPACE, id)
                .await
                .expect("find")
                .expect("imported")
                .state
        }
    };
    assert_eq!(state(5).await.phase, TaskPhase::Pending { due: at(-50) });
    assert_eq!(
        state(6).await.phase,
        TaskPhase::Processing {
            lease_expires_at: at(60)
        }
    );
    assert_eq!(state(6).await.token, ProcessingToken::new(3));
    assert_eq!(
        state(7).await.phase,
        TaskPhase::Processing {
            lease_expires_at: DateTime::UNIX_EPOCH
        },
        "a held task without a lease is reclaimable at once"
    );
    assert_eq!(
        state(8).await.phase,
        TaskPhase::Failed {
            finished_at: at(-20),
            retry: TaskFailureRetry::Manual
        },
        "no finish time: it finished when last written"
    );
    assert_eq!(tasks.row(8).await.finished_at, Some(at(-20)));
    assert_eq!(
        state(9).await.phase,
        TaskPhase::Failed {
            finished_at: at(-20),
            retry: TaskFailureRetry::Never
        }
    );
    assert_eq!(
        state(10).await.phase,
        TaskPhase::Succeeded {
            finished_at: at(-15)
        }
    );
    assert_eq!(
        tasks.row(10).await.lease_expires_at,
        None,
        "only a held task keeps its lease"
    );
    assert!(
        tasks
            .store
            .find(&NAMESPACE, 11)
            .await
            .expect("find")
            .is_none(),
        "the run history stays behind"
    );
    let retry = tasks.row(12).await;
    assert_eq!(
        (retry.finished_at, retry.failure_retry),
        (None, None),
        "an unfinished task has neither"
    );
    assert_eq!(
        state(13).await.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(30)
        }
    );

    // The store takes over: due and lease-less tasks are claimed (the leased ones are not yet).
    let claimed = tasks
        .at(at(0))
        .claim(&lane(&["archive"], 10, None))
        .await
        .expect("claim")
        .into_tasks();
    let mut ids: Vec<i64> = claimed.iter().map(|task| task.row.id).collect();
    ids.sort_unstable();
    assert_eq!(ids, [5, 7, 12]);
    assert!(
        claimed
            .iter()
            .all(|task| task.state.token == ProcessingToken::new(4))
    );
    let fresh = tasks.enqueue(at(1), task("archive")).await;
    assert!(
        fresh.row.id > 13,
        "new ids follow the imported ones: {}",
        fresh.row.id
    );

    // Later tasks come and go; a rerun of the import never moves the sequence back to them.
    let latest = tasks.enqueue(at(2), task("archive")).await;
    tasks
        .db
        .execute_sql("DELETE FROM aster_forge_tasks WHERE id > 13")
        .await
        .expect("delete the later tasks");
    assert_eq!(
        import_tasks(&manager, &LEGACY).await.expect("rerun"),
        LegacyImportOutcome::Imported {
            inserted: 0,
            already_present: 8
        }
    );
    let after = tasks.enqueue(at(3), task("archive")).await;
    assert!(
        after.row.id > latest.row.id,
        "no id is handed out twice: {} after {}",
        after.row.id,
        latest.row.id
    );
    tasks.close().await;
}

/// A legacy table without a template column is refused before anything is copied, and a Forge
/// table is never read as a legacy one.
async fn a_missing_or_misnamed_table_is_reported(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let manager = SchemaManager::new(&tasks.db);
    create_legacy(&tasks.db, Some("runtime_json")).await;
    let error = import_tasks(&manager, &LEGACY).await.expect_err("shape");
    assert!(
        matches!(&error, LegacyImportError::ShapeMismatch { missing, .. } if missing == &["runtime_json".to_owned()]),
        "{error:?}"
    );
    let error = import_tasks(
        &manager,
        &LegacyTaskTable {
            table: "ASTER_FORGE_tasks",
            ..LEGACY
        },
    )
    .await
    .expect_err("a Forge table");
    assert!(
        matches!(error, LegacyImportError::ForgeTable { .. }),
        "{error:?}"
    );
    tasks.close().await;
}
