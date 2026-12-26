//! The server-rendered challenge's lifecycle: its [`State`], the [`Event`]s that change it, and
//! the only transition function, [`next`].
//!
//! The executor reads the cached record and the clock, takes one attempt from the challenge's
//! budget, compares the answer and asks [`next`], then applies what it decided: the record is
//! deleted only when the transition lands in [`State::Absent`], which happens on a correct
//! answer (the atomic `take`) or when the deadline has passed. A spent budget never deletes the
//! record: a racing request that did get a slot may still consume it, and every later attempt
//! reads the spent bucket and answers expired; the record expires by its TTL. A record in the
//! cache is [`State::Open`] until its `expires_at` passes (`State::Elapsed`); a missing record
//! is `Absent`. The attempt is taken before the answer is compared, for both a correct and a
//! wrong answer: the budget caps every guess, not only the wrong ones, and a correct answer on
//! the last available slot (`Last`) is accepted before the record is consumed.

#[cfg(test)]
pub(crate) mod tests;

/// A challenge record as the lifecycle sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// No record: never issued, already consumed, or a racing answer took it.
    Absent,
    /// A live record whose `expires_at` is still ahead.
    Open,
    /// A record whose `expires_at` has passed: deleted on sight.
    Elapsed,
}

/// What the challenge's attempt budget granted for this attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptBudget {
    /// More answers may follow: the attempt counted and the record stays.
    More,
    /// The attempt took the budget's last slot: it is judged normally, and later attempts find
    /// the bucket exhausted. The record itself stays until consumed or expired.
    Last,
    /// No slot was granted (exhausted, refused, or the cache gave no decision): the answer is
    /// expired whatever it is, and the record is left for a racing request that did get a slot.
    Spent,
}

/// What happens to a challenge record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The submitted answer matched the record's hash: what the attempt budget granted.
    Correct(AttemptBudget),
    /// The submitted answer did not match: what the attempt budget granted.
    Wrong(AttemptBudget),
}

/// What the product answers for this attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The answer was right: this attempt accepted, and the record is consumed.
    Accepted,
    /// The answer was wrong and the challenge is still usable (or just died with it).
    Invalid,
    /// No live challenge: missing, consumed, expired, or its budget is gone.
    Expired,
}

impl Outcome {
    /// The outcome as a static `snake_case` name, for DEBUG events.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Invalid => "invalid",
            Self::Expired => "expired",
        }
    }
}

/// A decided transition: the record's next state and the product's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    /// The record's state after the event; [`State::Absent`] means the record is (or stays)
    /// deleted, [`State::Open`] means it stays.
    pub state: State,
    /// The answer to the submitted attempt.
    pub outcome: Outcome,
}

/// What `event` does to a challenge in `state`. Pure: no clock, no cache. Every pair of
/// `State` × `Event` is decided here; there is no second copy of the table.
#[must_use]
pub const fn next(state: State, event: Event) -> Transition {
    match (state, event) {
        (State::Open, Event::Correct(AttemptBudget::More | AttemptBudget::Last)) => Transition {
            state: State::Absent,
            outcome: Outcome::Accepted,
        },
        (State::Open, Event::Wrong(AttemptBudget::More | AttemptBudget::Last)) => Transition {
            state: State::Open,
            outcome: Outcome::Invalid,
        },
        (
            State::Open,
            Event::Correct(AttemptBudget::Spent) | Event::Wrong(AttemptBudget::Spent),
        ) => Transition {
            state: State::Open,
            outcome: Outcome::Expired,
        },
        (State::Absent | State::Elapsed, Event::Correct(_) | Event::Wrong(_)) => Transition {
            state: State::Absent,
            outcome: Outcome::Expired,
        },
    }
}
