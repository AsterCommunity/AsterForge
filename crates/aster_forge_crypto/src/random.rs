//! Operating-system random bytes through `getrandom`.

/// A system random-byte failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("system random generation failed")]
pub struct RandomError;

/// Fills `destination` from the operating-system CSPRNG.
///
/// # Errors
///
/// Returns [`RandomError`] when the operating system cannot supply randomness.
#[expect(
    clippy::map_err_ignore,
    reason = "operating-system RNG errors are deliberately collapsed to one fixed failure"
)]
pub fn fill_random(destination: &mut [u8]) -> Result<(), RandomError> {
    getrandom::fill(destination).map_err(|_| RandomError)
}
