//! Boundary tests for typed instruments: noop rejection, kind conversions, label validation,
//! series budgets, and shared-series recording behavior.
#![cfg_attr(
    feature = "backend-prometheus",
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use aster_forge_metrics::*;
use std::time::Duration;

product_metrics! {
    struct StateMetrics {
        active: up_down_counter("test", "active", "Active operations.", &["kind"]).with_unit("{operation}"),
        cumulative: observable_counter("test", "cumulative", "Cumulative snapshot.", &["kind"]).with_unit("{operation}"),
        current: observable_up_down_counter("test", "current", "Signed snapshot.", &["kind"]).with_unit("{operation}"),
    }
}

#[tokio::test]
async fn noop_state_instruments_skip_values_and_series_but_close_rejects_observations() {
    let provider = MetricsProvider::builder().build().unwrap();
    let metrics = StateMetrics::register(&provider).unwrap();
    // Disabled recording must not validate/allocate labels or inspect values.
    assert!(matches!(metrics.active.bind(&[]).try_add(i64::MIN), Ok(())));
    assert!(matches!(
        metrics.cumulative.bind(&[]).try_set(f64::NAN),
        Ok(())
    ));
    assert!(matches!(
        metrics.current.bind(&[]).try_set(f64::INFINITY),
        Ok(())
    ));
    assert_eq!(provider.observation_failures(), 0);
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
    assert!(matches!(
        metrics.active.bind(&["task"]).try_add(1),
        Err(MetricError::Closed)
    ));
    assert!(matches!(
        metrics.cumulative.bind(&["task"]).try_set(1.0),
        Err(MetricError::Closed)
    ));
    assert!(matches!(
        metrics.current.bind(&["task"]).try_set(1.0),
        Err(MetricError::Closed)
    ));
}

#[test]
fn state_handle_conversions_reject_other_instrument_kinds() {
    let provider = MetricsProvider::builder().build().unwrap();
    let handle = provider
        .register_batch(&[MetricDescriptor::counter("test", "events", "Events.", &[])])
        .unwrap()
        .remove(0);
    assert!(matches!(
        ProductUpDownCounter::from_handle(handle.clone()).err(),
        Some(MetricError::WrongKind)
    ));
    assert!(matches!(
        ProductSnapshotCounter::from_handle(handle.clone()).err(),
        Some(MetricError::WrongKind)
    ));
    assert!(matches!(
        ProductSnapshotUpDownCounter::from_handle(handle).err(),
        Some(MetricError::WrongKind)
    ));
}

#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn invalid_integer_labels_do_not_consume_budget_or_create_snapshot_samples() {
    let provider = MetricsProvider::builder()
        .with_limits(MetricsLimits {
            max_total_series: 2,
            ..MetricsLimits::default()
        })
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let descriptors = [
        MetricDescriptor::gauge("test", "typed", "Typed value.", &["status"])
            .with_unit("{state}")
            .with_integer_labels(&["status"]),
        MetricDescriptor::observable_up_down_counter(
            "test",
            "snapshot",
            "Typed snapshot.",
            &["status"],
        )
        .with_unit("{state}")
        .with_integer_labels(&["status"]),
    ];
    let handles = provider.register_batch(&descriptors).unwrap();
    let gauge = ProductGauge::from_handle(handles[0].clone()).unwrap();
    let snapshot = ProductSnapshotUpDownCounter::from_handle(handles[1].clone()).unwrap();
    for labels in [["bad"], ["9223372036854775808"]] {
        assert!(matches!(
            gauge.bind(&labels).try_set(1.0),
            Err(MetricError::InvalidLabels)
        ));
        assert!(matches!(
            snapshot.bind(&labels).try_set(1.0),
            Err(MetricError::InvalidLabels)
        ));
    }
    gauge.bind(&["200"]).try_set(2.0).unwrap();
    snapshot.bind(&["206"]).try_set(3.0).unwrap();
    let raw = provider
        .export_prometheus(Duration::from_secs(1))
        .await
        .unwrap();
    assert!(raw.contains("test_typed{status=\"200\"} 2"));
    assert!(raw.contains("test_snapshot{status=\"206\"} 3"));
    assert!(!raw.contains("bad"));
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn state_values_and_recording_failures_preserve_the_last_good_samples() {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let metrics = StateMetrics::register(&provider).unwrap();
    metrics.active.bind(&["task"]).add(3);
    metrics.active.bind(&["task"]).add(-2);
    metrics.cumulative.bind(&["task"]).set(4.0);
    metrics.cumulative.bind(&["task"]).set(4.0);
    metrics.current.bind(&["task"]).set(3.0);
    metrics.current.bind(&["task"]).set(-2.0);
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(matches!(
            metrics.cumulative.bind(&["task"]).try_set(value),
            Err(MetricError::InvalidValue)
        ));
        assert!(matches!(
            metrics.current.bind(&["task"]).try_set(value),
            Err(MetricError::InvalidValue)
        ));
    }
    assert!(matches!(
        metrics.cumulative.bind(&["task"]).try_set(-1.0),
        Err(MetricError::InvalidValue)
    ));
    assert!(matches!(
        metrics.cumulative.bind(&["task"]).try_set(3.0),
        Err(MetricError::InvalidValue)
    ));
    assert!(matches!(
        metrics.active.bind(&[]).try_add(1),
        Err(MetricError::InvalidLabels)
    ));
    assert!(matches!(
        metrics.cumulative.bind(&[]).try_set(5.0),
        Err(MetricError::InvalidLabels)
    ));
    assert!(matches!(
        metrics.current.bind(&[]).try_set(5.0),
        Err(MetricError::InvalidLabels)
    ));
    assert_eq!(
        provider.observation_failures(),
        0,
        "try APIs report to the caller"
    );
    metrics.active.bind(&[]).add(1);
    metrics.cumulative.bind(&["task"]).set(0.0);
    metrics.current.bind(&["task"]).set(f64::NAN);
    assert_eq!(
        provider.observation_failures(),
        3,
        "convenience APIs diagnose rejected samples"
    );
    for _ in 0..2 {
        let raw = provider
            .export_prometheus(Duration::from_secs(1))
            .await
            .unwrap();
        for line in [
            "test_active{kind=\"task\"} 1",
            "test_cumulative_total{kind=\"task\"} 4",
            "test_current{kind=\"task\"} -2",
        ] {
            assert!(
                raw.lines().any(|sample| sample == line),
                "missing {line}: {raw}"
            );
        }
    }
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn state_series_share_the_instance_budget_and_existing_series_remain_writable() {
    let provider = MetricsProvider::builder()
        .with_limits(MetricsLimits {
            max_total_series: 2,
            ..MetricsLimits::default()
        })
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let metrics = StateMetrics::register(&provider).unwrap();
    metrics.active.bind(&["task"]).try_add(1).unwrap();
    metrics.cumulative.bind(&["task"]).try_set(1.0).unwrap();
    assert!(matches!(
        metrics.current.bind(&["task"]).try_set(1.0),
        Err(MetricError::SeriesLimit)
    ));
    metrics.active.bind(&["task"]).try_add(-1).unwrap();
    metrics.cumulative.bind(&["task"]).try_set(2.0).unwrap();
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}
