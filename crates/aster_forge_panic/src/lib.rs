//! Process-wide best-effort panic reporting for executable entrypoints.
//!
//! Full reports can contain sensitive payloads and source paths. Only the report
//! writer receives them; public sinks receive a separate, minimal diagnostic.
//! When the private report cannot be written, human output follows the
//! application's explicit [`StderrFallback`] policy.
//! Libraries must not install this hook. Callbacks must never panic or block:
//! Rust aborts on a panic inside a panic hook, even with `catch_unwind`.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

use std::any::Any;
use std::io::{self, Write};
use std::panic;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

pub use private_file::PrivateReportWriter;
mod private_file;

/// Default private report destination.
pub const DEFAULT_CRASH_LOG_PATH: &str = "data/crash.log";
/// Default repository issue template.
pub const DEFAULT_ISSUE_TEMPLATE: &str = "issues/new?template=bug_report.yml";
/// Most backtrace frames a [`StderrFallback::Locatable`] diagnostic prints.
/// Further frames are counted and reported as omitted.
pub const LOCATABLE_BACKTRACE_FRAMES: usize = 32;
static INSTALLED: OnceLock<()> = OnceLock::new();

/// Receives sensitive developer reports. Implementations must not panic or wait
/// for locks; return an IO error when busy. Errors are never exposed publicly.
pub trait ReportWriter: Send + Sync {
    /// Writes one complete report on a best-effort basis.
    ///
    /// # Errors
    /// Returns an IO error when the destination is unavailable or busy.
    fn write_report(&self, report: &str) -> io::Result<()>;
}

/// Minimal public diagnostic, deliberately excluding payload, location,
/// backtrace, file paths and writer error text. Products own their JSON envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicDiagnostic {
    /// Product identity.
    pub app_name: String,
    /// UTC RFC3339 timestamp (or a product-provided timestamp).
    pub timestamp: String,
    /// Whether the private report writer succeeded.
    pub report: PrivateReport,
}

/// Whether the private crash report was written ([`PublicDiagnostic::report`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateReport {
    /// The report writer stored it.
    Written,
    /// The writer failed or is busy: the public output's fallback applies.
    Unavailable,
}

/// Public output policy. A custom sink receives no developer report.
#[derive(Clone)]
pub enum PanicOutput {
    /// Best-effort human notice on stderr, plus the selected fallback when the
    /// private report could not be written.
    Human(StderrFallback),
    /// No public output at all, whatever happened to the private report.
    Silent,
    /// Product-defined output (for example a JSON envelope). The sink only
    /// receives [`PublicDiagnostic`]; no fallback is written beside it.
    Sink(Arc<dyn DiagnosticSink>),
}

impl Default for PanicOutput {
    /// Human output with the summary-only fallback.
    fn default() -> Self {
        Self::Human(StderrFallback::Summary)
    }
}

/// What human output adds on stderr when the private report was not written.
///
/// A written report always produces only the summary line. The application
/// chooses the fallback; Forge never widens it on its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StderrFallback {
    /// Only the summary line, which says the private report is unavailable.
    #[default]
    Summary,
    /// The summary line, then a locatable diagnostic: application name,
    /// version, platform, timestamp, panic location and at most
    /// [`LOCATABLE_BACKTRACE_FRAMES`] backtrace frames. It never contains the
    /// panic payload or the thread name, which can carry runtime input.
    Locatable,
    /// The summary line, then the complete private report, including the raw
    /// payload and thread name. Only for operators who control where stderr goes.
    FullReport,
}

/// Public output adapter. Must not panic or block; errors are ignored.
pub trait DiagnosticSink: Send + Sync {
    /// Emits a public diagnostic without receiving sensitive context.
    ///
    /// # Errors
    /// Returns an IO error when public output is unavailable.
    fn emit(&self, diagnostic: &PublicDiagnostic) -> io::Result<()>;
}

