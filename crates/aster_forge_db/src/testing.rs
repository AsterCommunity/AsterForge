//! Test support (feature `test-support`): deterministic interleavings through pause points
//! ([`interleave`]), the lock-wait probe ([`lock_wait`]) and the statement counter
//! ([`statement_log`]).
//!
//! Nothing here belongs in a production build; a product enables `test-support` only in its
//! `[dev-dependencies]`. The production pieces these tools observe stay where they are: the
//! [`pause_point!`](crate::pause_point) macro, row locking in [`lock`](crate::lock), commit-failure
//! injection in `transaction::test_support` and `clock::LockAwareClock`.

pub mod interleave;
pub mod lock_wait;
pub mod statement_log;
