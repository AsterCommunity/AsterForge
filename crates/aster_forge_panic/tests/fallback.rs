//! Stderr fallback contracts (#92): what human output adds when the private
//! report is unavailable, and that runtime input never reaches the summary or
//! locatable fallback. Every case runs the real hook in a child process.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::exit,
    clippy::indexing_slicing,
    clippy::map_err_ignore,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use aster_forge_panic::{
    DiagnosticSink, InstallOutcome, LOCATABLE_BACKTRACE_FRAMES, PanicHookConfig, PanicOutput,
    PrivateReport, PublicDiagnostic, ReportWriter, StderrFallback, install_panic_hook,
};
use aster_forge_test::temp::TestTempDir;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};

const PAYLOAD_MARKER: &str = "FORGE-PAYLOAD-MARKER-92";
const THREAD_MARKER: &str = "FORGE-THREAD-MARKER-92";
const SUMMARY_WRITTEN: &str = "FallbackTest encountered an unexpected internal error. \
     Private diagnostic report: written. Timestamp: 2030-01-02T03:04:05.000Z";
const SUMMARY_UNAVAILABLE: &str = "FallbackTest encountered an unexpected internal error. \
     Private diagnostic report: unavailable. Timestamp: 2030-01-02T03:04:05.000Z";
const LOCATABLE_HEADER: &str = "=== FallbackTest Panic Diagnostic ===";
const FULL_HEADER: &str = "=== FallbackTest Panic Report ===";
const BLOCK_END: &str = "===============================";
const SUPPRESSED: &str = "panic report suppressed: another panic is being reported";

fn fixed_time() -> String {
    "2030-01-02T03:04:05.000Z".into()
}

/// Test-only transport, independent of the platform's private-file policy.
struct TestWriter(Mutex<std::fs::File>);
impl TestWriter {
    fn new(path: &Path) -> Self {
        Self(Mutex::new(std::fs::File::create(path).unwrap()))
    }
}
impl ReportWriter for TestWriter {
    fn write_report(&self, report: &str) -> io::Result<()> {
        self.0
            .try_lock()
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?
            .write_all(report.as_bytes())
    }
}

/// Accepts the first report, then fails like a full disk.
struct MidRunWriter {
    used: AtomicBool,
    writer: TestWriter,
}
impl ReportWriter for MidRunWriter {
    fn write_report(&self, report: &str) -> io::Result<()> {
        if self.used.swap(true, Ordering::SeqCst) {
            return Err(io::Error::other("FORGE-WRITER-ERROR no space left"));
        }
        self.writer.write_report(report)
    }
}

struct FailedWriter;
impl ReportWriter for FailedWriter {
    fn write_report(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("FORGE-WRITER-ERROR"))
    }
}

/// Holds the first report until the second panic has been skipped, then fails.
struct GateWriter {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}
impl ReportWriter for GateWriter {
    fn write_report(&self, _: &str) -> io::Result<()> {
        self.entered.wait();
        self.release.wait();
        Err(io::Error::other("FORGE-WRITER-ERROR"))
    }
}

struct JsonSink;
impl DiagnosticSink for JsonSink {
    fn emit(&self, event: &PublicDiagnostic) -> io::Result<()> {
        writeln!(
            io::stderr(),
            "{}",
            serde_json::json!({"code": "internal_error", "report_written": event.report == PrivateReport::Written})
        )
    }
}

/// A multi-line payload with the marker on its own line, in a thread whose
/// name carries the other marker.
fn panic_in_named_thread(name: String) {
    let joined = std::thread::Builder::new()
        .name(name)
        .spawn(|| panic!("first line\n{PAYLOAD_MARKER}\nlast line"))
        .unwrap()
        .join();
    assert!(joined.is_err());
}

/// `black_box` keeps optimized builds from turning the recursion into a loop.
#[inline(never)]
fn recurse_then_panic(depth: usize) -> usize {
    assert!(depth > 0, "{PAYLOAD_MARKER}");
    std::hint::black_box(recurse_then_panic(std::hint::black_box(depth - 1))) + 1
}

