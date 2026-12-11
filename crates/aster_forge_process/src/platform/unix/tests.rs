//! Boundaries of the Unix process-group helpers.
//!
//! The PID conversion and the `start_kill` error mapping are pure and also run under Miri. The
//! group probe and reaping call the kernel, so those tests spawn real children and stay native.
#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use super::*;
use crate::tests::ready;

#[test]
fn group_pid_accepts_the_whole_positive_pid_range() {
    for raw in [1, 2, 4_194_304, i32::MAX.unsigned_abs()] {
        let pid = group_pid(raw).expect("a positive PID that fits a pid_t is a group");
        assert_eq!(pid.as_raw_nonzero().get().unsigned_abs(), raw);
    }
}

#[test]
fn group_pid_rejects_zero_and_values_outside_pid_t() {
    // 0 would address the caller's own process group, and anything above i32::MAX would turn
    // negative and address an unrelated group, so both must be refused before any syscall.
    for raw in [0, i32::MAX.unsigned_abs() + 1, u32::MAX] {
        let error = group_pid(raw).expect_err("not a valid group leader PID");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

/// A wrapper whose `start_kill` fails with a chosen OS error.
#[derive(Debug)]
struct KillFails(i32);

impl ChildWrapper for KillFails {
    fn inner(&self) -> &dyn ChildWrapper {
        self
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        self
    }

    fn start_kill(&mut self) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(self.0))
    }
}

#[test]
fn start_kill_treats_an_already_gone_child_as_killed() {
    // `libc::ESRCH` cross-checks the rustix constant the backend compares against.
    assert!(start_kill(&mut KillFails(libc::ESRCH)).is_ok());
}

#[test]
fn start_kill_passes_every_other_error_through() {
    for errno in [libc::EPERM, libc::EINVAL, libc::ECHILD] {
        let error = start_kill(&mut KillFails(errno)).expect_err("only ESRCH means already gone");
        assert_eq!(error.raw_os_error(), Some(errno));
    }
}

#[test]
fn the_native_child_wait_still_needs_a_native_child() {
    // The remaining unsafe call: a wrapper chain without a Tokio child is an error, not UB.
    let error = ready(wait_direct(&mut KillFails(libc::ESRCH))).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
}

#[cfg(not(miri))]
mod native {
    use super::*;
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    use std::{
        os::unix::process::CommandExt as _,
        process::{Child, Command},
        sync::mpsc,
        thread,
    };

    /// Spawns `script` as the leader of a new process group (PGID = PID).
    fn spawn_group(script: &str) -> (Child, Pid) {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn /bin/sh");
        let group = group_pid(child.id()).expect("child PID is a group");
        (child, group)
    }

    /// Runs `operation` on a thread and fails the test if it blocks for `limit`.
    fn within<T: Send + 'static>(
        limit: Duration,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(operation());
        });
        receiver
            .recv_timeout(limit)
            .expect("the cleanup probe must not block")
    }

    #[test]
    fn a_reaped_group_is_gone_and_reaping_it_is_a_no_op() {
        let (mut child, group) = spawn_group("exit 0");
        child.wait().expect("reap the leader through std");
        // Nothing of ours is left in the group: waitpid reports ECHILD, which is not an error.
        reap_group_children(group).expect("ECHILD means nothing left to reap");
        assert_eq!(test_kill_process_group(group), Err(Errno::SRCH));
    }

    #[test]
    fn reaping_collects_an_exited_leader_so_the_group_disappears() {
        let (mut child, group) = spawn_group("exit 7");
        // An exited but unreaped leader is a zombie that still counts as a group member, so the
        // probe only reports the group gone once reaping actually collected it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            reap_group_children(group).expect("reap the group");
            match test_kill_process_group(group) {
                Err(Errno::SRCH) => break,
                Ok(()) => assert!(
                    std::time::Instant::now() < deadline,
                    "group never disappeared"
                ),
                Err(error) => panic!("unexpected probe error: {error}"),
            }
            thread::sleep(Duration::from_millis(10));
        }
        // The group helper reaped the leader, so std has nothing left to wait for.
        let error = child
            .wait()
            .expect_err("already reaped by the group helper");
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    /// Blocks until `pid` has exited, leaving it unreaped (`waitid(P_PID, WEXITED | WNOWAIT)`).
    fn wait_exited_unreaped(pid: Pid) {
        waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )
        .expect("observe the exit without reaping");
    }

    #[test]
    fn one_reap_collects_every_exited_child_in_the_group() {
        // Two of this process's own children share one group: an adopted descendant after a
        // subreaper takes it is in the same position. One call must collect both, not just one.
        let (mut leader, group) = spawn_group("exit 0");
        let mut member = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .process_group(group.as_raw_nonzero().get())
            .spawn()
            .expect("spawn a second member of the group");
        let member_pid = group_pid(member.id()).expect("member PID");
        wait_exited_unreaped(group);
        wait_exited_unreaped(member_pid);
        reap_group_children(group).expect("reap the group");
        assert_eq!(test_kill_process_group(group), Err(Errno::SRCH));
        for child in [&mut leader, &mut member] {
            let error = child
                .wait()
                .expect_err("already reaped by the group helper");
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        }
    }

    #[test]
    fn reaping_a_live_group_returns_without_blocking() {
        let (mut child, group) = spawn_group("exec sleep 30");
        // WNOHANG: a live member leaves nothing to collect, and the probe must return at once.
        within(Duration::from_secs(5), move || reap_group_children(group)).expect("live group");
        assert_eq!(test_kill_process_group(group), Ok(()));
        child.kill().expect("stop the sleeper");
        child.wait().expect("reap the sleeper");
        assert_eq!(test_kill_process_group(group), Err(Errno::SRCH));
    }
}
