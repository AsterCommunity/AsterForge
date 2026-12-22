//! The audit component (#606): its phases around producers, the lifecycle record policy, and
//! deadlines and panics around the database close.

use super::*;

/// The mail outbox's component name (`aster_forge_mail::MAIL_OUTBOX_COMPONENT`; audit does not
/// depend on mail).
const MAIL_OUTBOX_COMPONENT_NAME: &str = "mail_outbox";

/// The shutdown order (#606, #608): the producers the audit component names (the mail outbox,
/// whose drain records its sent mails' audits), then the shutdown record, then the writer drain,
/// then the real database component's close. The database is registered first: the order comes
/// from the dependencies alone.
#[tokio::test]
async fn producers_then_the_shutdown_record_then_the_drain_then_the_database() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let events = Events::default();
    let (component_writer, producer_writer, producer_events) =
        (writer.clone(), writer.clone(), events.clone());
    let handles = DbHandles::single(db.clone());
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(DatabaseRuntimeComponent::new(
            handles,
            &[MAIL_OUTBOX_COMPONENT_NAME, AUDIT_COMPONENT],
        ));
        registry.register_bundle(
            AuditComponent::new(
                component_writer,
                &[MAIL_OUTBOX_COMPONENT_NAME],
                (),
                super::lifecycle,
            )
            .drain_timeout(Duration::from_secs(2)),
        );
        registry.component(MAIL_OUTBOX_COMPONENT_NAME).shutdown(
            "mail_outbox_drain",
            None,
            move || {
                let (writer, events) = (producer_writer.clone(), producer_events.clone());
                async move {
                    // A sent mail's audit, recorded while the writer still runs.
                    writer.record(request(1)).await?;
                    events.push("mail_outbox_drain");
                    Ok(())
                }
            },
        );
        registry.validate().unwrap();
        assert_eq!(
            registry.descriptor(AUDIT_COMPONENT).unwrap().dependencies,
            [MAIL_OUTBOX_COMPONENT_NAME]
        );
        assert_eq!(
            registry
                .descriptor(AUDIT_COMPONENT)
                .unwrap()
                .startup
                .iter()
                .map(|phase| phase.phase_name)
                .collect::<Vec<_>>(),
            [AUDIT_WRITER_START_PHASE, SERVER_START_AUDIT_PHASE]
        );
    });
    stop.send(()).unwrap();
    run.await.unwrap().unwrap();

    assert_eq!(events.get(), ["mail_outbox_drain"]);
    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
    // The start entry, the mail's entry and the shutdown entry, all drained before the close:
    // the store's connection is closed now, so read the count through a fresh one.
    assert_eq!(writer.snapshot().writer.persisted, 3);
    assert_eq!(writer.unconfirmed(), []);
}

/// A lifecycle entry the product declines (`None`, its audit scope off) records nothing.
#[tokio::test]
async fn a_declined_lifecycle_entry_records_nothing() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let component_writer = writer.clone();
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(AuditComponent::new(component_writer, &[], (), |(), _| None));
    });
    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(writer.snapshot().writer.persisted, 0);
    assert_eq!(count(&db).await, 0);
    db.close().await.unwrap();
}

/// A start entry the product declines (`None`) while it produces a shutdown entry: no shutdown
/// entry is written without a start (#606 review).
#[tokio::test]
async fn a_declined_start_entry_records_no_shutdown_entry() {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "the signature is `AuditComponent`'s `LifecycleRecord<()>`"
    )]
    fn shutdown_only(_: &(), event: ServerLifecycle) -> Option<AuditLogCreate> {
        (event == ServerLifecycle::Shutdown).then(|| request(1))
    }
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let component_writer = writer.clone();
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(AuditComponent::new(
            component_writer,
            &[],
            (),
            shutdown_only,
        ));
    });
    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(writer.snapshot().writer.persisted, 0);
    assert_eq!(
        count(&db).await,
        0,
        "no shutdown entry without a start entry"
    );
    db.close().await.unwrap();
}

/// An entry the writer refuses at startup is the product's mistake: the required start phase
/// fails with the writer's error, and the runtime does not start. The writer still drains, and
/// no shutdown entry is written without a start entry (#606 review).
#[tokio::test]
async fn a_refused_start_entry_fails_startup_and_records_no_shutdown() {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        clippy::unnecessary_wraps,
        reason = "the signature is `AuditComponent`'s `LifecycleRecord<()>`"
    )]
    fn invalid(_: &(), event: ServerLifecycle) -> Option<AuditLogCreate> {
        let mut entry = request(1);
        if event == ServerLifecycle::Start {
            entry.action = String::new();
        }
        Some(entry)
    }
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let component_writer = writer.clone();
    let (_stop, run) = runtime(move |registry| {
        registry.register_bundle(AuditComponent::new(component_writer, &[], (), invalid));
    });
    let error = run.await.unwrap().unwrap_err();

    let AsterRuntimeError::Startup {
        phase,
        source,
        shutdown_report,
        ..
    } = &error
    else {
        panic!("expected a startup failure, got {error:?}");
    };
    assert_eq!(*phase, SERVER_START_AUDIT_PHASE);
    assert!(source.is::<AuditRecordError>(), "{source:?}");
    assert!(matches!(
        source.downcast_ref::<AuditRecordError>(),
        Some(AuditRecordError::Invalid { .. })
    ));
    assert!(!shutdown_report.has_failures(), "{shutdown_report:?}");
    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
    assert_eq!(
        count(&db).await,
        0,
        "no shutdown entry without a start entry"
    );
    db.close().await.unwrap();
}