#[test]
fn fallback_child() {
    let Ok(output) = std::env::var("FORGE_FALLBACK_OUTPUT") else {
        return;
    };
    let writer = std::env::var("FORGE_FALLBACK_WRITER").unwrap();
    let scenario = std::env::var("FORGE_FALLBACK_SCENARIO").unwrap();
    let path = PathBuf::from(std::env::var_os("FORGE_FALLBACK_PATH").unwrap());
    let output = match output.as_str() {
        "summary" => PanicOutput::Human(StderrFallback::Summary),
        "locatable" => PanicOutput::Human(StderrFallback::Locatable),
        "full" => PanicOutput::Human(StderrFallback::FullReport),
        "silent" => PanicOutput::Silent,
        "json" => PanicOutput::Sink(Arc::new(JsonSink)),
        other => panic!("unknown output {other}"),
    };
    let mut config = PanicHookConfig::new("FallbackTest", "9.8.7", "https://example.test")
        .with_crash_log_path(&path)
        .with_output(output)
        .with_timestamp(fixed_time);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    match writer.as_str() {
        "ok" => config = config.with_report_writer(Arc::new(TestWriter::new(&path))),
        // The default private writer: Linux opens it, other platforms fail closed.
        "default" | "preopen" => {}
        "midrun" => {
            config = config.with_report_writer(Arc::new(MidRunWriter {
                used: AtomicBool::new(false),
                writer: TestWriter::new(&path),
            }));
        }
        "failed" => config = config.with_report_writer(Arc::new(FailedWriter)),
        "gate" => {
            config = config.with_report_writer(Arc::new(GateWriter {
                entered: entered.clone(),
                release: release.clone(),
            }));
        }
        other => panic!("unknown writer {other}"),
    }
    assert_eq!(install_panic_hook(config), InstallOutcome::Installed);
    match scenario.as_str() {
        "once" => panic_in_named_thread(THREAD_MARKER.into()),
        "twice" => {
            panic_in_named_thread(THREAD_MARKER.into());
            panic_in_named_thread(THREAD_MARKER.into());
        }
        "deep" => {
            let joined = std::thread::Builder::new()
                .name(THREAD_MARKER.into())
                .spawn(|| recurse_then_panic(2 * LOCATABLE_BACKTRACE_FRAMES))
                .unwrap()
                .join();
            assert!(joined.is_err());
        }
        "concurrent" => {
            let barrier = Arc::new(Barrier::new(9));
            let threads: Vec<_> = (0..8)
                .map(|index| {
                    let barrier = barrier.clone();
                    std::thread::Builder::new()
                        .name(format!("{THREAD_MARKER}-{index}"))
                        .spawn(move || {
                            barrier.wait();
                            panic!("first line\n{PAYLOAD_MARKER}\nlast line");
                        })
                        .unwrap()
                })
                .collect();
            barrier.wait();
            for thread in threads {
                assert!(thread.join().is_err());
            }
        }
        "busy" => {
            // Exit instead of hanging the test runner if the hook gate regresses.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(10));
                std::process::exit(9);
            });
            let first = std::thread::spawn(|| panic!("FORGE-FIRST {PAYLOAD_MARKER}"));
            entered.wait();
            assert!(
                std::thread::spawn(|| panic!("FORGE-SKIPPED"))
                    .join()
                    .is_err()
            );
            release.wait();
            assert!(first.join().is_err());
        }
        // A panic on the test thread: libtest reports a failed test (exit 101),
        // whatever happens to stderr.
        "main" => panic!("first line\n{PAYLOAD_MARKER}\nlast line"),
        other => panic!("unknown scenario {other}"),
    }
}

struct Run {
    stderr: String,
    report: Option<String>,
}

fn child(output: &str, writer: &str, scenario: &str, path: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "fallback_child", "--nocapture"])
        .env("FORGE_FALLBACK_OUTPUT", output)
        .env("FORGE_FALLBACK_WRITER", writer)
        .env("FORGE_FALLBACK_SCENARIO", scenario)
        .env("FORGE_FALLBACK_PATH", path);
    command
}

/// Runs one child. `preopen` points the default writer at a directory, which
/// it can't open on any platform.
fn run(output: &str, writer: &str, scenario: &str) -> Run {
    let dir = TestTempDir::new("panic-fallback");
    // macOS temp paths contain OS symlinks; resolve the trusted root first.
    let path = dir.path().canonicalize().unwrap().join("crash.log");
    if writer == "preopen" {
        std::fs::create_dir(&path).unwrap();
    }
    let result: Output = child(output, writer, scenario, &path).output().unwrap();
    let stderr = String::from_utf8(result.stderr)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(
        result.status.success(),
        "{output}/{writer}/{scenario}: {}\n{stderr}",
        result.status
    );
    assert!(!stderr.contains("FORGE-WRITER-ERROR"), "{stderr}");
    Run {
        stderr,
        report: path
            .is_file()
            .then(|| std::fs::read_to_string(&path).unwrap()),
    }
}

fn assert_no_runtime_input(stderr: &str) {
    for marker in [
        PAYLOAD_MARKER,
        THREAD_MARKER,
        "first line",
        "Thread:",
        "Message:",
    ] {
        assert!(!stderr.contains(marker), "{marker} leaked: {stderr}");
    }
}

fn frame_headers(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            let line = line.trim_start();
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            digits > 0 && line.as_bytes().get(digits) == Some(&b':')
        })
        .count()
}

