//! Product columns look each entry's loaded row up once per entry, before any of its columns,
//! so a product with several columns does not repeat the lookup per cell.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aster_forge_audit::{AuditCsvLayout, AuditCsvProductColumns, AuditLogColumn};
use aster_forge_utils::csv::{ByteOrderMark, CsvCell};

use super::*;

#[derive(Debug, Clone, Copy)]
enum Column {
    Name,
    Note,
}

struct CountingRows {
    rows: HashMap<i64, String>,
    lookups: Arc<Mutex<Vec<i64>>>,
}

impl AuditCsvProductColumns for CountingRows {
    type Column = Column;
    type Batch = HashMap<i64, String>;
    type Row = String;
    type Error = std::convert::Infallible;

    fn load_batch(
        &self,
        entries: &[AuditLogEntry],
    ) -> impl std::future::Future<Output = Result<Self::Batch, Self::Error>> + Send {
        let _ = entries;
        std::future::ready(Ok(self.rows.clone()))
    }

    fn lookup<'a>(
        &self,
        rows: &'a HashMap<i64, String>,
        entry: &AuditLogEntry,
    ) -> Option<&'a String> {
        self.lookups.lock().expect("lookups").push(entry.user_id);
        rows.get(&entry.user_id)
    }

    fn cell<'a>(
        &'a self,
        column: Column,
        _entry: &'a AuditLogEntry,
        row: Option<&'a String>,
    ) -> CsvCell<'a> {
        match column {
            Column::Name => CsvCell::from(row.map(String::as_str)),
            Column::Note => CsvCell::from(row.map(|_| "loaded")),
        }
    }
}

pub(super) async fn csv_export_looks_up_each_entry_once_for_all_its_columns(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    store
        .create_many(
            accepted(vec![
                (
                    AuditLogCreate {
                        user_id: 1,
                        ..request("csv.lookup")
                    },
                    at(1, 0),
                ),
                (
                    AuditLogCreate {
                        user_id: 2,
                        ..request("csv.lookup")
                    },
                    at(2, 0),
                ),
                (
                    AuditLogCreate {
                        user_id: 3,
                        ..request("csv.lookup")
                    },
                    at(3, 0),
                ),
            ])
            .await,
        )
        .await
        .expect("fixtures");
    let lookups = Arc::new(Mutex::new(Vec::new()));
    let product = CountingRows {
        rows: HashMap::from([(1, "ada".to_owned()), (2, "grace".to_owned())]),
        lookups: Arc::clone(&lookups),
    };
    let layout = AuditCsvLayout::new(ByteOrderMark::Omit)
        .forge("id", AuditLogColumn::Id)
        .product("name", Column::Name)
        .product("note", Column::Note);
    let mut export = store
        .export_csv(
            AuditLogFilter {
                action: Some("csv.lookup"),
                ..AuditLogFilter::default()
            },
            AuditLogOrder::default(),
            layout,
            product,
        )
        .await
        .expect("export");
    let mut file = Vec::new();
    while let Some(chunk) = export.next_chunk().await.expect("chunk") {
        file.extend(chunk);
    }
    let text = String::from_utf8(file).expect("utf-8");
    assert!(text.contains(",grace,loaded\r\n"), "{text}");
    assert!(text.contains(",ada,loaded\r\n"), "{text}");
    assert!(
        text.lines().any(|line| line.ends_with(",,")),
        "an entry without a loaded row renders empty product cells: {text}"
    );
    let expected_users = list_all(
        &store,
        AuditLogFilter {
            action: Some("csv.lookup"),
            ..AuditLogFilter::default()
        },
        AuditLogOrder::default(),
        200,
    )
    .await
    .into_iter()
    .map(|entry| entry.user_id)
    .collect::<Vec<_>>();
    let mut recorded = lookups.lock().expect("lookups").clone();
    let mut expected = expected_users;
    recorded.sort_unstable();
    expected.sort_unstable();
    assert_eq!(
        recorded, expected,
        "one lookup per entry, not per column or per cell"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