/// At shutdown nothing is refused any more: a failed shutdown entry is logged, its phase
/// succeeds, and the drain runs.
#[tokio::test]
async fn a_refused_shutdown_entry_is_logged_and_the_drain_goes_on() {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        clippy::unnecessary_wraps,
        reason = "the signature is `AuditComponent`'s `LifecycleRecord<()>`"
    )]
    fn invalid(_: &(), event: ServerLifecycle) -> Option<AuditLogCreate> {
        let mut entry = request(1);
        if event == ServerLifecycle::Shutdown {
            entry.action = String::new();
        }
        Some(entry)
    }
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let component_writer = writer.clone();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    // Run in the capturing task itself: a service that ends at once.
    let result = logs
        .capture_future(
            AsterRuntime::builder()
                .component(RuntimeServiceComponent::new(
                    "service",
                    RuntimeComponentKind::Core,
                    async {},
                    tokio_util::sync::CancellationToken::new(),
                    || async {},
                ))
                .component(AuditComponent::new(component_writer, &[], (), invalid))
                .run(),
        )
        .await;
    result.unwrap();
    let warned = logs
        .events()
        .into_iter()
        .find(|event| event.message == "the server shutdown audit entry was not recorded")
        .expect("the refusal is logged");
    assert_eq!(warned.level, aster_forge_logging::Level::Warn);
    assert_eq!(count(&db).await, 1);
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrepresentable_component_deadline_reports_failure_after_joining() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let component_writer = writer.clone();
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(
            AuditComponent::new(component_writer, &[], (), |(), _| None)
                .drain_timeout(Duration::MAX),
        );
    });
    stop.send(()).unwrap();
    let result = run.await.unwrap();
    let Err(AsterRuntimeError::Shutdown { phase, source, .. }) = result else {
        panic!("the drain fails: {result:?}");
    };
    assert_eq!(phase, AUDIT_WRITER_DRAIN_PHASE);
    assert!(matches!(
        source
            .as_deref()
            .and_then(|error| error.downcast_ref::<AuditWriterPhaseError>()),
        Some(AuditWriterPhaseError::DrainTimeoutOutOfRange { .. })
    ));
    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_run_propagates_failed_audit_drain_after_database_close() {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "the signature is `AuditComponent`'s `LifecycleRecord<()>`"
    )]
    fn start_only(_: &(), event: ServerLifecycle) -> Option<AuditLogCreate> {
        (event == ServerLifecycle::Start).then(|| request(1))
    }
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::with_config(
        store(&db).await,
        AuditLogBufferConfig::new(8, 8, Duration::from_hours(1)),
        OverflowPolicy::DirectWrite,
        None,
    ));
    let fault_db = db.clone();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_writer = writer.clone();
    let close_flag = closed.clone();
    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async {},
            tokio_util::sync::CancellationToken::new(),
            || async {},
        ))
        // A producer that breaks the table before the drain: the start entry is still queued.
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("producer")
                .shutdown("producer_stop", None, move || {
                    let db = fault_db.clone();
                    async move {
                        db.execute_sql("DROP TABLE aster_forge_audit_logs").await?;
                        Ok(())
                    }
                });
        })
        .component(
            AuditComponent::new(writer.clone(), &["producer"], (), start_only)
                .drain_timeout(Duration::from_secs(1)),
        )
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("database")
                .depends_on(AUDIT_COMPONENT)
                .shutdown("database_close", None, move || {
                    let (db, writer, closed) =
                        (db.clone(), close_writer.clone(), close_flag.clone());
                    async move {
                        assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
                        db.close().await?;
                        closed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                });
        })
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
            .find(|phase| phase.name == AUDIT_WRITER_DRAIN_PHASE)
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

/// A record admitted before the writer runs (a producer registered before the audit component)
/// is refused as `NotRunning` and the refusal is no longer silent: the first is a WARN, repeats
/// are DEBUG, and the first accepted record afterwards ends the run at INFO.
#[tokio::test]
async fn refusing_records_before_start_warns_once_and_recovers() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let db = sqlite().await;
    let writer = writer(&db, 8, 2, Duration::from_secs(30)).await;
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        assert!(matches!(
            writer.record(request(1)).await,
            Err(AuditRecordError::NotRunning)
        ));
        assert!(matches!(
            writer.record(request(2)).await,
            Err(AuditRecordError::NotRunning)
        ));
        writer.start().await.unwrap();
        writer.record(request(3)).await.unwrap();
        writer.flush(deadline()).await.unwrap();
        writer.stop(deadline()).await;
    })
    .await;

    let events = logs.events();
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| {
            event.message
                == "audit writer refused a record because it is not running; register the audit component before components that record audit entries at startup, and record nothing after the writer stops"
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{}", logs.text());
    assert_eq!(warnings[0].level, Level::Warn);
    let repeats = events
        .iter()
        .filter(|event| {
            event.message == "audit writer refused another record because it is not running"
        })
        .count();
    assert_eq!(repeats, 1, "{}", logs.text());
    let recoveries = events
        .iter()
        .filter(|event| {
            event.message
                == "audit writer accepted a record again after refusing records as not running"
        })
        .count();
    assert_eq!(recoveries, 1, "{}", logs.text());
    assert_eq!(writer.snapshot().writer.refused.not_running, 2);
    assert_eq!(count(&db).await, 1);
    db.close().await.unwrap();
}