/// Splits stderr into the summary line and the following block, checking the
/// block is whole: one header, one end marker, then a blank line. A suppressed-panic
/// notice is accepted only between whole events, never inside a summary or block.
fn summaries_and_blocks(stderr: &str, header: &str) -> Vec<(String, String)> {
    let mut events = Vec::new();
    let mut rest = stderr;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(&format!("{SUPPRESSED}\n")) {
            rest = after;
            continue;
        }
        let (summary, after) = rest.split_once('\n').unwrap();
        assert_eq!(summary, SUMMARY_UNAVAILABLE, "{stderr}");
        let end = after.find(&format!("\n{BLOCK_END}\n\n")).map_or_else(
            || panic!("unterminated block: {stderr}"),
            |index| index + BLOCK_END.len() + 3,
        );
        let block = &after[..end];
        assert!(
            !block.contains(SUPPRESSED),
            "suppressed notice inside a diagnostic block: {stderr}"
        );
        assert!(block.starts_with(header), "{stderr}");
        assert_eq!(block.matches(header).count(), 1, "{stderr}");
        events.push((summary.to_owned(), block.to_owned()));
        rest = &after[end..];
    }
    events
}

fn assert_locatable(block: &str) {
    assert!(block.contains("\nVersion:   9.8.7\n"), "{block}");
    assert!(
        block.contains(&format!("\nPlatform:  {}\n", std::env::consts::OS)),
        "{block}"
    );
    assert!(
        block.contains("\nTimestamp: 2030-01-02T03:04:05.000Z\n"),
        "{block}"
    );
    assert!(
        block
            .replace('\\', "/")
            .contains("\nLocation:  crates/aster_forge_panic/tests/fallback.rs:"),
        "{block}"
    );
    assert!(block.contains("\nBacktrace:\n"), "{block}");
    let frames = frame_headers(block);
    assert!(
        (1..=LOCATABLE_BACKTRACE_FRAMES).contains(&frames),
        "{frames}: {block}"
    );
    assert_no_runtime_input(block);
}

#[test]
fn written_private_report_keeps_only_the_summary() {
    for output in ["summary", "locatable", "full"] {
        let run = run(output, "ok", "once");
        assert_eq!(run.stderr, format!("{SUMMARY_WRITTEN}\n"), "{output}");
        let report = run.report.unwrap();
        assert!(report.starts_with(FULL_HEADER));
        assert!(report.contains(&format!("Thread:    {THREAD_MARKER}\n")));
        assert!(report.contains(&format!("first line\n{PAYLOAD_MARKER}\nlast line")));
    }
}

/// The default writer is the platform split behind #92: Linux writes the
/// private report, macOS and Windows fail closed and fall back to stderr.
#[test]
fn default_writer_falls_back_where_the_platform_fails_closed() {
    let run = run("locatable", "default", "once");
    if cfg!(target_os = "linux") {
        assert_eq!(run.stderr, format!("{SUMMARY_WRITTEN}\n"));
        assert!(run.report.unwrap().contains(PAYLOAD_MARKER));
    } else {
        assert!(run.report.is_none());
        let events = summaries_and_blocks(&run.stderr, LOCATABLE_HEADER);
        assert_eq!(events.len(), 1, "{}", run.stderr);
        assert_locatable(&events[0].1);
    }
}

#[test]
fn preopen_failure_emits_only_the_selected_fallback() {
    let summary = run("summary", "preopen", "once");
    assert_eq!(summary.stderr, format!("{SUMMARY_UNAVAILABLE}\n"));

    let locatable = run("locatable", "preopen", "once");
    let events = summaries_and_blocks(&locatable.stderr, LOCATABLE_HEADER);
    assert_eq!(events.len(), 1, "{}", locatable.stderr);
    assert_locatable(&events[0].1);
    assert_no_runtime_input(&locatable.stderr);

    // Only the explicit full fallback carries the raw payload and thread name.
    let full = run("full", "preopen", "once");
    let events = summaries_and_blocks(&full.stderr, FULL_HEADER);
    assert_eq!(events.len(), 1, "{}", full.stderr);
    let block = &events[0].1;
    assert!(block.contains(&format!("Thread:    {THREAD_MARKER}\n")));
    assert!(block.contains(&format!(
        "Message:   first line\n{PAYLOAD_MARKER}\nlast line\n"
    )));
    assert!(block.contains("Report:    https://example.test/issues/new"));
    for run in [summary, locatable, full] {
        assert!(run.report.is_none());
    }
}

#[test]
fn write_failing_mid_run_switches_to_the_fallback() {
    let run = run("locatable", "midrun", "twice");
    let (first, rest) = run.stderr.split_once('\n').unwrap();
    assert_eq!(first, SUMMARY_WRITTEN, "{}", run.stderr);
    let events = summaries_and_blocks(rest, LOCATABLE_HEADER);
    assert_eq!(events.len(), 1, "{}", run.stderr);
    assert_locatable(&events[0].1);
    let report = run.report.unwrap();
    assert_eq!(report.matches(FULL_HEADER).count(), 1);
    assert!(report.contains(PAYLOAD_MARKER));
}

