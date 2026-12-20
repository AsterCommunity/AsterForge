//! Bounded child-process execution with platform-owned cleanup.
//!
//! The runner owns shell-free spawning, bounded input/output, cancellation,
//! deadlines, direct-child status, and process-tree cleanup. Its platform
//! backends live in private platform modules. Product adapters retain protocol, retries,
//! logging, and side-effect policy. A Unix child that leaves its process group
//! is outside the cleanup guarantee.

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

use std::{
    ffi::{OsStr, OsString},
    future::Future,
    io,
    path::PathBuf,
    process::ExitStatus,
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

mod platform;
use platform::ProcessTree;

#[cfg(test)]
mod tests;

/// Which captured pipe produced a byte chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStream {
    /// Child standard output.
    Stdout,
    /// Child standard error.
    Stderr,
}

/// One directly executed child process and its resource limits.
#[derive(Clone)]
pub struct ProcessSpec {
    /// Absolute executable path.
    pub program: PathBuf,
    /// Exact arguments; never interpreted by a shell.
    pub args: Vec<OsString>,
    /// Optional bytes written to standard input.
    pub stdin: Option<Vec<u8>>,
    /// Invocation deadline from process start.
    pub timeout: Duration,
    /// Maximum retained stdout bytes. Excess output is drained but not stored.
    pub stdout_limit: usize,
    /// Maximum retained stderr bytes. Excess output is drained but not stored.
    pub stderr_limit: usize,
    /// Remove inherited variables before applying `environment`.
    pub clear_environment: bool,
    /// Explicit environment additions, if any.
    pub environment: Vec<(OsString, OsString)>,
}

impl ProcessSpec {
    /// Construct a process spec with inherited environment and bounded captures.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            stdin: None,
            timeout,
            stdout_limit: 64 * 1024,
            stderr_limit: 64 * 1024,
            clear_environment: false,
            environment: Vec::new(),
        }
    }

    /// Set an exact environment value without involving a shell.
    #[must_use]
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.environment
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }
}

/// A bounded capture of one child output pipe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    /// Retained bytes up to the configured bound.
    pub bytes: Vec<u8>,
    /// True when additional bytes were drained but not retained.
    pub truncated: bool,
    /// The kind of the read error, if the pipe failed before EOF.
    pub read_error: Option<io::ErrorKind>,
}

/// Why a process did not produce an observed exit status.
///
/// `Display` is fixed text; the I/O error of [`Self::Spawn`] and [`Self::Wait`] is the
/// `source()`.
#[derive(Debug, thiserror::Error)]
pub enum ProcessFailure {
    /// The process could not be started.
    #[error("the process could not be started")]
    Spawn(#[source] io::Error),
    /// Cancellation arrived before startup.
    #[error("the process was cancelled before it started")]
    CancelledBeforeStart,
    /// Cancellation arrived after startup; termination was requested for the owned process tree.
    #[error("the process was cancelled")]
    Cancelled,
    /// The process exceeded its time budget; termination was requested for the owned process tree.
    #[error("the process timed out")]
    TimedOut,
    /// Waiting for the immediate process failed.
    #[error("waiting for the process failed")]
    Wait(#[source] io::Error),
}

/// Result after the immediate child exits and owned process-tree cleanup completes or its budget
/// runs out.
#[derive(Debug)]
pub struct ProcessOutcome {
    /// Observed process exit status, or the reason no status was observed.
    pub status: Result<ExitStatus, ProcessFailure>,
    /// Whether process creation succeeded.
    pub started: bool,
    /// Captured standard output.
    pub stdout: CapturedOutput,
    /// Captured standard error.
    pub stderr: CapturedOutput,
    /// Failure to write/close the input pipe; input bytes are never included.
    pub stdin_error: Option<io::ErrorKind>,
    /// Error while waiting for the immediate child and the owned process group/job to finish
    /// cleanup, including when the shared cleanup budget runs out (`TimedOut`).
    pub cleanup_error: Option<io::Error>,
}

/// Upper bound for the whole post-wait cleanup. Reaping the immediate child and waiting for the
/// owned tree share this budget, so a child that cannot be reaped after SIGKILL (for example one
/// stuck in uninterruptible IO) still lets `run` return after the caller already cancelled.
const CLEANUP_BUDGET: Duration = Duration::from_secs(2);

/// Run a child with owned process-tree cleanup, bounded output and cancellation.
///
/// `on_chunk` receives retained bytes only, within the configured output
/// limits. Callers must not persist or display sensitive streams. It runs on the
/// Tokio task and must return promptly.
pub async fn run(
    spec: ProcessSpec,
    cancellation: &CancellationToken,
    on_chunk: impl Fn(ProcessStream, &[u8]) + Send + Sync,
) -> ProcessOutcome {
    if cancellation.is_cancelled() || spec.timeout.is_zero() {
        return ProcessOutcome {
            status: Err(if cancellation.is_cancelled() {
                ProcessFailure::CancelledBeforeStart
            } else {
                ProcessFailure::TimedOut
            }),
            started: false,
            stdout: CapturedOutput::default(),
            stderr: CapturedOutput::default(),
            stdin_error: None,
            cleanup_error: None,
        };
    }

    let mut child = match ProcessTree::spawn(&spec) {
        Ok(child) => child,
        Err(error) => {
            return ProcessOutcome {
                status: Err(ProcessFailure::Spawn(error)),
                started: false,
                stdout: CapturedOutput::default(),
                stderr: CapturedOutput::default(),
                stdin_error: None,
                cleanup_error: None,
            };
        }
    };
    let stdout = child.child.stdout().take();
    let stderr = child.child.stderr().take();
    let stdin = child.child.stdin().take();
    let mut out = CapturedOutput::default();
    let mut err = CapturedOutput::default();
    let write_input = spec.stdin;
    let mut stdin_error = None;
    let completion = tokio::time::timeout(spec.timeout, async {
        let (status, (), (), ()) = tokio::join!(
            async {
                let status = child.wait_direct().await;
                // Kill the descendants still holding the pipes, so the captures finish.
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "an early kill; the kill after the join reports its own failure as \
                              the outcome's cleanup error"
                )]
                let _ = child.start_kill();
                status
            },
            async {
                let result = write_stdin(stdin, write_input).await;
                stdin_error = result.as_ref().err().map(io::Error::kind);
            },
            capture(
                stdout,
                &mut out,
                spec.stdout_limit,
                ProcessStream::Stdout,
                &on_chunk,
            ),
            capture(
                stderr,
                &mut err,
                spec.stderr_limit,
                ProcessStream::Stderr,
                &on_chunk,
            )
        );
        status
    });
    let observed = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(ProcessFailure::Cancelled),
        status = completion => match status {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(error)) => Err(ProcessFailure::Wait(error)),
            Err(_) => Err(ProcessFailure::TimedOut),
        },
    };

    let direct_child = if matches!(observed, Ok(_) | Err(ProcessFailure::Wait(_))) {
        DirectChild::Reaped
    } else {
        DirectChild::Unreaped
    };
    let kill_error = child.start_kill().err();
    let cleanup_error = cleanup(&mut child, direct_child).await.err().or(kill_error);
    ProcessOutcome {
        status: observed,
        started: true,
        stdout: out,
        stderr: err,
        stdin_error,
        cleanup_error,
    }
}