/// Panic reporting configuration; installation is explicit and process-wide.
#[derive(Clone)]
pub struct PanicHookConfig {
    /// Product name in the private report and public diagnostic.
    pub app_name: String,
    /// Product version in the private report.
    pub version: String,
    /// Repository URL in the private report only.
    pub repository: String,
    /// Default writer destination; ignored when a custom writer is supplied.
    pub crash_log_path: PathBuf,
    /// Repository-relative issue template in the private report.
    pub issue_template: String,
    /// Public output policy; defaults to human stderr with the summary-only fallback.
    pub output: PanicOutput,
    /// Product-owned secure writer, replacing the default file writer.
    pub report_writer: Option<Arc<dyn ReportWriter>>,
    /// Timestamp source. Defaults to UTC RFC3339 milliseconds. Must not panic.
    pub timestamp: fn() -> String,
}

impl PanicHookConfig {
    /// Creates configuration with private file output and a safe human notice.
    pub fn new(
        app_name: impl Into<String>,
        version: impl Into<String>,
        repository: impl Into<String>,
    ) -> Self {
        Self {
            app_name: app_name.into(),
            version: version.into(),
            repository: repository.into(),
            crash_log_path: DEFAULT_CRASH_LOG_PATH.into(),
            issue_template: DEFAULT_ISSUE_TEMPLATE.into(),
            output: PanicOutput::default(),
            report_writer: None,
            timestamp: utc_timestamp,
        }
    }
    /// Overrides the default private report path.
    #[must_use]
    pub fn with_crash_log_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.crash_log_path = path.into();
        self
    }
    /// Overrides the private report's issue target.
    #[must_use]
    pub fn with_issue_template(mut self, template: impl Into<String>) -> Self {
        self.issue_template = template.into();
        self
    }
    /// Selects human, silent or product-defined public output.
    #[must_use]
    pub fn with_output(mut self, output: PanicOutput) -> Self {
        self.output = output;
        self
    }
    /// Injects the product's private file/privacy policy.
    #[must_use]
    pub fn with_report_writer(mut self, writer: Arc<dyn ReportWriter>) -> Self {
        self.report_writer = Some(writer);
        self
    }
    /// Selects a deterministic or product-defined timestamp source.
    #[must_use]
    pub fn with_timestamp(mut self, timestamp: fn() -> String) -> Self {
        self.timestamp = timestamp;
        self
    }
}

/// Outcome of an explicit installation attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Replaced the prior host hook; it is not chained to prevent raw output.
    Installed,
    /// No global changes; even a subsequently installed host hook is retained.
    AlreadyInstalled,
    /// Installation from a panicking thread is rejected without calling `set_hook`.
    PanickingThread,
}

/// Installs once, only from the executable entrypoint before spawning threads.
/// Replaces (does not chain) the existing hook. Repeated calls never reinstall,
/// even if the host later replaces our hook. Concurrent host `set_hook` calls are
/// outside this contract. This does not recover panics or select an exit code.
pub fn install_panic_hook(config: PanicHookConfig) -> InstallOutcome {
    if std::thread::panicking() {
        return InstallOutcome::PanickingThread;
    }
    let mut outcome = InstallOutcome::AlreadyInstalled;
    INSTALLED.get_or_init(|| {
        let writer = config.report_writer.clone().unwrap_or_else(|| {
            Arc::new(PrivateReportWriter::new(&config.crash_log_path)) as Arc<dyn ReportWriter>
        });
        // Serialize the complete hook without waiting. Concurrent panics are
        // dropped while a report/sink is active, without waiting for this gate;
        // Human output still writes a fixed summary line for the dropped panic.
        let gate = Mutex::new(());
        panic::set_hook(Box::new(move |info| {
            let Ok(_guard) = gate.try_lock() else {
                if matches!(&config.output, PanicOutput::Human(_)) {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "inside the panic hook a closed or broken stderr is ignored and \
                                  never changes the exit path"
                    )]
                    let _ = io::stderr()
                        .write_all(b"panic report suppressed: another panic is being reported\n");
                }
                return;
            };
            let thread = std::thread::current();
            let context = PanicContext {
                locatable: LocatableContext {
                    app_name: config.app_name.clone(),
                    version: config.version.clone(),
                    platform: std::env::consts::OS,
                    timestamp: (config.timestamp)(),
                    location: format_location(
                        info.location()
                            .map(|loc| (loc.file(), loc.line(), loc.column())),
                    ),
                },
                repository: config.repository.clone(),
                issue_template: config.issue_template.clone(),
                thread_name: thread.name().unwrap_or("<unnamed>").to_string(),
                message: panic_payload_message(info.payload()),
            };
            // One capture serves the private report and any stderr fallback.
            let backtrace = std::backtrace::Backtrace::force_capture().to_string();
            let report = render_crash_report(&context, &backtrace);
            let diagnostic = PublicDiagnostic {
                app_name: context.locatable.app_name.clone(),
                timestamp: context.locatable.timestamp.clone(),
                report: if writer.write_report(&report).is_ok() {
                    PrivateReport::Written
                } else {
                    PrivateReport::Unavailable
                },
            };
            match &config.output {
                PanicOutput::Human(fallback) => {
                    let mut notice = human_notice(&diagnostic);
                    notice.push('\n');
                    if diagnostic.report == PrivateReport::Unavailable {
                        match fallback {
                            StderrFallback::Summary => {}
                            StderrFallback::Locatable => notice.push_str(
                                &render_locatable_diagnostic(&context.locatable, &backtrace),
                            ),
                            StderrFallback::FullReport => notice.push_str(&report),
                        }
                    }
                    // One write keeps the block whole.
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a closed or broken stderr is ignored and never changes the \
                                  exit path"
                    )]
                    let _ = io::stderr().write_all(notice.as_bytes());
                }
                PanicOutput::Silent => {}
                PanicOutput::Sink(sink) => {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "inside the panic hook a failed sink has nowhere to report, and \
                                  it must not change the exit path"
                    )]
                    let _ = sink.emit(&diagnostic);
                }
            }
        }));
        outcome = InstallOutcome::Installed;
    });
    outcome
}

