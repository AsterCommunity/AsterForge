//! A disabled span evaluates no field before the first dispatcher is installed.
//!
//! With `tracing/log` on (actix turns it on; this crate's dev-dependencies do too) and no
//! dispatcher installed yet, `tracing` builds a disabled span and still evaluates its fields to
//! log them through `log`. `span!` checks the level first, so it evaluates none. This is its own
//! test binary, so no other test installed a dispatcher before it runs.
#![expect(
    clippy::disallowed_macros,
    reason = "a direct `tracing` span proves the case is live: it evaluates its fields"
)]

use std::sync::atomic::{AtomicUsize, Ordering};

static EVALUATED: AtomicUsize = AtomicUsize::new(0);

fn counted(value: i64) -> i64 {
    EVALUATED.fetch_add(1, Ordering::Relaxed);
    value
}

#[test]
fn a_span_before_any_dispatcher_evaluates_no_field() {
    assert!(
        !tracing::dispatcher::has_been_set(),
        "a dispatcher was installed before the test, so it proves nothing"
    );

    let span =
        aster_forge_logging::span!(DEBUG, "db_transaction", attempt = counted(1), outcome = _);
    assert!(span.is_disabled());
    aster_forge_logging::record!(span, outcome = counted(2));
    aster_forge_logging::debug!(attempt = counted(3), "retry scheduled");
    assert_eq!(EVALUATED.load(Ordering::Relaxed), 0);

    // The case is live: a direct `tracing` span here does evaluate its field. If this fails,
    // `tracing/log` is no longer on for these tests and the assertion above tests nothing.
    let direct = tracing::debug_span!("db_transaction", attempt = counted(1));
    assert!(direct.is_disabled());
    assert_eq!(EVALUATED.load(Ordering::Relaxed), 1);
}
