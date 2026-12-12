//! The counts a consumer's runner keeps of what its executions did.

/// Aggregate counters returned by a background task dispatch pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStats {
    /// Number of acknowledged user cancellations.
    pub canceled: usize,
    /// Number of tasks claimed for execution.
    pub claimed: usize,
    /// Number of tasks completed successfully.
    pub succeeded: usize,
    /// Number of tasks scheduled for retry.
    pub retried: usize,
    /// Number of tasks permanently failed.
    pub failed: usize,
}

impl DispatchStats {
    /// Adds another dispatch counter set into this one.
    pub fn add(&mut self, other: Self) {
        self.claimed = self.claimed.saturating_add(other.claimed);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.retried = self.retried.saturating_add(other.retried);
        self.failed = self.failed.saturating_add(other.failed);
        self.canceled = self.canceled.saturating_add(other.canceled);
    }

    /// Returns whether any dispatch activity happened.
    #[must_use]
    pub const fn has_activity(&self) -> bool {
        self.claimed > 0
            || self.succeeded > 0
            || self.retried > 0
            || self.failed > 0
            || self.canceled > 0
    }

    /// Adds a task execution outcome to the aggregate counters.
    pub fn add_outcome(&mut self, outcome: TaskDispatchOutcome) {
        self.succeeded = self.succeeded.saturating_add(outcome.succeeded);
        self.retried = self.retried.saturating_add(outcome.retried);
        self.failed = self.failed.saturating_add(outcome.failed);
        self.canceled = self.canceled.saturating_add(outcome.canceled);
    }
}

/// Counters returned by one claimed task execution.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskDispatchOutcome {
    /// Number of acknowledged user cancellations.
    pub canceled: usize,
    /// Number of tasks completed successfully.
    pub succeeded: usize,
    /// Number of tasks scheduled for retry.
    pub retried: usize,
    /// Number of tasks permanently failed.
    pub failed: usize,
}

impl TaskDispatchOutcome {
    /// Creates an acknowledged cancellation outcome.
    #[must_use]
    pub const fn canceled() -> Self {
        Self {
            succeeded: 0,
            retried: 0,
            failed: 0,
            canceled: 1,
        }
    }

    /// Creates a successful task outcome.
    #[must_use]
    pub const fn succeeded() -> Self {
        Self {
            succeeded: 1,
            retried: 0,
            canceled: 0,
            failed: 0,
        }
    }

    /// Creates a retried task outcome.
    #[must_use]
    pub const fn retried() -> Self {
        Self {
            succeeded: 0,
            retried: 1,
            canceled: 0,
            failed: 0,
        }
    }

    /// Creates a permanently failed task outcome.
    #[must_use]
    pub const fn failed() -> Self {
        Self {
            succeeded: 0,
            retried: 0,
            canceled: 0,
            failed: 1,
        }
    }
}
