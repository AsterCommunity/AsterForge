//! Checked numeric conversion helpers.
//!
//! Service code often crosses database, filesystem, and API boundaries that use different integer
//! widths and signedness. These helpers make overflow and sign-loss checks explicit and report
//! [`UtilsError::InvalidNumber`] with the caller's field label and a [`NumberProblem`].

use std::num::{NonZeroU32, NonZeroU64};

use crate::{Result, UtilsError};

/// Converts `0` to [`NonZeroU32::MIN`] and preserves non-zero values.
///
/// This helper is for APIs that require a non-zero numeric parameter but where product policy has
/// already decided that an input of zero means "use the smallest legal value".
#[must_use]
pub fn non_zero_u32(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap_or(NonZeroU32::MIN)
}

/// Converts `0` to [`NonZeroU64::MIN`] and preserves non-zero values.
///
/// This is the `u64` companion to [`non_zero_u32`].
#[must_use]
pub fn non_zero_u64(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

/// Why a number was refused. The number itself is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NumberProblem {
    /// The value is negative where only non-negative values fit.
    #[error("must not be negative")]
    Negative,
    /// The value is not finite (NaN or an infinity).
    #[error("must be finite")]
    NotFinite,
    /// The value does not fit in the target type.
    #[error("exceeds the {target} range")]
    OutOfRange {
        /// The target type, such as `i32` or `usize`.
        target: &'static str,
    },
    /// The value is outside [`std::time::Duration`]'s range.
    #[error("exceeds the duration range")]
    DurationOverflow,
    /// The total size of a chunked transfer is negative.
    #[error("total size must not be negative")]
    TotalSizeNegative,
    /// The chunk size of a chunked transfer is zero or negative.
    #[error("chunk size must be positive")]
    ChunkSizeNotPositive,
    /// The total size of a chunked transfer is too large to round up to whole chunks.
    #[error("total size is too large")]
    TotalSizeTooLarge,
    /// A chunked transfer needs more chunks than an `i32` counts.
    #[error("requires more chunks than an i32 counts")]
    TooManyChunks,
}

const fn invalid(field: &'static str, problem: NumberProblem) -> UtilsError {
    UtilsError::InvalidNumber { field, problem }
}

const fn out_of_range(field: &'static str, target: &'static str) -> UtilsError {
    invalid(field, NumberProblem::OutOfRange { target })
}

/// The error for a signed value that does not fit in an unsigned `target`.
const fn negative_or_out_of_range(
    field: &'static str,
    negative: bool,
    target: &'static str,
) -> UtilsError {
    if negative {
        invalid(field, NumberProblem::Negative)
    } else {
        out_of_range(field, target)
    }
}

/// Converts a signed byte count to `usize`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `bytes` is negative or does not fit in `usize` on
/// the current platform.
pub fn bytes_to_usize(bytes: i64, field: &'static str) -> Result<usize> {
    i64_to_usize(bytes, field)
}

/// Converts `i32` to `usize`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` is negative or does not fit in `usize` on
/// the current platform.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn i32_to_usize(value: i32, field: &'static str) -> Result<usize> {
    usize::try_from(value).map_err(|_| negative_or_out_of_range(field, value < 0, "usize"))
}

/// Converts `i64` to `i32`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` is outside the `i32` range.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn i64_to_i32(value: i64, field: &'static str) -> Result<i32> {
    i32::try_from(value).map_err(|_| out_of_range(field, "i32"))
}

/// Converts `i64` to `usize`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` is negative or does not fit in `usize` on
/// the current platform.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn i64_to_usize(value: i64, field: &'static str) -> Result<usize> {
    usize::try_from(value).map_err(|_| negative_or_out_of_range(field, value < 0, "usize"))
}

/// Converts `i64` to `u64`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` is negative.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn i64_to_u64(value: i64, field: &'static str) -> Result<u64> {
    u64::try_from(value).map_err(|_| invalid(field, NumberProblem::Negative))
}

/// Converts `u128` to `u64`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` exceeds [`u64::MAX`].
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn u128_to_u64(value: u128, field: &'static str) -> Result<u64> {
    u64::try_from(value).map_err(|_| out_of_range(field, "u64"))
}

