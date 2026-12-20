//! Platform-specific process containment and cleanup backends.

use crate::ProcessSpec;
use process_wrap::tokio::ChildWrapper;
use std::{io, process::ExitStatus};

#[cfg(test)]
mod tests;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as backend;
#[cfg(windows)]
use windows as backend;

/// A spawned child together with its platform ownership handle.
pub(crate) struct ProcessTree {
    pub(crate) child: Box<dyn ChildWrapper>,
    pub(crate) identity: backend::TreeIdentity,
}

impl ProcessTree {
    /// Spawn a directly executed child in the platform containment primitive.
    pub(crate) fn spawn(spec: &ProcessSpec) -> io::Result<Self> {
        backend::spawn(spec)
    }

    /// Request termination; completion is established separately by `wait_tree`.
    pub(crate) fn start_kill(&mut self) -> io::Result<()> {
        backend::start_kill(&mut *self.child)
    }

    /// Observe only the immediate child, without waiting for inherited pipes.
    pub(crate) async fn wait_direct(&mut self) -> io::Result<ExitStatus> {
        backend::wait_direct(&mut *self.child).await
    }

    /// Confirm containment is empty, once the immediate child is reaped ([`Self::wait_direct`]).
    /// The wait is bounded by the shared cleanup budget owned by `run`.
    pub(crate) async fn wait_tree(&mut self) -> io::Result<()> {
        backend::wait_tree(&mut *self.child, self.identity).await
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "drop has no caller to report to; `run` reports its kill failure as the \
                      outcome's cleanup error before the tree drops"
        )]
        let _ = self.start_kill();
    }
}