/// Produces the default public UTC timestamp with a fixed precision.
#[expect(
    clippy::disallowed_methods,
    reason = "the default crash-report timestamp: text for a human reading the report, never \
              stored or compared; it runs inside the panic hook of this dependency-light L0 crate, \
              which has no aster_forge_utils Clock, and products inject their own source with \
              PanicHookConfig::with_timestamp"
)]
fn utc_timestamp() -> String {
    let now = std::time::SystemTime::now();
    let nanos = match now.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()),
        // Exact: a non-negative `i128` always has a negation.
        Err(error) => i128::try_from(error.duration().as_nanos()).map(i128::saturating_neg),
    };
    nanos.map_or_else(|_| "<timestamp unavailable>".into(), format_timestamp)
}

fn format_timestamp(nanos: i128) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|timestamp| {
            timestamp
                .format(time::macros::format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                ))
                .ok()
        })
        .unwrap_or_else(|| "<timestamp unavailable>".into())
}
/// Renders private source context, including panics without a source location.
fn format_location(location: Option<(&str, u32, u32)>) -> String {
    location.map_or_else(
        || "<unknown>".into(),
        |(file, line, column)| format!("{file}:{line}:{column}"),
    )
}
/// Renders only the deliberately limited public diagnostic fields.
fn human_notice(diagnostic: &PublicDiagnostic) -> String {
    format!(
        "{} encountered an unexpected internal error. Private diagnostic report: {}. Timestamp: {}",
        diagnostic.app_name,
        match diagnostic.report {
            PrivateReport::Written => "written",
            PrivateReport::Unavailable => "unavailable",
        },
        diagnostic.timestamp
    )
}

/// Fields that may leave the process on stderr in the locatable fallback.
/// Runtime input (payload, thread name) is deliberately not part of this type.
struct LocatableContext {
    app_name: String,
    version: String,
    platform: &'static str,
    timestamp: String,
    location: String,
}

/// Complete developer context for the private report.
struct PanicContext {
    locatable: LocatableContext,
    repository: String,
    issue_template: String,
    thread_name: String,
    message: String,
}

/// Extracts common string payloads without exposing them to public sinks.
fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Combines explicit repository metadata for the private report.
fn issue_report_target(repository: &str, issue_template: &str) -> String {
    let repository = repository.trim_end_matches('/');
    let issue_template = issue_template.trim_start_matches('/');
    if repository.is_empty() {
        "the project issue tracker".to_string()
    } else if issue_template.is_empty() {
        repository.to_string()
    } else {
        format!("{repository}/{issue_template}")
    }
}

