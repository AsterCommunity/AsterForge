//! [`RedisDriverError`]: a redis-rs error that is safe to log and to keep in an error chain.

use std::fmt;

/// An error from redis-rs, held so that its text never reaches a log or an error chain.
///
/// redis-rs's own `Display` and `Debug` (they are the same) can carry configuration and server
/// text: a rejected URL query value, the server's reply line (which may quote command
/// arguments), or a nested I/O or TLS error. This type prints only the [`redis::ErrorKind`] and,
/// when the server sent one, its error code (`WRONGTYPE`, `NOPERM`). It has no
/// [`source`](std::error::Error::source), so a chain renderer stops here. The raw error is
/// available through [`Self::redis_error`], which must never be logged.
///
/// Branch on [`Self::kind`] or on the fact methods, never on text.
#[derive(Clone)]
pub struct RedisDriverError(redis::RedisError);

impl RedisDriverError {
    /// The redis-rs error kind.
    #[must_use]
    pub fn kind(&self) -> redis::ErrorKind {
        self.0.kind()
    }

    /// Whether the error says Redis is unreachable or in a transient state (an I/O failure, a
    /// lost cluster connection, or a server that is loading, failing over or read-only), as
    /// opposed to a deterministic command, data, authentication or configuration error that
    /// waiting cannot fix. A timeout imposed by the caller is not a `RedisDriverError` and is the
    /// caller's to classify.
    ///
    /// This is the one Redis unavailability check in Forge. It states a fact; whether to fall
    /// back, retry or give up is the caller's decision.
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        match self.0.kind() {
            redis::ErrorKind::Io | redis::ErrorKind::ClusterConnectionNotFound => true,
            redis::ErrorKind::Server(kind) => matches!(
                kind,
                redis::ServerErrorKind::BusyLoading
                    | redis::ServerErrorKind::TryAgain
                    | redis::ServerErrorKind::ClusterDown
                    | redis::ServerErrorKind::MasterDown
                    | redis::ServerErrorKind::ReadOnly
            ),
            _ => false,
        }
    }

    /// The raw redis-rs error.
    ///
    /// **Never log it**, and never put it in a response: its text can contain a configuration
    /// value or server output that quotes command arguments. Use it only to inspect structured
    /// fields this type does not expose.
    #[must_use]
    pub fn redis_error(&self) -> &redis::RedisError {
        &self.0
    }

    /// The server's error code, when it is a plain code word. redis-rs takes the code from the
    /// first word of the server's error line, so a reply that does not start with an upper-case
    /// code (an unusual module or proxy reply) is not shown.
    fn code(&self) -> Option<&str> {
        self.0.code().filter(|code| is_code_word(code))
    }
}

/// Whether `code` looks like a Redis error code: 1 to 32 upper-case ASCII letters, digits, `_`
/// or `-`.
fn is_code_word(code: &str) -> bool {
    (1..=MAX_CODE_BYTES).contains(&code.len())
        && code.bytes().all(|byte| {
            byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

/// The longest error code [`RedisDriverError`] prints.
const MAX_CODE_BYTES: usize = 32;

impl From<redis::RedisError> for RedisDriverError {
    fn from(error: redis::RedisError) -> Self {
        Self(error)
    }
}

impl fmt::Display for RedisDriverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "redis driver error (kind {:?}", self.kind())?;
        if let Some(code) = self.code() {
            write!(formatter, ", code {code}")?;
        }
        formatter.write_str(")")
    }
}

impl fmt::Debug for RedisDriverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RedisDriverError")
            .field("kind", &self.kind())
            .field("code", &self.code())
            .finish()
    }
}

impl std::error::Error for RedisDriverError {}

#[cfg(test)]
mod tests;
