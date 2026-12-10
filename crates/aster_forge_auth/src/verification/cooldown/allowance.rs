//! Allowances: how many takes a purpose admits per subject, over one to four windows of
//! `count` per `period`.

use std::time::Duration;

use super::error::{CooldownField, Result, invalid};
use crate::shared::setting::{AllowanceCount, CooldownPeriod};
use crate::verification::VerificationFieldProblem;

/// The most windows one [`Allowance`] has.
pub const MAX_ALLOWANCE_WINDOWS: usize = 4;

/// One window of an [`Allowance`]: at most `count` takes per `period`, each take holding one of
/// the window's `count` slots for `period` from the time it was taken.
///
/// A window is named by its period: windows of one purpose and subject with the same period
/// share their slots, whichever allowance names them (a one-minute window shared by "a new link"
/// and "the same link again", say). Lowering `count` leaves the higher slots unused; raising it
/// adds free slots. A changed period is another window: its slots start free, and the old
/// window's taken slots still count for a take that names the old period.
///
/// Two allowances naming one period with different counts share the lower slots: the one with
/// the smaller count looks only at its first `count` slots, so takes of the larger can use up
/// the smaller's, never the other way round. Give a shared window the same count everywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllowanceWindow {
    count: AllowanceCount,
    period: CooldownPeriod,
}

impl AllowanceWindow {
    /// At most `count` takes per `period`.
    #[must_use]
    pub const fn new(count: AllowanceCount, period: CooldownPeriod) -> Self {
        Self { count, period }
    }

    /// How many takes the window admits per period.
    #[must_use]
    pub const fn count(self) -> AllowanceCount {
        self.count
    }

    /// How long a take holds its slot.
    #[must_use]
    pub const fn period(self) -> CooldownPeriod {
        self.period
    }
}

/// How often something may be sent per purpose and subject: one to
/// [`MAX_ALLOWANCE_WINDOWS`] windows of distinct periods, all of which must have a free slot for a
/// take ([`super::CooldownStore::try_take_in`]). Build it once from configuration, so a bad
/// allowance refuses the start-up rather than a request.
///
/// A plain cooldown, one send per period, is [`Self::one_per`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allowance {
    /// Ascending by period: the lock order of a take.
    windows: Vec<AllowanceWindow>,
}

impl Allowance {
    /// An allowance of `windows`, in any order.
    ///
    /// # Errors
    ///
    /// [`super::CooldownStoreError::InvalidEntry`] (field [`CooldownField::Windows`]): no window
    /// ([`VerificationFieldProblem::Empty`]), more than [`MAX_ALLOWANCE_WINDOWS`]
    /// ([`VerificationFieldProblem::OutOfRange`]), or two of one period
    /// ([`VerificationFieldProblem::Duplicate`]): they would share their slots.
    pub fn new(windows: &[AllowanceWindow]) -> Result<Self> {
        if windows.is_empty() {
            return Err(invalid(
                CooldownField::Windows,
                VerificationFieldProblem::Empty,
            ));
        }
        if windows.len() > MAX_ALLOWANCE_WINDOWS {
            return Err(invalid(
                CooldownField::Windows,
                VerificationFieldProblem::OutOfRange {
                    min: 1,
                    max: MAX_ALLOWANCE_WINDOWS as u64,
                },
            ));
        }
        let mut windows = windows.to_vec();
        windows.sort_by_key(|window| window.period.as_secs());
        if windows
            .iter()
            .zip(windows.iter().skip(1))
            .any(|(shorter, next)| shorter.period == next.period)
        {
            return Err(invalid(
                CooldownField::Windows,
                VerificationFieldProblem::Duplicate,
            ));
        }
        Ok(Self { windows })
    }

    /// One take per `period`: a plain cooldown.
    #[must_use]
    pub fn one_per(period: CooldownPeriod) -> Self {
        Self {
            windows: vec![AllowanceWindow::new(AllowanceCount::new::<1>(), period)],
        }
    }

    /// The windows, ascending by period.
    #[must_use]
    pub fn windows(&self) -> &[AllowanceWindow] {
        &self.windows
    }
}

/// The answer to [`super::CooldownStore::try_take_in`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum AllowanceDecision {
    /// Every window of every subject had a free slot, and each now holds one more take, from the
    /// store's clock reading. Send what it guards.
    Taken,
    /// A window of a subject had no free slot: nothing was taken and no slot moved. Send nothing.
    /// `retry_after` is the longest wait among the used-up windows, rounded up to whole seconds,
    /// each from 1 to its window's period (a clock that stepped back waits no longer than the
    /// period). Whether the requester learns it is the product's choice: an anonymous request
    /// answers the same as when it sent.
    UsedUp {
        /// How long until a take can succeed.
        retry_after: Duration,
    },
}

impl AllowanceDecision {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Taken => "taken",
            Self::UsedUp { .. } => "used_up",
        }
    }
}
