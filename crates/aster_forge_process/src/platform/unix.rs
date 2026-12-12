//! Unix process-group backend.
#![expect(
    unsafe_code,
    reason = "Calls process-wrap's unsafe `try_inner_child_mut` to wait on the direct child; process-wrap offers no safe accessor."
)]

use crate::ProcessSpec;
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop, ProcessGroup};
use rustix::{
    io::Errno,
    process::{Pid, WaitOptions, test_kill_process_group, waitpgid},
};
use std::{
    io,
    process::{ExitStatus, Stdio},
    time::Duration,
};

/// Unix process-group identity, equal to the direct child's PID.
pub(crate) type TreeIdentity = u32;

pub(crate) fn spawn(spec: &ProcessSpec) -> io::Result<super::ProcessTree> {
    let mut wrapped = CommandWrap::with_new(&spec.program, |command| {
        command
            .args(&spec.args)
            .stdin(if spec.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if spec.clear_environment {
            command.env_clear();
        }
        command.envs(spec.environment.iter().map(|(key, value)| (key, value)));
    });
    wrapped.wrap(KillOnDrop).wrap(ProcessGroup::leader());
    let child = wrapped.spawn()?;
    let identity = child
        .id()
        .ok_or_else(|| io::Error::other("spawned child has no PID"))?;
    Ok(super::ProcessTree { child, identity })
}

pub(crate) fn start_kill(child: &mut dyn ChildWrapper) -> io::Result<()> {
    match child.start_kill() {
        Err(error) if error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => Ok(()),
        result => result,
    }
}

pub(crate) async fn wait_direct(child: &mut dyn ChildWrapper) -> io::Result<ExitStatus> {
    // SAFETY: only the native child status is observed; the process-group
    // wrapper remains owned and is used for cleanup after this wait.
    unsafe { child.try_inner_child_mut() }
        .ok_or_else(|| io::Error::other("process wrapper has no native child"))?
        .wait()
        .await
}

/// Wait until the process group is empty; the direct child is reaped already, so only the group
/// is consulted.
pub(crate) async fn wait_tree(
    _child: &mut dyn ChildWrapper,
    process_id: TreeIdentity,
) -> io::Result<()> {
    const CLEANUP_BUDGET: Duration = Duration::from_secs(2);
    // Do not delegate to process-wrap's blocking group wait here. In a host
    // that is not a child subreaper, an adopted descendant can become a zombie
    // owned by PID 1 and remain visible to `kill(-pgid, 0)` indefinitely.
    let started = tokio::time::Instant::now();
    let group = group_pid(process_id)?;
    loop {
        reap_group_children(group)?;
        // `kill(-pgid, 0)`: signal 0 only probes process-group membership.
        match test_kill_process_group(group) {
            Ok(()) => {}
            Err(Errno::SRCH) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        if started.elapsed() >= CLEANUP_BUDGET {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Unix process-group cleanup did not complete",
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The process group led by the direct child, whose PGID equals its PID.
fn group_pid(process_id: TreeIdentity) -> io::Result<Pid> {
    i32::try_from(process_id)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "PID outside the Unix range"))
}

/// Reaps every exited child in the group without blocking (`waitpid(-pgid, WNOHANG)`).
fn reap_group_children(group: Pid) -> io::Result<()> {
    loop {
        match waitpgid(group, WaitOptions::NOHANG) {
            Ok(Some(_)) => {}
            Ok(None) | Err(Errno::CHILD) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