/// Renders sensitive developer context for the private writer, or for stderr
/// only under [`StderrFallback::FullReport`].
fn render_crash_report(context: &PanicContext, backtrace: &str) -> String {
    let report_target = issue_report_target(&context.repository, &context.issue_template);
    let locatable = &context.locatable;
    format!(
        "=== {} Panic Report ===\n\
         Version:   {}\n\
         Platform:  {}\n\
         Timestamp: {}\n\
         Thread:    {}\n\
         Location:  {}\n\
         Message:   {}\n\
         Report:    {}\n\
         Backtrace:\n{}\n\
         ===============================\n\n",
        locatable.app_name,
        locatable.version,
        locatable.platform,
        locatable.timestamp,
        context.thread_name,
        locatable.location,
        context.message,
        report_target,
        backtrace.trim_end()
    )
}

/// Renders the locatable stderr fallback from fields free of runtime input.
fn render_locatable_diagnostic(context: &LocatableContext, backtrace: &str) -> String {
    let bounded = BoundedBacktrace::new(backtrace, LOCATABLE_BACKTRACE_FRAMES);
    let mut text = format!(
        "=== {} Panic Diagnostic ===\n\
         Version:   {}\n\
         Platform:  {}\n\
         Timestamp: {}\n\
         Location:  {}\n\
         Backtrace:\n{}\n",
        context.app_name,
        context.version,
        context.platform,
        context.timestamp,
        context.location,
        bounded.kept.trim_end(),
    );
    if bounded.omitted > 0 {
        text.push_str("  ... ");
        text.push_str(&bounded.omitted.to_string());
        text.push_str(" more frame(s) omitted\n");
    }
    text.push_str("===============================\n\n");
    text
}

/// The leading frames of a rendered backtrace and the number cut off.
#[derive(Debug, PartialEq, Eq)]
struct BoundedBacktrace<'a> {
    kept: &'a str,
    omitted: usize,
}

impl<'a> BoundedBacktrace<'a> {
    /// Keeps at most `max_frames` frames of `std::backtrace::Backtrace`'s
    /// rendering: a frame starts at a line whose first non-blank text is
    /// `<index>:`, and its `at <file>` lines stay with it.
    fn new(backtrace: &'a str, max_frames: usize) -> Self {
        let mut frames = 0_usize;
        let mut cut = None;
        let mut offset = 0_usize;
        for line in backtrace.split_inclusive('\n') {
            if is_frame_header(line) {
                if frames == max_frames && cut.is_none() {
                    cut = Some(offset);
                }
                frames = frames.saturating_add(1);
            }
            // The offsets sum line lengths of `backtrace`, so they stay within its length.
            offset = offset.saturating_add(line.len());
        }
        // `cut` is the start of a line, so it is a character boundary.
        match cut.and_then(|cut| backtrace.split_at_checked(cut)) {
            Some((kept, _)) => Self {
                kept,
                omitted: frames.saturating_sub(max_frames),
            },
            None => Self {
                kept: backtrace,
                omitted: 0,
            },
        }
    }
}

/// Whether a backtrace line opens a frame (`   12: symbol`).
fn is_frame_header(line: &str) -> bool {
    let line = line.trim_start();
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && line.as_bytes().get(digits) == Some(&b':')
}

#[cfg(test)]
#[expect(clippy::string_slice, reason = "test code: a panic fails the test")]
mod tests {
    use crate::{
        BoundedBacktrace, LOCATABLE_BACKTRACE_FRAMES, LocatableContext, format_location,
        format_timestamp, panic_payload_message, render_locatable_diagnostic, utc_timestamp,
    };

    fn frames(count: usize) -> String {
        use std::fmt::Write;
        (0..count).fold(String::new(), |mut text, index| {
            writeln!(
                text,
                "  {index:>2}: frame_{index}\n             at src/lib.rs:{index}:1"
            )
            .unwrap();
            text
        })
    }

