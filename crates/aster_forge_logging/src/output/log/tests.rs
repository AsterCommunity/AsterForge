//! The `log` output: span context in each record, and filtering before formatting.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt as _;

use super::{LogForward, LogTarget, Sink};
use crate::filter::Filter;
use crate::{LevelFilter, LoggingConfig};

/// A `log::Log` that keeps `LEVEL target message key=value…` lines, enabled up to `max`.
#[derive(Clone)]
pub(crate) struct Lines {
    pub(crate) lines: Arc<Mutex<Vec<String>>>,
    pub(crate) max: log::LevelFilter,
}

impl Lines {
    pub(crate) fn new(max: log::LevelFilter) -> Self {
        Self {
            lines: Arc::default(),
            max,
        }
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl log::Log for Lines {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= self.max
    }

    fn log(&self, record: &log::Record<'_>) {
        struct Pairs(String);
        impl<'kvs> log::kv::VisitSource<'kvs> for Pairs {
            fn visit_pair(
                &mut self,
                key: log::kv::Key<'kvs>,
                value: log::kv::Value<'kvs>,
            ) -> Result<(), log::kv::Error> {
                write!(self.0, " {key}={value}").expect("writing to a String");
                Ok(())
            }
        }
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut pairs = Pairs(String::new());
        record
            .key_values()
            .visit(&mut pairs)
            .expect("key-values visit");
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!(
                "{} {} {}{}",
                record.level(),
                record.target(),
                record.args(),
                pairs.0
            ));
    }

    fn flush(&self) {}
}

fn forwarding(sink: &Lines, level: LevelFilter) -> impl tracing::Subscriber + Send + Sync {
    let config = LoggingConfig {
        level,
        ..LoggingConfig::default()
    };
    Registry::default()
        .with(Filter::from_config(&config).to_targets())
        .with(LogForward::new(Sink::new(LogTarget::Logger(Box::new(
            sink.clone(),
        )))))
}

/// Each record carries the span path as a message prefix and each span's fields as `span.field`,
/// then the event's own fields; #294's duplicate "Applying" lines are told apart.
#[test]
fn records_carry_the_span_scope() {
    let sink = Lines::new(log::LevelFilter::Trace);
    tracing::subscriber::with_default(forwarding(&sink, LevelFilter::Info), || {
        let run = crate::span!(INFO, "migrations", namespace = "drive", backend = "sqlite");
        let _run = run.enter();
        for migrator in ["forge", "product"] {
            let step = crate::span!(INFO, "migrator", migrator, applied = _);
            let _step = step.enter();
            crate::record!(step, applied = 1_u32);
            crate::info!(pending = 1_u32, "Applying all pending migrations");
        }
        crate::warn!("outside the inner span");
    });
    let target = module_path!();
    assert_eq!(
        sink.lines(),
        [
            format!(
                "INFO {target} migrations:migrator: Applying all pending migrations \
                 migrations.namespace=drive migrations.backend=sqlite migrator.migrator=forge \
                 migrator.applied=1 pending=1"
            ),
            format!(
                "INFO {target} migrations:migrator: Applying all pending migrations \
                 migrations.namespace=drive migrations.backend=sqlite migrator.migrator=product \
                 migrator.applied=1 pending=1"
            ),
            format!(
                "WARN {target} migrations: outside the inner span migrations.namespace=drive \
                 migrations.backend=sqlite"
            ),
        ]
    );
}

/// Events outside any span have no prefix; the level filter drops events before they reach the
/// layer, and the logger's own `enabled` drops what it does not want.
#[test]
fn filters_apply_before_forwarding() {
    let sink = Lines::new(log::LevelFilter::Warn);
    tracing::subscriber::with_default(forwarding(&sink, LevelFilter::Info), || {
        crate::debug!("below the filter");
        crate::info!("below the logger");
        crate::error!(error_kind = "timeout", "above both");
    });
    assert_eq!(
        sink.lines(),
        [format!(
            "ERROR {} above both error_kind=timeout",
            module_path!()
        )]
    );
}

/// `Debug` shows which target the output holds, never the logger.
#[test]
fn log_target_debug() {
    let owned = LogTarget::Logger(Box::new(Lines::new(log::LevelFilter::Off)));
    assert_eq!(format!("{owned:?}"), "LogTarget::Logger(..)");
    assert_eq!(
        format!("{:?}", LogTarget::Installed),
        "LogTarget::Installed"
    );
}

/// A span field recorded twice is forwarded once, with its last value.
#[test]
fn a_recorded_field_replaces_its_value() {
    let sink = Lines::new(log::LevelFilter::Trace);
    tracing::subscriber::with_default(forwarding(&sink, LevelFilter::Info), || {
        let span = crate::span!(INFO, "batch", rows = 0_u32);
        let _entered = span.enter();
        crate::info!("started");
        crate::record!(span, rows = 1_u32);
        crate::record!(span, rows = 2_u32);
        crate::info!("finished");
    });
    let target = module_path!();
    assert_eq!(
        sink.lines(),
        [
            format!("INFO {target} batch: started batch.rows=0"),
            format!("INFO {target} batch: finished batch.rows=2"),
        ]
    );
}
