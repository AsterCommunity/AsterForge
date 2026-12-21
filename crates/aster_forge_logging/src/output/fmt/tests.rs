//! The fmt output's files: naming, directories, retention and failures.
#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt as _;

use super::file;
use crate::filter::Filter;
use crate::{LogFormat, LoggingConfig, LoggingInitError, Retention, Rotation};

/// A fresh directory under the system temp dir, removed on drop. The process id and a
/// per-process counter make the name unique without reading a clock.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "aster-forge-logging-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // A directory left by an earlier process with the same id must not leak into this test.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("readable directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// Writes one INFO event through a file output and returns the file's contents.
fn write_one(path: &Path, format: LogFormat, rotation: Rotation) -> String {
    let (layer, guard) = file(path, format, rotation, None).expect("file output");
    let subscriber = Registry::default()
        .with(Filter::from_config(&LoggingConfig::default()).to_targets())
        .with(vec![layer]);
    tracing::subscriber::with_default(subscriber, || {
        crate::info!(attempt = 2_u32, "written to the file");
        crate::debug!("filtered out at info");
    });
    drop(guard);
    let directory = path.parent().expect("parent");
    let names = file_names(directory);
    assert_eq!(names.len(), 1, "{names:?}");
    std::fs::read_to_string(directory.join(&names[0])).expect("log file")
}

/// `rotation = "never"` appends to exactly the configured file, creating missing directories.
#[test]
fn never_writes_the_exact_path_in_a_created_directory() {
    let temp = TempDir::new("never");
    let path = temp.path().join("nested").join("service.log");
    let text = write_one(&path, LogFormat::Text, Rotation::Never);
    assert!(path.exists());
    assert!(
        text.contains("written to the file") && text.contains("attempt=2"),
        "{text}"
    );
    assert!(!text.contains("filtered out"), "{text}");
    assert!(!text.contains('\u{1b}'), "no colours in files: {text}");

    // A second output on the same file appends.
    let again = write_one(&path, LogFormat::Text, Rotation::Never);
    assert_eq!(again.matches("written to the file").count(), 2);
}

/// Rotation puts the date between stem and extension; a name without an extension gets it at the
/// end.
#[test]
fn rotation_names_files_by_date() {
    let temp = TempDir::new("daily");
    let text = write_one(
        &temp.path().join("aster.log"),
        LogFormat::Text,
        Rotation::Daily,
    );
    assert!(text.contains("written to the file"));
    let name = &file_names(temp.path())[0];
    assert!(
        name.starts_with("aster.")
            && Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "log")
            && name.len() == "aster.2026-12-06.log".len(),
        "{name}"
    );

    let temp = TempDir::new("hourly");
    write_one(
        &temp.path().join("aster"),
        LogFormat::Text,
        Rotation::Hourly,
    );
    let name = &file_names(temp.path())[0];
    assert!(
        name.starts_with("aster.") && name.len() == "aster.2026-12-06-13".len(),
        "{name}"
    );
}

/// JSON lines are parseable objects with the message and fields.
#[test]
fn json_lines_parse() {
    let temp = TempDir::new("json");
    let text = write_one(
        &temp.path().join("aster.log"),
        LogFormat::Json,
        Rotation::Never,
    );
    let line: serde_json::Value =
        serde_json::from_str(text.lines().next().expect("one line")).expect("JSON line");
    assert_eq!(line["level"], "INFO");
    assert_eq!(line["fields"]["message"], "written to the file");
    assert_eq!(line["fields"]["attempt"], 2);
}

/// Retention keeps the newest N rotated files by their date and leaves every other file alone,
/// including ones that share the stem and extension.
#[test]
fn retention_prunes_only_this_outputs_old_files() {
    let temp = TempDir::new("retention");
    for old in [
        "aster.2020-01-03.log",
        "aster.2020-01-02.log",
        "aster.2020-01-01.log",
    ] {
        std::fs::write(temp.path().join(old), "old\n").expect("old file");
    }
    for neighbour in [
        "unrelated.txt",
        "aster.notes",
        "aster.backup.log",
        "aster.log.bak",
    ] {
        std::fs::write(temp.path().join(neighbour), "keep\n").expect("neighbour");
    }
    let retention = Retention::Files(std::num::NonZeroU32::new(2).expect("positive"));
    let (layer, guard) = file(
        &temp.path().join("aster.log"),
        LogFormat::Text,
        Rotation::Daily,
        Some(retention),
    )
    .expect("file output");
    drop((layer, guard));
    let names = file_names(temp.path());
    for kept in [
        "unrelated.txt",
        "aster.notes",
        "aster.backup.log",
        "aster.log.bak",
        "aster.2020-01-03.log",
    ] {
        assert!(names.contains(&kept.to_owned()), "{kept} in {names:?}");
    }
    // Today's file plus the newest old one: 4 neighbours + 2 rotated.
    assert_eq!(names.len(), 6, "{names:?}");
}

