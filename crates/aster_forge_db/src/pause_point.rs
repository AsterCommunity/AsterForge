//! The [`pause_point!`](crate::pause_point) macro.
//!
//! Both definitions live here, outside the feature-gated `interleave` module,
//! because production code must compile against the macro in every build. The
//! `test-support` feature (or the crate's own `cfg(test)`) selects the live one;
//! otherwise the macro expands to `()` and the point leaves no code, no
//! symbol and no dependency in the build.

/// Declares a named pause point for deterministic interleaving tests.
///
/// Place it in async production code at the step a race test needs to stop,
/// typically between a read and the write that depends on it:
///
/// ```ignore
/// let group = policy_repo::find_group(db, user_id).await?;
/// aster_forge_db::pause_point!("policy_snapshot.after_read");
/// snapshot.set(user_id, group);
/// ```
///
/// Without the `test-support` feature it expands to `()`: release builds
/// contain nothing for it. With the feature, the point pauses only a task that
/// an `interleave::Scenario` spawned and only while that scenario has the
/// point armed; anywhere else it returns immediately. Use it only inside
/// async functions or blocks, because the live expansion awaits. The name must
/// be a string literal.
#[cfg(any(test, feature = "test-support"))]
#[macro_export]
macro_rules! pause_point {
    ($point:literal $(,)?) => {
        $crate::interleave::pause($point).await
    };
}

/// Declares a named pause point for deterministic interleaving tests.
///
/// Place it in async production code at the step a race test needs to stop,
/// typically between a read and the write that depends on it:
///
/// ```ignore
/// let group = policy_repo::find_group(db, user_id).await?;
/// aster_forge_db::pause_point!("policy_snapshot.after_read");
/// snapshot.set(user_id, group);
/// ```
///
/// Without the `test-support` feature it expands to `()`: release builds
/// contain nothing for it. With the feature, the point pauses only a task that
/// an `interleave::Scenario` spawned and only while that scenario has the
/// point armed; anywhere else it returns immediately. Use it only inside
/// async functions or blocks, because the live expansion awaits. The name must
/// be a string literal.
#[cfg(not(any(test, feature = "test-support")))]
#[macro_export]
macro_rules! pause_point {
    ($point:literal $(,)?) => {
        ()
    };
}