    #[test]
    fn backtrace_bound_keeps_exactly_the_limit() {
        for (count, limit, kept, omitted) in [
            (0, 3, 0, 0),
            (2, 3, 2, 0),
            (3, 3, 3, 0),
            (4, 3, 3, 1),
            (9, 3, 3, 6),
            (1, 0, 0, 1),
        ] {
            let backtrace = frames(count);
            let bounded = BoundedBacktrace::new(&backtrace, limit);
            assert_eq!(bounded.omitted, omitted, "{count}/{limit}");
            assert_eq!(bounded.kept, frames(kept), "{count}/{limit}");
        }
        // Text without frame headers ("disabled backtrace") is kept whole.
        assert_eq!(
            BoundedBacktrace::new("disabled backtrace", 0),
            BoundedBacktrace {
                kept: "disabled backtrace",
                omitted: 0
            }
        );
        // Inline frames reuse the index format; `at` lines never count.
        assert_eq!(
            BoundedBacktrace::new("   0: a\n      at 1: b\n   1: c\n", 1).omitted,
            1
        );
    }

    #[test]
    fn locatable_diagnostic_at_and_over_the_frame_limit() {
        let context = LocatableContext {
            app_name: "App".into(),
            version: "1.2.3".into(),
            platform: "linux",
            timestamp: "2030-01-02T03:04:05.000Z".into(),
            location: "src/main.rs:7:9".into(),
        };
        let at_limit = render_locatable_diagnostic(&context, &frames(LOCATABLE_BACKTRACE_FRAMES));
        assert!(at_limit.starts_with("=== App Panic Diagnostic ===\nVersion:   1.2.3\n"));
        assert!(at_limit.contains("Location:  src/main.rs:7:9\n"));
        assert!(at_limit.contains(&format!("frame_{}\n", LOCATABLE_BACKTRACE_FRAMES - 1)));
        assert!(!at_limit.contains("omitted"));
        let over = render_locatable_diagnostic(&context, &frames(LOCATABLE_BACKTRACE_FRAMES + 1));
        assert!(over.contains(&format!("frame_{}\n", LOCATABLE_BACKTRACE_FRAMES - 1)));
        assert!(!over.contains(&format!("frame_{LOCATABLE_BACKTRACE_FRAMES}\n")));
        assert!(over.contains("\n  ... 1 more frame(s) omitted\n"));
        assert!(over.ends_with("===============================\n\n"));
    }
    #[test]
    fn payload_location_and_time() {
        assert_eq!(panic_payload_message(&42_u32), "<non-string panic payload>");
        assert_eq!(panic_payload_message(&"secret"), "secret");
        assert_eq!(panic_payload_message(&String::from("owned")), "owned");
        assert_eq!(format_location(None), "<unknown>");
        let timestamp = utc_timestamp();
        assert!(timestamp.ends_with('Z'));
        assert_eq!(timestamp.len(), 24);
        assert_eq!(&timestamp[19..20], ".");
    }

    #[test]
    fn utc_timestamp_preserves_milliseconds_and_calendar_boundaries() {
        for (seconds, nanos, expected) in [
            (0, 0, "1970-01-01T00:00:00.000Z"),
            (0, 1, "1970-01-01T00:00:00.000Z"),
            (0, 999_999_999, "1970-01-01T00:00:00.999Z"),
            (1, 1_000_000, "1970-01-01T00:00:01.001Z"),
            (86_399, 999_999_999, "1970-01-01T23:59:59.999Z"),
            (86_400, 0, "1970-01-02T00:00:00.000Z"),
            (951_782_400, 123_456_789, "2000-02-29T00:00:00.123Z"),
            (4_102_444_799_i64, 999_999_999, "2099-12-31T23:59:59.999Z"),
        ] {
            assert_eq!(
                format_timestamp(i128::from(seconds) * 1_000_000_000 + i128::from(nanos)),
                expected
            );
        }
        assert_eq!(format_timestamp(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(format_timestamp(-1_001_000_000), "1969-12-31T23:59:58.999Z");
    }

    #[test]
    fn out_of_range_system_time_does_not_panic_inside_the_hook() {
        for nanos in [
            i128::MIN,
            -400_000_000_000_000_000_000,
            400_000_000_000_000_000_000,
            i128::MAX,
        ] {
            assert_eq!(format_timestamp(nanos), "<timestamp unavailable>");
        }
    }
}