/// Converts `u128` to `u64`, saturating values above `u64::MAX`.
#[must_use]
pub fn u128_to_u64_saturating(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// Whole milliseconds in `duration`, truncated, saturating at `u64::MAX`: the value of every
/// `*_ms` log field (`aster_forge_logging::fields`) and every other `u64` millisecond count.
#[must_use]
pub fn duration_to_u64_millis_saturating(duration: std::time::Duration) -> u64 {
    u128_to_u64_saturating(duration.as_millis())
}

/// Converts seconds represented as `f64` to rounded milliseconds.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `seconds` is non-finite, negative, outside
/// [`std::time::Duration`]'s range, cannot be rounded safely, or the rounded millisecond count
/// exceeds [`u64::MAX`].
pub fn f64_seconds_to_u64_millis(seconds: f64, field: &'static str) -> Result<u64> {
    if !seconds.is_finite() {
        return Err(invalid(field, NumberProblem::NotFinite));
    }
    if seconds < 0.0 {
        return Err(invalid(field, NumberProblem::Negative));
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "NaN and negative values are refused above, so `TryFromFloatSecsError` can only \
                  be the overflow `DurationOverflow` names"
    )]
    let duration = std::time::Duration::try_from_secs_f64(seconds)
        .map_err(|_| invalid(field, NumberProblem::DurationOverflow))?;
    let rounded_duration = duration
        .checked_add(std::time::Duration::from_micros(500))
        .ok_or(invalid(field, NumberProblem::DurationOverflow))?;

    u128_to_u64(rounded_duration.as_millis(), field)
}

/// Converts `u32` to `usize`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` does not fit in `usize` on the current
/// platform.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn u32_to_usize(value: u32, field: &'static str) -> Result<usize> {
    usize::try_from(value).map_err(|_| out_of_range(field, "usize"))
}

/// Converts `u32` to `i64`.
///
/// This conversion is infallible because every `u32` value fits into `i64`.
#[must_use]
pub fn u32_to_i64(value: u32) -> i64 {
    i64::from(value)
}

/// Converts `u32` to `i32`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` exceeds [`i32::MAX`].
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn u32_to_i32(value: u32, field: &'static str) -> Result<i32> {
    i32::try_from(value).map_err(|_| out_of_range(field, "i32"))
}

/// Converts `u64` to `i64`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` exceeds [`i64::MAX`].
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn u64_to_i64(value: u64, field: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| out_of_range(field, "i64"))
}

/// Converts `u64` to `usize`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` does not fit in `usize` on the current
/// platform.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn u64_to_usize(value: u64, field: &'static str) -> Result<usize> {
    usize::try_from(value).map_err(|_| out_of_range(field, "usize"))
}

/// Converts `usize` to `i32`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` exceeds [`i32::MAX`].
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn usize_to_i32(value: usize, field: &'static str) -> Result<i32> {
    i32::try_from(value).map_err(|_| out_of_range(field, "i32"))
}

/// Converts `usize` values such as `Vec::len()` or byte-slice lengths to `i64`.
///
/// This is infallible only on 32-bit platforms, but the fallible signature keeps call sites
/// consistent with the other checked conversions.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` exceeds [`i64::MAX`].
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn usize_to_i64(value: usize, field: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| out_of_range(field, "i64"))
}

/// Converts `usize` to `u32`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` exceeds [`u32::MAX`].
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn usize_to_u32(value: usize, field: &'static str) -> Result<u32> {
    u32::try_from(value).map_err(|_| out_of_range(field, "u32"))
}

/// Converts `usize` to `u64`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `value` does not fit in `u64` on the current
/// platform.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure the `NumberProblem` names"
)]
pub fn usize_to_u64(value: usize, field: &'static str) -> Result<u64> {
    u64::try_from(value).map_err(|_| out_of_range(field, "u64"))
}

