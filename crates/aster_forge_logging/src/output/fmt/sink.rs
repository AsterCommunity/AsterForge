//! Observable wrappers around one non-blocking `fmt` output (#900): the worker thread writes
//! through [`ReportingWriter`] (it counts the writes and flushes the sink refused and reports
//! the failure run on stderr, because upstream's worker loop swallows write errors), and the
//! layer writes through [`Queue`] (it notices lines the full queue refused through the queue's
//! own drop counter; the worker reports the first one on stderr on its next write or flush).
//! Every stderr report runs on the worker thread: the thread calling the logging macros never
//! does I/O. [`Output::health`] carries both running totals for
//! [`crate::LoggingGuard::sink_health`].

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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
    drops: Arc<DropWatch>,
    edge: FailureEdge,
    /// Failed writes and flushes since the current failure run began.
    failures: u64,
}

impl<W> ReportingWriter<W> {
    pub(crate) fn new(
        inner: W,
        target: Target,
        write_errors: Arc<AtomicU64>,
        drops: Arc<DropWatch>,
    ) -> Self {
        Self {
            inner,
            target,
            write_errors,
            drops,
            edge: FailureEdge::new(),
            failures: 0,
        }
    }

    fn failed(&mut self, error: &io::Error) {
        bump(&self.write_errors);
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
        let result = self.inner.write(buf);
        match &result {
            Ok(_) => self.recovered(),
            Err(error) => self.failed(error),
        }
        self.drops.report_pending();
        result
    }

    /// A flush that succeeds does not end a write-failure run: a file's `flush` is a no-op on
    /// Unix and says nothing about whether writes can succeed (the worker flushes on shutdown).
    /// A flush that fails is an output error and counts as one.
    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        if let Err(error) = &result {
            self.failed(error);
        }
        self.drops.report_pending();
        result
    }
}

/// Adds one to `counter`, saturating at `u64::MAX`: `SinkHealth::write_errors` is cumulative and
/// saturating, and a wrapping `fetch_add` would turn an exhausted counter back to zero.
fn bump(counter: &AtomicU64) {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(1);
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

/// The full-queue watch one output's layer and worker share. The layer notes the queue's drop
/// counter rose (atomics only, on the thread calling the logging macros); the worker reports
/// the first drop ever observed on stderr, on its next write or flush, so stderr I/O never
/// happens on a caller's thread.
pub(crate) struct DropWatch {
    capacity: usize,
    target: Target,
    dropped: AtomicUsize,
    pending: AtomicBool,
    reported: AtomicBool,
}

impl DropWatch {
    pub(crate) fn new(capacity: usize, target: Target) -> Self {
        Self {
            capacity,
            target,
            dropped: AtomicUsize::new(0),
            pending: AtomicBool::new(false),
            reported: AtomicBool::new(false),
        }
    }

    /// Notes `dropped` lines the queue refused, as the layer saw them after a write. `pending`
    /// is a release store so the worker's acquire swap sees the `dropped` written before it.
    fn seen(&self, dropped: usize) {
        self.dropped.store(dropped, Ordering::Relaxed);
        self.pending.store(true, Ordering::Release);
    }

    /// On the worker thread: reports the first drop ever observed, once.
    fn report_pending(&self) {
        if self.pending.swap(false, Ordering::Acquire)
            && !self.reported.swap(true, Ordering::Relaxed)
        {
            let dropped = self.dropped.load(Ordering::Relaxed);
            report(format_args!(
                "log output \"{}\" dropped lines: the queue is full (capacity {}), dropped_lines={dropped}",
                self.target.kind(),
                self.capacity
            ));
        }
    }
}

/// The layer's writer: one clone per event, each pushing the rendered line onto the
/// non-blocking queue. A push the queue refused in lossy mode still answers `Ok` and only
/// raises the queue's own [`ErrorCounter::dropped_lines`]; the layer notes the rise on the
/// shared [`DropWatch`] (no I/O, no blocking) and the worker reports it on stderr.
#[derive(Clone)]
pub(crate) struct Queue {
    inner: NonBlocking,
    counter: ErrorCounter,
    drops: Arc<DropWatch>,
}

impl Queue {
    fn new(inner: NonBlocking, counter: ErrorCounter, drops: Arc<DropWatch>) -> Self {
        Self {
            inner,
            counter,
            drops,
        }
    }
}

impl Write for Queue {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let placed = self.inner.write(buf);
        if placed.is_ok() {
            let dropped = self.counter.dropped_lines();
            if dropped > 0 {
                self.drops.seen(dropped);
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
    let drops = Arc::new(DropWatch::new(capacity, target.clone()));
    let reporting = ReportingWriter::new(
        writer,
        target,
        Arc::clone(&write_errors),
        Arc::clone(&drops),
    );
    let (non_blocking, guard) = NonBlockingBuilder::default()
        .buffered_lines_limit(capacity)
        .finish(reporting);
    let counter = non_blocking.error_counter();
    (
        Queue::new(non_blocking, counter.clone(), drops),
        Output {
            _guard: guard,
            write_errors,
            drops: counter,
        },
    )
}