/// A file that cannot be created is an error naming the path, for both rotation modes.
#[test]
fn an_unopenable_file_is_an_error() {
    let temp = TempDir::new("unopenable");
    let blocker = temp.path().join("not-a-directory");
    std::fs::write(&blocker, "file").expect("blocker");
    for rotation in [Rotation::Never, Rotation::Daily] {
        let path = blocker.join("aster.log");
        match file(&path, LogFormat::Text, rotation, None) {
            Err(LoggingInitError::File { path: reported, .. }) => assert_eq!(reported, path),
            Err(other) => panic!("expected a file error, got {other:?}"),
            Ok(_) => panic!("a path under a file cannot be opened"),
        }
    }
}

/// A line the full queue refused is counted in `dropped_lines`; a write the sink refused is
/// counted in `write_errors`. The queue's capacity is one and its worker is blocked inside the
/// first write, so the boundary is exact: the first line is being written, the second waits in
/// the queue, the third and fourth are dropped.
#[test]
fn sink_health_counts_dropped_lines_and_refused_writes() {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::sink::{Target, spawn};
    use crate::SinkHealth;

    struct Blocked(Arc<(std::sync::Mutex<(bool, bool)>, std::sync::Condvar)>);

    struct Refuses;

    impl std::io::Write for Refuses {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl std::io::Write for Blocked {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let (lock, cond) = &*self.0;
            let mut state = lock.lock().expect("block lock");
            state.0 = true;
            cond.notify_all();
            while !state.1 {
                state = cond.wait(state).expect("block lock");
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let state = Arc::new((
        std::sync::Mutex::new((false, false)),
        std::sync::Condvar::new(),
    ));
    let (mut queue, output) = spawn(Blocked(Arc::clone(&state)), Target::Stdout, 1);
    queue.write_all(b"first\n").expect("queued");
    {
        let (lock, cond) = &*state;
        let mut guard = lock.lock().expect("block lock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !guard.0 {
            assert!(
                Instant::now() < deadline,
                "the worker did not start writing"
            );
            guard = cond
                .wait_timeout(guard, Duration::from_millis(10))
                .expect("block lock")
                .0;
        }
    }
    queue.write_all(b"second\n").expect("queued");
    queue
        .write_all(b"third\n")
        .expect("a lossy queue answers ok");
    queue
        .write_all(b"fourth\n")
        .expect("a lossy queue answers ok");
    assert_eq!(
        output.health(),
        SinkHealth {
            dropped_lines: 2,
            write_errors: 0
        },
        "two lines dropped behind the one being written and the one waiting"
    );
    {
        let (lock, cond) = &*state;
        lock.lock().expect("block lock").1 = true;
        cond.notify_all();
    }
    drop(queue);
    drop(output);

    let (mut queue, output) = spawn(Refuses, Target::File(PathBuf::from("aster.log")), 16);
    queue.write_all(b"one\n").expect("queued");
    queue.write_all(b"two\n").expect("queued");
    let deadline = Instant::now() + Duration::from_secs(10);
    while output.health().write_errors < 2 {
        assert!(
            Instant::now() < deadline,
            "the worker did not refuse the writes"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        output.health(),
        SinkHealth {
            dropped_lines: 0,
            write_errors: 2
        },
        "each refused write counts once"
    );
    drop(queue);
    drop(output);
}

/// `write_errors` is cumulative and saturating: a failure at `u64::MAX` stays there instead of
/// wrapping to zero. The step below the maximum still increments by one (and prints one line on
/// stderr for the run).
#[test]
fn write_errors_saturate_at_the_maximum() {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::sink::{DropWatch, ReportingWriter, Target};

    struct Refuses;

    impl std::io::Write for Refuses {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let counter = Arc::new(AtomicU64::new(u64::MAX.saturating_sub(1)));
    let target = Target::Stdout;
    let drops = Arc::new(DropWatch::new(1, target.clone()));
    let mut writer = ReportingWriter::new(Refuses, target, Arc::clone(&counter), drops);
    assert!(writer.write_all(b"line\n").is_err());
    assert_eq!(
        counter.load(Ordering::Relaxed),
        u64::MAX,
        "one below the cap"
    );
    assert!(writer.write_all(b"line\n").is_err());
    assert_eq!(
        counter.load(Ordering::Relaxed),
        u64::MAX,
        "a failure at the cap saturates instead of wrapping to zero"
    );
}