/// Whether the wait phase already reaped the immediate child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectChild {
    /// The wait phase observed the immediate child's exit status (or its wait failed).
    Reaped,
    /// Cancellation or a deadline won the wait race; the immediate child is still unreaped.
    Unreaped,
}

/// Reap the immediate child when the cancel or deadline won the wait race, then wait for the
/// owned tree, all within one shared [`CLEANUP_BUDGET`].
async fn cleanup(child: &mut ProcessTree, direct_child: DirectChild) -> io::Result<()> {
    let steps = async {
        // A cancelled or timed-out wait left the immediate child unreaped: reap it first.
        if direct_child == DirectChild::Unreaped {
            child.wait_direct().await?;
        }
        child.wait_tree().await
    };
    bounded_cleanup(steps).await
}

/// Run the cleanup steps under the shared budget. A wait still pending at the budget's end is
/// abandoned with `TimedOut` instead of blocking `run`.
async fn bounded_cleanup(steps: impl Future<Output = io::Result<()>>) -> io::Result<()> {
    // `Elapsed` carries no information: the error kind below already says the budget was
    // exceeded.
    match tokio::time::timeout(CLEANUP_BUDGET, steps).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "process cleanup did not complete within its budget",
        )),
    }
}

async fn write_stdin(
    stdin: Option<impl tokio::io::AsyncWrite + Unpin>,
    input: Option<Vec<u8>>,
) -> io::Result<()> {
    let (Some(mut stdin), Some(input)) = (stdin, input) else {
        return Ok(());
    };
    stdin.write_all(&input).await?;
    stdin.shutdown().await
}

async fn capture(
    stream: Option<impl AsyncRead + Unpin>,
    saved: &mut CapturedOutput,
    limit: usize,
    kind: ProcessStream,
    on_chunk: &(impl Fn(ProcessStream, &[u8]) + Send + Sync),
) {
    let Some(mut stream) = stream else {
        return;
    };
    let mut buffer = [0_u8; 4096];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(size) => {
                // A reader that reports more bytes than the buffer holds broke `AsyncRead`.
                let Some(read) = buffer.get(..size) else {
                    saved.read_error = Some(io::ErrorKind::InvalidData);
                    break;
                };
                // Up to the bytes left under the limit, or the whole read when it fits.
                let remaining = limit.saturating_sub(saved.bytes.len());
                let kept = read.get(..remaining).unwrap_or(read);
                if !kept.is_empty() {
                    on_chunk(kind, kept);
                }
                saved.bytes.extend_from_slice(kept);
                saved.truncated |= kept.len() < read.len();
            }
            Err(error) => {
                saved.read_error = Some(error.kind());
                break;
            }
        }
    }
}

impl std::fmt::Debug for ProcessSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessSpec")
            .field("program", &self.program)
            .field("stdin", &"<redacted>")
            .field("environment", &"<redacted>")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}
