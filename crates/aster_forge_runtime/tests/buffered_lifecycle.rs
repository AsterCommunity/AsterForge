//! Public-contract tests for ownership, durability, cancellation, and bounded admission.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use aster_forge_runtime::*;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::time::{Instant, advance};

type Writer = ManagedBatchWriter<usize, &'static str>;
fn config(capacity: usize, batch: usize) -> BufferedBatchConfig {
    BufferedBatchConfig::new(capacity, batch, Duration::from_secs(10))
}
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(1)
}
/// Long enough for every retry the writer makes of a failing write.
fn minute() -> Instant {
    Instant::now() + Duration::from_mins(1)
}
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}
fn memory(
    config: BufferedBatchConfig,
    policy: OverflowPolicy,
) -> (Writer, Arc<Mutex<Vec<Vec<usize>>>>) {
    let records = Arc::new(Mutex::new(Vec::new()));
    let writes = records.clone();
    (
        Writer::new(
            config,
            policy,
            SinkReplay::NotIdempotent,
            None,
            move |batch| {
                writes.lock().unwrap().push(batch);
                async { Ok(()) }
            },
        ),
        records,
    )
}

#[path = "buffered_lifecycle/admission.rs"]
mod admission;
#[path = "buffered_lifecycle/flush_scope.rs"]
mod flush_scope;
#[path = "buffered_lifecycle/logging.rs"]
mod logging;
#[path = "buffered_lifecycle/panics.rs"]
mod panics;
#[path = "buffered_lifecycle/retry.rs"]
mod retry;
#[path = "buffered_lifecycle/shutdown.rs"]
mod shutdown;
