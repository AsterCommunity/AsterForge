//! Framework-neutral API helper errors.
/// Result type returned by API helper functions.
pub type Result<T> = std::result::Result<T, ApiError>;

/// Error type for generic API helper failures. `Display` names the cursor (a label the caller
/// chose) and the rule it broke, never the cursor's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ApiError {
    /// A pagination cursor from the request was refused.
    #[error("invalid {cursor} cursor: {problem}")]
    InvalidCursor {
        /// The caller's label for the cursor, such as `audit log`.
        cursor: &'static str,
        /// The rule the cursor broke.
        problem: CursorProblem,
    },
}

/// Why a pagination cursor was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CursorProblem {
    /// Only some of the cursor's components are present.
    #[error("requires {components}")]
    Incomplete {
        /// The components the cursor needs together, such as `value and id`.
        components: &'static str,
    },
    /// The cursor's numeric id is zero or negative.
    #[error("id must be positive")]
    IdNotPositive,
    /// A text component of the cursor is empty or only whitespace.
    #[error("{component} must not be empty")]
    Empty {
        /// The empty component, such as `id` or `name`.
        component: &'static str,
    },
}
