//! Smoke test: a capture sees every callsite of these macros, whenever the callsite first
//! registered. The races themselves are proved by `test_support::tests::registration_order`;
//! this checks the ordinary orders:
//! before the process's first capture (with no capture alive, its interest was cached as
//! "never"), on another thread, or after the capture. The macros carry no test hook (#490): the
//! capture itself registers its peer dispatchers and rebuilds the interest cache. This is its own
//! test binary, so the capture built here is the process's first.

fn first_hit_before_any_capture() {
    aster_forge_logging::info!("registered before the capture");
}

fn first_hit_on_another_thread() {
    aster_forge_logging::warn!("registered on another thread");
}

fn first_hit_inside_the_capture() {
    aster_forge_logging::debug!("registered inside the capture");
}

fn span_first_hit_before_any_capture() {
    let span = aster_forge_logging::span!(INFO, "registered_span", attempt = 1);
    let _entered = span.enter();
    aster_forge_logging::info!("inside the span");
}

#[test]
fn a_capture_sees_callsites_registered_before_and_after_it() {
    // First registrations with no capture alive: nothing records them.
    first_hit_before_any_capture();
    span_first_hit_before_any_capture();
    std::thread::spawn(first_hit_on_another_thread)
        .join()
        .unwrap();

    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture(|| {
        first_hit_before_any_capture();
        first_hit_on_another_thread();
        first_hit_inside_the_capture();
        span_first_hit_before_any_capture();
    });
    let text = logs.text();
    for message in [
        "registered before the capture",
        "registered on another thread",
        "registered inside the capture",
        "inside the span",
    ] {
        assert!(text.contains(message), "{message} missing from:\n{text}");
    }
    assert!(text.contains("registered_span"), "{text}");

    // A second capture sees them too, and the first keeps working.
    let second = aster_forge_logging::test_support::CapturedLogs::new();
    second.capture(first_hit_before_any_capture);
    assert!(second.text().contains("registered before the capture"));
}
