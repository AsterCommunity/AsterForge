//! Producer dependencies, deadlines and panics around the database close.

use super::*;

#[tokio::test]
async fn explicit_producer_dependencies_order_the_shutdown_record() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(
        store(&db).await,
        &DbHandles::single(db.clone()),
    ));
    let mut registry = RuntimeComponentRegistry::new();
    audit_component_with_writer(
        (),
        writer.clone(),
        Duration::from_secs(2),
        &["producer"],
        |()| async { Ok(()) },
        |()| async { Ok(()) },
    )
    .register(&mut registry);
    let producer_writer = writer.clone();
    registry
        .component("producer")
        .shutdown("producer_stop", None, move || {
            let writer = producer_writer.clone();
            async move {
                writer.record(request(1)).await?;
                Ok(())
            }
        });
    registry.validate().unwrap();
    assert_eq!(
        registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .unwrap()
            .dependencies,
        ["producer"]
    );
    assert!(!registry.startup().await.aborted());
    assert!(!registry.shutdown().await.has_failures());
    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
    assert_eq!(count(&db).await, 1);
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrepresentable_component_deadline_reports_failure_after_joining() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(
        store(&db).await,
        &DbHandles::single(db.clone()),
    ));
    let mut registry = RuntimeComponentRegistry::new();
    audit_component_with_writer(
        (),
        writer.clone(),
        Duration::MAX,
        &[],
        |()| async { Ok(()) },
        |()| async { Ok(()) },
    )
    .register(&mut registry);
    assert!(!registry.startup().await.aborted());
    let report = registry.shutdown().await;
    assert!(report.has_failures());
    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
    assert!(report.phases.iter().any(|phase| {
        phase
            .status
            .error()
            .and_then(|error| error.downcast_ref::<AuditWriterPhaseError>())
            .is_some_and(|error| {
                matches!(error, AuditWriterPhaseError::DrainTimeoutOutOfRange { .. })
            })
    }));
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_run_propagates_failed_audit_drain_after_database_close() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(
        store(&db).await,
        &DbHandles::single(db.clone()),
    ));
    let fault_db = db.clone();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_writer = writer.clone();
    let close_flag = closed.clone();
    let result = AsterRuntime::builder()
        .component(runtime_component_with_shutdown(|shutdown| {
            RuntimeServiceComponent::new(
                "http",
                RuntimeComponentKind::Core,
                async {},
                shutdown,
                || async {},
            )
        }))
        .component(audit_component_with_writer(
            writer.clone(),
            writer.clone(),
            Duration::from_secs(1),
            &[],
            |writer| async move {
                writer.record(request(1)).await?;
                Ok(())
            },
            move |_| async move {
                fault_db
                    .execute_sql("DROP TABLE aster_forge_audit_logs")
                    .await?;
                Ok(())
            },
        ))
        .component(runtime_component(
            move |registry: &mut RuntimeComponentRegistry| {
                registry
                    .component("database")
                    .depends_on(AUDIT_MANAGER_COMPONENT)
                    .shutdown("database_close", None, move || {
                        let (db, writer, closed) =
                            (db.clone(), close_writer.clone(), close_flag.clone());
                        async move {
                            assert_eq!(
                                writer.snapshot().writer.state,
                                BufferedWriterState::Stopped
                            );
                            db.close().await?;
                            closed.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok(())
                        }
                    });
            },
        ))
        .run()
        .await;
    let Err(AsterRuntimeError::Shutdown { report, .. }) = result else {
        panic!("runtime must propagate audit drain failure")
    };
    assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(writer.unconfirmed().len(), 1);
    assert!(matches!(
        report
            .phases
            .iter()
            .find(|phase| phase.name == AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE)
            .unwrap()
            .status
            .error()
            .and_then(|error| error.downcast_ref::<AuditWriterPhaseError>()),
        Some(AuditWriterPhaseError::DrainIncomplete { remaining: 1, .. })
    ));
    assert_eq!(report.phases.last().unwrap().name, "database_close");
}

#[tokio::test]
async fn panicking_lifecycle_phases_flush_accepted_audit_before_database_close() {
    for phase in ["startup", "before_shutdown", "service"] {
        panic_cleanup_contract(sqlite().await, phase).await;
    }
}

#[tokio::test]
async fn producer_timeout_destructor_panic_still_drains_audit_and_joins_before_database_close() {
    cancellation_panic_cleanup_contract(sqlite().await).await;
}
