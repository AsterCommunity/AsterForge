//! `pause_point!` as product code sees it, with and without `test-support`.

/// Without the feature the macro expands to a block that only holds a
/// compile-time name check and evaluates to `()`: it compiles in a constant,
/// which admits no runtime code, and in a synchronous function, which the live
/// expansion's `.await` would reject.
#[cfg(not(feature = "test-support"))]
mod compiled_out {
    const EXPANSION: () = aster_forge_db::pause_point!("compiled_out.const");

    fn synchronous_caller() -> u8 {
        aster_forge_db::pause_point!("compiled_out.sync");
        1
    }

    #[test]
    fn pause_point_expands_to_nothing_without_test_support() {
        let () = EXPANSION;
        assert_eq!(synchronous_caller(), 1);
    }
}

/// With the feature, a product-style operation pauses under a scenario driven
/// through the public API.
#[cfg(feature = "test-support")]
mod live {
    use aster_forge_db::testing::interleave::Scenario;
    use std::sync::{Arc, Mutex};

    async fn record(log: Arc<Mutex<Vec<&'static str>>>, task: &'static str) {
        aster_forge_db::pause_point!("product.step");
        log.lock().expect("log lock").push(task);
    }

    #[tokio::test]
    async fn scenario_orders_product_code_through_the_public_api() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let scenario = Scenario::new();
        let step = scenario.arm("product.step").expect("arm");

        let a = scenario.spawn("a", record(Arc::clone(&log), "a"));
        let a_paused = step.reached().await.expect("a pauses");
        step.pass(1);
        scenario
            .spawn("b", record(Arc::clone(&log), "b"))
            .join()
            .await
            .expect("b passes");
        a_paused.release();
        a.join().await.expect("a finishes");

        assert_eq!(*log.lock().expect("log lock"), ["b", "a"]);
        // Outside a scenario the armed point does not pause.
        record(Arc::clone(&log), "outside").await;
    }
}