/// Calculates the number of chunks needed to cover `total_size`.
///
/// `field` labels the transfer in the error, such as `chunked upload`.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidNumber`] when `total_size` is negative, `chunk_size` is not
/// positive, the rounding addition overflows, or the resulting chunk count does not fit in `i32`.
#[expect(
    clippy::map_err_ignore,
    reason = "`TryFromIntError` carries nothing beyond the failure `TooManyChunks` names"
)]
pub fn calc_total_chunks(total_size: i64, chunk_size: i64, field: &'static str) -> Result<i32> {
    if total_size < 0 {
        return Err(invalid(field, NumberProblem::TotalSizeNegative));
    }
    if chunk_size <= 0 {
        return Err(invalid(field, NumberProblem::ChunkSizeNotPositive));
    }

    // `chunk_size` is at least 1, so the subtraction never saturates.
    let adjusted = total_size
        .checked_add(chunk_size.saturating_sub(1))
        .ok_or(invalid(field, NumberProblem::TotalSizeTooLarge))?;
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "`chunk_size` is positive (checked above), so the division neither panics nor \
                  overflows"
    )]
    let chunks = adjusted / chunk_size;

    i32::try_from(chunks).map_err(|_| invalid(field, NumberProblem::TooManyChunks))
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::wildcard_enum_match_arm,
        reason = "test code: a panic fails the test"
    )]

    use super::*;

    #[test]
    fn bytes_to_usize_accepts_positive_values() {
        assert_eq!(bytes_to_usize(5_242_880, "chunk_size").unwrap(), 5_242_880);
    }

    #[test]
    fn non_zero_helpers_preserve_positive_values() {
        assert_eq!(non_zero_u32(7).get(), 7);
        assert_eq!(non_zero_u64(9).get(), 9);
    }

    #[test]
    fn non_zero_helpers_fallback_to_min_for_zero() {
        assert_eq!(non_zero_u32(0), NonZeroU32::MIN);
        assert_eq!(non_zero_u64(0), NonZeroU64::MIN);
    }

    #[test]
    fn bytes_to_usize_rejects_negative_values() {
        let err = bytes_to_usize(-1, "chunk_size").unwrap_err();
        assert_eq!(
            err,
            UtilsError::InvalidNumber {
                field: "chunk_size",
                problem: NumberProblem::Negative
            }
        );
        assert_eq!(err.to_string(), "invalid chunk_size: must not be negative");
    }

    #[test]
    fn i32_to_usize_rejects_negative_values() {
        let err = i32_to_usize(-1, "total_chunks").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn i64_to_i32_accepts_bounds_and_rejects_overflow() {
        assert_eq!(i64_to_i32(i64::from(i32::MIN), "value").unwrap(), i32::MIN);
        assert_eq!(i64_to_i32(i64::from(i32::MAX), "value").unwrap(), i32::MAX);

        let positive = i64_to_i32(i64::from(i32::MAX) + 1, "value").unwrap_err();
        assert_eq!(positive.to_string(), "invalid value: exceeds the i32 range");

        let negative = i64_to_i32(i64::from(i32::MIN) - 1, "value").unwrap_err();
        assert!(matches!(negative, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn i64_to_usize_accepts_zero_and_rejects_negative_values() {
        assert_eq!(i64_to_usize(0, "offset").unwrap(), 0);
        assert_eq!(i64_to_usize(42, "offset").unwrap(), 42);

        let err = i64_to_usize(-1, "offset").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn i64_to_u64_accepts_positive_values() {
        assert_eq!(i64_to_u64(42, "content_length").unwrap(), 42);
    }

    #[test]
    fn i64_to_u64_rejects_negative_values() {
        let err = i64_to_u64(-1, "content_length").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn u128_to_u64_accepts_bounds_and_rejects_overflow() {
        assert_eq!(u128_to_u64(0, "size").unwrap(), 0);
        assert_eq!(u128_to_u64(u128::from(u64::MAX), "size").unwrap(), u64::MAX);

        let err = u128_to_u64(u128::from(u64::MAX) + 1, "size").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn u128_to_u64_saturating_clamps_overflow() {
        assert_eq!(u128_to_u64_saturating(0), 0);
        assert_eq!(u128_to_u64_saturating(u128::from(u64::MAX)), u64::MAX);
        assert_eq!(u128_to_u64_saturating(u128::from(u64::MAX) + 1), u64::MAX);
    }

    #[test]
    fn duration_to_u64_millis_saturating_truncates_and_saturates() {
        use std::time::Duration;

        assert_eq!(duration_to_u64_millis_saturating(Duration::ZERO), 0);
        assert_eq!(
            duration_to_u64_millis_saturating(Duration::from_nanos(1)),
            0
        );
        assert_eq!(
            duration_to_u64_millis_saturating(Duration::from_nanos(999_999)),
            0
        );
        assert_eq!(
            duration_to_u64_millis_saturating(Duration::from_millis(1)),
            1
        );
        assert_eq!(
            duration_to_u64_millis_saturating(Duration::from_micros(1_999)),
            1
        );
        assert_eq!(
            duration_to_u64_millis_saturating(Duration::from_millis(u64::MAX)),
            u64::MAX
        );
        assert_eq!(
            duration_to_u64_millis_saturating(Duration::from_millis(u64::MAX - 1)),
            u64::MAX - 1
        );
        // `Duration::MAX` is u64::MAX seconds, about 1.8e22 milliseconds.
        assert_eq!(duration_to_u64_millis_saturating(Duration::MAX), u64::MAX);
        let just_over = Duration::from_millis(u64::MAX) + Duration::from_millis(1);
        assert_eq!(duration_to_u64_millis_saturating(just_over), u64::MAX);
    }

    #[test]
    fn f64_seconds_to_u64_millis_rounds_to_nearest_millisecond() {
        assert_eq!(f64_seconds_to_u64_millis(1.2344, "duration").unwrap(), 1234);
        assert_eq!(f64_seconds_to_u64_millis(1.2345, "duration").unwrap(), 1235);
        assert_eq!(f64_seconds_to_u64_millis(0.0004, "duration").unwrap(), 0);
        assert_eq!(f64_seconds_to_u64_millis(0.0005, "duration").unwrap(), 1);
    }

    #[test]
    fn f64_seconds_to_u64_millis_accepts_zero() {
        assert_eq!(f64_seconds_to_u64_millis(0.0, "duration").unwrap(), 0);
    }

    #[test]
    fn f64_seconds_to_u64_millis_rejects_invalid_values() {
        let problem = |error| match error {
            UtilsError::InvalidNumber { problem, .. } => problem,
            other => panic!("unexpected {other:?}"),
        };
        let negative = f64_seconds_to_u64_millis(-1.0, "duration").unwrap_err();
        assert_eq!(problem(negative), NumberProblem::Negative);

        let nan = f64_seconds_to_u64_millis(f64::NAN, "duration").unwrap_err();
        assert_eq!(problem(nan), NumberProblem::NotFinite);

        let infinity = f64_seconds_to_u64_millis(f64::INFINITY, "duration").unwrap_err();
        assert_eq!(problem(infinity), NumberProblem::NotFinite);

        let too_long = f64_seconds_to_u64_millis(f64::MAX, "duration").unwrap_err();
        assert_eq!(problem(too_long), NumberProblem::DurationOverflow);
    }

    #[test]
    fn f64_seconds_to_u64_millis_rejects_u64_millis_overflow() {
        let overflow_seconds = "18446744073709552".parse::<f64>().unwrap();
        let err = f64_seconds_to_u64_millis(overflow_seconds, "duration").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn u32_conversions_are_lossless_on_supported_targets() {
        assert_eq!(u32_to_i32(0, "value").unwrap(), 0);
        assert_eq!(u32_to_i32(i32::MAX as u32, "value").unwrap(), i32::MAX);
        assert_eq!(u32_to_i64(u32::MAX), i64::from(u32::MAX));
        assert_eq!(u32_to_usize(0, "value").unwrap(), 0);

        #[cfg(any(target_pointer_width = "32", target_pointer_width = "64"))]
        assert_eq!(u32_to_usize(u32::MAX, "value").unwrap(), u32::MAX as usize);
    }

    #[test]
    fn u32_to_i32_rejects_overflow() {
        let overflow = u32::try_from(i32::MAX)
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        let err = u32_to_i32(overflow, "value").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn usize_to_i32_rejects_overflow() {
        let overflow = usize::try_from(i32::MAX)
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let err = usize_to_i32(overflow, "uploaded_part_count").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn usize_to_u32_accepts_bounds_and_rejects_overflow() {
        assert_eq!(usize_to_u32(0, "part_count").unwrap(), 0);

        let max = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
        assert_eq!(usize_to_u32(max, "part_count").unwrap(), u32::MAX);

        if let Some(overflow) = max.checked_add(1) {
            let err = usize_to_u32(overflow, "part_count").unwrap_err();
            assert!(matches!(err, UtilsError::InvalidNumber { .. }));
        }
    }

    #[test]
    fn usize_to_i64_accepts_small_values() {
        assert_eq!(usize_to_i64(1024, "body_len").unwrap(), 1024);
    }

    #[test]
    fn usize_to_u64_accepts_common_values() {
        assert_eq!(usize_to_u64(0, "test").unwrap(), 0);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(usize_to_u64(usize::MAX, "test").unwrap(), u64::MAX);
    }

    #[test]
    fn u64_to_i64_accepts_within_i64_range() {
        assert_eq!(u64_to_i64(0, "test").unwrap(), 0);
        let max_i64_as_u64 = u64::try_from(i64::MAX).unwrap_or(u64::MAX);
        assert_eq!(u64_to_i64(max_i64_as_u64, "test").unwrap(), i64::MAX);
    }

    #[test]
    fn u64_to_i64_rejects_overflow() {
        let overflow = u64::try_from(i64::MAX)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let err = u64_to_i64(overflow, "test").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn u64_to_usize_accepts_within_platform_range() {
        assert_eq!(u64_to_usize(0, "test").unwrap(), 0);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(u64_to_usize(u64::MAX, "test").unwrap(), usize::MAX);
        // on 32-bit this would reject overflow
    }

    #[test]
    #[cfg(target_pointer_width = "32")]
    fn u64_to_usize_rejects_overflow() {
        // u64::MAX won't fit in usize on 32-bit targets
        let err = u64_to_usize(u64::MAX, "cursor_value").unwrap_err();
        assert!(matches!(err, UtilsError::InvalidNumber { .. }));
    }

    #[test]
    fn calc_total_chunks_rounds_up() {
        assert_eq!(
            calc_total_chunks(10_485_761, 5_242_880, "multipart upload").unwrap(),
            3
        );
    }

    #[test]
    fn calc_total_chunks_handles_exact_division() {
        assert_eq!(
            calc_total_chunks(10_485_760, 5_242_880, "multipart upload").unwrap(),
            2
        );
    }

    #[test]
    fn calc_total_chunks_allows_zero_size() {
        assert_eq!(calc_total_chunks(0, 5, "multipart upload").unwrap(), 0);
    }

    #[test]
    fn calc_total_chunks_rejects_negative_total_size() {
        let err = calc_total_chunks(-1, 5, "multipart upload").unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid multipart upload: total size must not be negative"
        );
    }

    #[test]
    fn calc_total_chunks_rejects_non_positive_chunk_size() {
        let err = calc_total_chunks(10, 0, "multipart upload").unwrap_err();
        assert!(matches!(
            err,
            UtilsError::InvalidNumber {
                problem: NumberProblem::ChunkSizeNotPositive,
                ..
            }
        ));
        let err = calc_total_chunks(i64::MAX, 2, "multipart upload").unwrap_err();
        assert!(matches!(
            err,
            UtilsError::InvalidNumber {
                problem: NumberProblem::TotalSizeTooLarge,
                ..
            }
        ));
    }

    #[test]
    fn calc_total_chunks_rejects_i32_overflow() {
        let overflow_total_size = (i64::from(i32::MAX) + 1) * 5;
        let err = calc_total_chunks(overflow_total_size, 1, "multipart upload").unwrap_err();
        assert!(matches!(
            err,
            UtilsError::InvalidNumber {
                problem: NumberProblem::TooManyChunks,
                ..
            }
        ));
    }
}