#[test]
fn quiet_and_structured_output_never_fall_back() {
    for writer in ["preopen", "failed"] {
        assert_eq!(run("silent", writer, "twice").stderr, "", "{writer}");
        let stderr = run("json", writer, "twice").stderr;
        let events: Vec<serde_json::Value> = stderr
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2, "{stderr}");
        for event in events {
            assert_eq!(
                event,
                serde_json::json!({"code": "internal_error", "report_written": false})
            );
        }
    }
}

#[test]
fn real_backtrace_is_bounded_to_the_frame_limit() {
    let run = run("locatable", "failed", "deep");
    let events = summaries_and_blocks(&run.stderr, LOCATABLE_HEADER);
    assert_eq!(events.len(), 1, "{}", run.stderr);
    let block = &events[0].1;
    assert_locatable(block);
    assert_eq!(frame_headers(block), LOCATABLE_BACKTRACE_FRAMES, "{block}");
    assert!(block.contains(" more frame(s) omitted\n"), "{block}");
}

/// A suppressed-panic line inside a diagnostic block is interleaving and must fail the parser,
/// not be silently stripped.
#[test]
#[should_panic(expected = "suppressed notice inside a diagnostic block")]
fn suppressed_notice_inside_a_block_is_rejected() {
    let stderr =
        format!("{SUMMARY_UNAVAILABLE}\n{LOCATABLE_HEADER}\n{SUPPRESSED}\nbody\n{BLOCK_END}\n\n");
    let _ = summaries_and_blocks(&stderr, LOCATABLE_HEADER);
}

#[test]
fn concurrent_panics_keep_each_fallback_whole() {
    // Deterministic: the second panic arrives while the first is in the writer.
    let busy = run("locatable", "gate", "busy");
    assert_eq!(
        busy.stderr.matches(SUPPRESSED).count(),
        1,
        "{}",
        busy.stderr
    );
    let events = summaries_and_blocks(&busy.stderr, LOCATABLE_HEADER);
    assert_eq!(events.len(), 1, "{}", busy.stderr);
    assert_locatable(&events[0].1);
    assert!(!busy.stderr.contains("FORGE-SKIPPED"));
    assert!(!busy.stderr.contains("FORGE-FIRST"));

    // Free-running: whichever panics are reported, each block stays contiguous.
    for (output, header) in [("locatable", LOCATABLE_HEADER), ("full", FULL_HEADER)] {
        let run = run(output, "failed", "concurrent");
        let events = summaries_and_blocks(&run.stderr, header);
        assert!((1..=8).contains(&events.len()), "{}", run.stderr);
        if output == "locatable" {
            for (_, block) in &events {
                assert_locatable(block);
            }
            assert_no_runtime_input(&run.stderr);
        } else {
            assert_eq!(
                run.stderr.matches(PAYLOAD_MARKER).count(),
                events.len(),
                "{}",
                run.stderr
            );
        }
    }
}

/// A closed or broken stderr must not turn a reported panic into an abort or
/// a signal: the child exits exactly as it does with a working stderr.
#[cfg(unix)]
#[test]
fn broken_stderr_keeps_the_exit_status() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    for output in ["locatable", "full"] {
        for (scenario, expected) in [("concurrent", Some(0)), ("main", Some(101))] {
            for stderr in ["working", "closed", "broken"] {
                let dir = TestTempDir::new("panic-fallback-stderr");
                let path = dir.path().canonicalize().unwrap().join("crash.log");
                let mut command = if stderr == "closed" {
                    let mut command = Command::new("/bin/sh");
                    command
                        .args(["-c", "exec \"$@\" 2>&-", "panic-child"])
                        .arg(std::env::current_exe().unwrap())
                        .args(["--exact", "fallback_child", "--nocapture"])
                        .env("FORGE_FALLBACK_OUTPUT", output)
                        .env("FORGE_FALLBACK_WRITER", "failed")
                        .env("FORGE_FALLBACK_SCENARIO", scenario)
                        .env("FORGE_FALLBACK_PATH", &path);
                    command
                } else {
                    child(output, "failed", scenario, &path)
                };
                if stderr == "broken" {
                    let (reader, writer) = UnixStream::pair().unwrap();
                    drop(reader);
                    command.stderr(Stdio::from(OwnedFd::from(writer)));
                } else if stderr == "working" {
                    command.stderr(Stdio::null());
                }
                let status = command.stdout(Stdio::null()).status().unwrap();
                assert_eq!(status.code(), expected, "{output}/{scenario}/{stderr}");
            }
        }
    }
}
