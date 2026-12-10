//! `Display` and `Error` of the writer's failures.

use super::{BufferFlushError, RecordError, WriteFailure, WriteFailureCause};

impl<E: std::fmt::Display> std::fmt::Display for WriteFailure<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "write failed ({:?}): ", self.class)?;
        match &self.cause {
            WriteFailureCause::Persistence(error) => error.fmt(f),
            WriteFailureCause::Panicked => {
                f.write_str("sink or worker panicked; commit outcome unknown")
            }
            WriteFailureCause::TimedOut => {
                f.write_str("attempt took too long; commit outcome unknown")
            }
            WriteFailureCause::Cancelled => f.write_str("sink interrupted; commit outcome unknown"),
            WriteFailureCause::NotAttempted => {
                f.write_str("cancelled before persistence was attempted")
            }
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for WriteFailure<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.cause {
            WriteFailureCause::Persistence(error) => Some(error.as_ref()),
            WriteFailureCause::Panicked
            | WriteFailureCause::TimedOut
            | WriteFailureCause::Cancelled
            | WriteFailureCause::NotAttempted => None,
        }
    }
}
impl<T, E: std::fmt::Display> std::fmt::Display for RecordError<T, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning(_) => f.write_str("writer admission is closed or not started"),
            Self::Full(_) => f.write_str("writer admission capacity exhausted"),
            Self::DirectFailed(error) => {
                write!(f, "accepted overflow record remains unconfirmed: {error}")
            }
            Self::DirectPending => {
                f.write_str("accepted overflow record is not confirmed yet; the writer keeps it")
            }
        }
    }
}
impl<T: std::fmt::Debug, E: std::error::Error + 'static> std::error::Error for RecordError<T, E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DirectFailed(error) => Some(error),
            Self::NotRunning(_) | Self::Full(_) | Self::DirectPending => None,
        }
    }
}
impl<E: std::fmt::Display> std::fmt::Display for BufferFlushError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotStarted => f.write_str("writer has not started"),
            Self::Stopped => f.write_str("writer stopped with unconfirmed records"),
            Self::Write(error) => error.fmt(f),
            Self::Deadline => f.write_str("flush deadline elapsed; records remain unconfirmed"),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for BufferFlushError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(error) => Some(error),
            Self::NotStarted | Self::Stopped | Self::Deadline => None,
        }
    }
}
