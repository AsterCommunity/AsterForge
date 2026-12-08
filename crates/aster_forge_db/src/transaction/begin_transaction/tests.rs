use super::in_own_task;
use crate::{DbError, DriverStage};
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_logging::{Instrument as _, span};
use sea_orm::DbErr;
use std::future::{Future as _, pending};
use std::task::{Context, Waker};

/// What `begin` returns for `error`: a failure at BEGIN that nothing retries.
fn assert_begin_failure(error: DbErr) {
    let error = crate::transaction::driver_error(DriverStage::Begin, error);
    assert!(!error.is_retryable());
    let DbError::Driver(driver) = error else {
        panic!("{error:?}");
    };
    assert_eq!(driver.stage(), DriverStage::Begin);
}

#[tokio::test]
async fn the_task_runs_in_the_callers_span() {
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        in_own_task(async {
            aster_forge_logging::info!("beginning");
            Ok(())
        })
        .instrument(span!(INFO, "product_operation"))
        .await
        .expect("begin");
    })
    .await;
    let events = logs.events();
    let event = events
        .iter()
        .find(|event| event.message == "beginning")
        .expect("the task's event");
    assert!(
        event
            .spans
            .iter()
            .any(|span| span.name == "product_operation"),
        "{event:?}"
    );
}

#[tokio::test]
async fn a_panic_in_the_task_is_a_begin_failure() {
    let error = in_own_task::<()>(async { panic!("driver") })
        .await
        .expect_err("a panic");
    assert_begin_failure(error);
}

#[test]
fn a_runtime_shutdown_is_a_begin_failure() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .expect("runtime");
    let mut begin = Box::pin(in_own_task::<()>(pending()));
    let first = runtime.block_on(async {
        begin
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    });
    assert!(first, "the task waits");
    drop(runtime);
    let error = futures::executor::block_on(begin).expect_err("a shutdown");
    assert_begin_failure(error);
}
