//! Observable wrappers around one non-blocking `fmt` output (#900): the worker thread writes
//! through [`ReportingWriter`] (it counts the writes and flushes the sink refused and reports
//! the failure run on stderr, because upstream's worker loop swallows write errors), and the
//! layer writes through [`Queue`] (it notices lines the full queue refused through the queue's
//! own drop counter and reports the first one on stderr). [`Output::health`] carries both
//! running totals for [`crate::LoggingGuard::sink_health`].

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tracing_appender::non_blocking::{ErrorCounter, NonBlocking, NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::fmt::MakeWriter;

use crate::{FailureEdge, FailureRun, Recovery, SinkHealth};

/// Where an output writes, for the stderr reports.
#[derive(Clone, Debug)]
pub(crate) enum Target {
    /// Standard output (the console output).
    Stdout,
    /// A file output's configured path.
    File(PathBuf),
}

impl Target {
    /// The output kind, as [`OutputConfig::kind`](crate::OutputConfig::kind) names it.
    const fn kind(&self) -> &'static str {
        match self {
            Self::Stdout => "console",
            Self::File(_) => "file",
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdout => formatter.write_str("stdout"),
            Self::File(path) => write!(formatter, "the log file \"{}\"", path.display()),
        }
    }
}

/// A report goes to stderr: the writer's failure cannot be logged through the subscriber that
/// serves it. Same prefix and shape as the rotation reports in [`super::rotating`].
pub(super) fn report(message: fmt::Arguments<'_>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "stderr is the last resort: a failed report has nowhere left to go"
    )]
    let _ = writeln!(io::stderr(), "aster_forge_logging: {message}");
}

/// The writer the non-blocking worker thread writes through: counts the writes and flushes the
/// sink refused, and reports the failure run on stderr at its edge ([`FailureEdge`]: the first
/// failure since the last success, and the first success after failures). Upstream's worker
/// loop (`Err(_) => {}`) drops the failing line silently; this wrapper is the only place the
/// error is seen.
pub(crate) struct ReportingWriter<W> {
    inner: W,
    target: Target,
    write_errors: Arc<AtomicU64>,
    edge: FailureEdge,
    /// Failed writes and flushes since the current failure run began.
    failures: u64,
}

impl<W> ReportingWriter<W> {
    pub(crate) fn new(inner: W, target: Target, write_errors: Arc<AtomicU64>) -> Self {
        Self {
            inner,
            target,
            write_errors,
            edge: FailureEdge::new(),
            failures: 0,
        }
    }

    fn failed(&mut self, error: &io::Error) {
        let _previous = self.write_errors.fetch_add(1, Ordering::Relaxed);
        self.failures = self.failures.saturating_add(1);
        if matches!(self.edge.failed(), FailureRun::Started) {
            report(format_args!(
                "writing to {} failed; lines are dropped until it recovers: {error}",
                self.target
            ));
        }
    }

    fn recovered(&mut self) {
        if matches!(self.edge.recovered(), Recovery::RunEnded) {
            report(format_args!(
                "writing to {} works again after {} failed writes",
                self.target, self.failures
            ));
            self.failures = 0;
        }
    }
}

impl<W: Write> Write for ReportingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.write(buf) {
            Ok(written) => {
                self.recovered();
                Ok(written)
            }
            Err(error) => {
                self.failed(&error);
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.flush() {
            Ok(()) => {
                self.recovered();
                Ok(())
            }
            Err(error) => {
                self.failed(&error);
                Err(error)
            }
        }
    }
}

/// The layer's writer: one clone per event, each pushing the rendered line onto the
/// non-blocking queue. A push the queue refused in lossy mode still answers `Ok` and only
/// raises the queue's own [`ErrorCounter::dropped_lines`]; the first drop ever observed is
/// reported on stderr once (`dropped_lines` in [`crate::SinkHealth`] is the running total).
#[derive(Clone)]
pub(crate) struct Queue {
    inner: NonBlocking,
    counter: ErrorCounter,
    capacity: usize,
    target: Target,
    reported: Arc<AtomicBool>,
}

impl Queue {
    pub(crate) fn new(
        inner: NonBlocking,
        counter: ErrorCounter,
        capacity: usize,
        target: Target,
    ) -> Self {
        Self {
            inner,
            counter,
            capacity,
            target,
            reported: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Write for Queue {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let placed = self.inner.write(buf);
        if placed.is_ok() {
            let dropped = self.counter.dropped_lines();
            if dropped > 0 && !self.reported.swap(true, Ordering::Relaxed) {
                report(format_args!(
                    "log output \"{}\" dropped lines: the queue is full (capacity {}), dropped_lines={dropped}",
                    self.target.kind(),
                    self.capacity
                ));
            }
        }
        placed
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<'a> MakeWriter<'a> for Queue {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// A running non-blocking `fmt` output: its worker's guard (dropping it flushes and stops the
/// worker) and the counters it shares with the layer's writer.
pub(crate) struct Output {
    _guard: WorkerGuard,
    write_errors: Arc<AtomicU64>,
    drops: ErrorCounter,
}

impl Output {
    /// The output's cumulative counters since it was spawned.
    pub(crate) fn health(&self) -> SinkHealth {
        SinkHealth {
            dropped_lines: u64::try_from(self.drops.dropped_lines()).unwrap_or(u64::MAX),
            write_errors: self.write_errors.load(Ordering::Relaxed),
        }
    }
}

/// Spawns the non-blocking worker over `writer` with a queue of `capacity` lines (lossy: a full
/// queue drops the line), wrapping it in [`ReportingWriter`]; the layer's [`Queue`] and the
/// guard's [`Output`].
pub(crate) fn spawn<W: Write + Send + 'static>(
    writer: W,
    target: Target,
    capacity: usize,
) -> (Queue, Output) {
    let write_errors = Arc::new(AtomicU64::new(0));
    let reporting = ReportingWriter::new(writer, target.clone(), Arc::clone(&write_errors));
    let (non_blocking, guard) = NonBlockingBuilder::default()
        .buffered_lines_limit(capacity)
        .finish(reporting);
    let counter = non_blocking.error_counter();
    (
        Queue::new(non_blocking, counter.clone(), capacity, target),
        Output {
            _guard: guard,
            write_errors,
            drops: counter,
        },
    )
}
