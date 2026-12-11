//! Native pool sampling through the recorder the handles were opened with: no acquisition, no
//! ping, no fictitious readers, and nothing at all without a recorder.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use aster_forge_db::{DatabaseConfig, DbHandles, DbMetricsRecorder, DbPoolMetric, DbQueryMetric};
use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::TransactionTrait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, PartialEq)]
struct Sample(String, u32, u32, Option<u32>);

#[derive(Default)]
struct Capture {
    samples: Mutex<Vec<Sample>>,
    queries: AtomicUsize,
}

impl Capture {
    fn names(&self) -> Vec<String> {
        self.samples
            .lock()
            .unwrap()
            .iter()
            .map(|sample| sample.0.clone())
            .collect()
    }
}

impl DbMetricsRecorder for Capture {
    fn enabled(&self) -> bool {
        true
    }
    fn record_db_query(&self, _: &DbQueryMetric) {
        self.queries.fetch_add(1, Ordering::SeqCst);
    }
    fn record_db_pool(&self, pool: &DbPoolMetric<'_>) {
        self.samples.lock().unwrap().push(Sample(
            pool.pool.to_owned(),
            pool.idle,
            pool.used,
            pool.max,
        ));
    }
}

fn config(url: &str, pool_size: u32) -> DatabaseConfig {
    DatabaseConfig {
        url: url.into(),
        pool_size,
        retry_count: 0,
    }
}

async fn open_with(url: &str, pool_size: u32, recorder: &Arc<Capture>) -> DbHandles {
    config(url, pool_size)
        .opener()
        .metrics(recorder.clone())
        .open()
        .await
        .unwrap()
        .attach_reader()
        .await
        .expect("attach the reader")
}

#[tokio::test]
async fn independent_handle_groups_keep_distinct_names_on_one_recorder() {
    let recorder = Arc::new(Capture::default());
    let main = open_with("sqlite::memory:", 1, &recorder).await;
    let audit = open_with("sqlite::memory:", 1, &recorder).await;
    main.record_pool_metrics("main");
    audit.record_pool_metrics("audit");
    assert_eq!(recorder.names(), vec!["main.writer", "audit.writer"]);
    main.close().await.unwrap();
    audit.close().await.unwrap();
}

// `DbHandles::single` is test-support (#611).
#[cfg(feature = "test-support")]
#[tokio::test]
async fn handles_without_a_recorder_record_nothing() {
    let recorder = Arc::new(Capture::default());
    let with = open_with("sqlite::memory:", 1, &recorder).await;
    let without = config("sqlite::memory:", 1)
        .opener()
        .open()
        .await
        .unwrap()
        .attach_reader()
        .await
        .expect("attach the reader");
    let wrapped = DbHandles::single(with.writer().clone());
    without.record_pool_metrics("without");
    wrapped.record_pool_metrics("wrapped");
    with.record_pool_metrics("with");
    // Only the handles opened with the recorder reach it; the others are no-ops.
    assert_eq!(recorder.names(), vec!["with.writer"]);
    without.close().await.unwrap();
    with.close().await.unwrap();
}

#[tokio::test]
async fn an_attached_split_reader_pool_is_sampled_with_the_writer() {
    let database = SqliteTestDatabase::new("metrics-attach-pools");
    let recorder = Arc::new(Capture::default());
    // Only attached handles sample pools (#611): there is no reader to sample before.
    let handles = open_with(database.url(), 3, &recorder).await;
    handles.record_pool_metrics("main");
    assert_eq!(recorder.names(), vec!["main.writer", "main.reader"]);
    handles.close().await.unwrap();
}

#[expect(
    clippy::disallowed_methods,
    reason = "holds a raw writer transaction to observe pool metrics"
)]
#[tokio::test]
async fn split_sqlite_pools_report_held_writer_and_independent_reader_limits() {
    let database = SqliteTestDatabase::new("metrics-split-pools");
    let recorder = Arc::new(Capture::default());
    let handles = open_with(database.url(), 3, &recorder).await;
    assert!(handles.is_sqlite_read_write_split());
    let transaction = handles.writer().begin().await.unwrap();
    // SQLx may return from pool construction while a background connection is still being
    // returned. Establish the fixture's idle reader state before asserting its sampled usage.
    // This preparation reads native counters only; it never acquires or pings a connection.
    let reader = handles.reader().get_sqlite_connection_pool();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while reader.size() == 0 || u32::try_from(reader.num_idle()).unwrap() != reader.size() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reader fixture should finish returning its initial connection");
    let queries = recorder.queries.load(Ordering::SeqCst);
    // With the only writer held, any acquisition by the sampler would block.
    handles.record_pool_metrics("main");
    assert_eq!(
        recorder.queries.load(Ordering::SeqCst),
        queries,
        "pool sampling must not execute a query"
    );
    {
        let samples = recorder.samples.lock().unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0], Sample("main.writer".into(), 0, 1, Some(1)));
        assert_eq!(samples[1].0, "main.reader");
        assert_eq!(samples[1].3, Some(3));
        assert_eq!(samples[1].2, 0);
        assert!(samples[1].1 <= 3);
    }
    transaction.rollback().await.unwrap();
    handles.close().await.unwrap();
}
