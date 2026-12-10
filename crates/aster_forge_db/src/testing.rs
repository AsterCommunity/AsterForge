//! Test support (feature `test-support`), every tool in one place (#611): deterministic
//! interleavings through pause points ([`interleave`]), the lock-wait probe ([`lock_wait`]), the
//! statement counter ([`statement_log`]), the lock-aware test clock ([`clock::LockAwareClock`]) and
//! commit-failure injection ([`commit_failure::fail_commit`]).
//!
//! Nothing here belongs in a production build; a product enables `test-support` only in its
//! `[dev-dependencies]`. The production pieces these tools observe stay where they are: the
//! [`pause_point!`](crate::pause_point) macro and row locking in [`lock`](crate::lock).

pub mod clock;
pub mod commit_failure;
pub mod interleave;
pub mod lock_wait;
pub mod statement_log;
