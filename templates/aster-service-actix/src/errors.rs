//! Product error boundary.
//!
//! Keep product-facing status codes, response policies, localization, and audit wording outside
//! Forge. Shared envelope serialization belongs to Forge; product error mapping stays here.

/// Product result type.
pub type Result<T> = std::result::Result<T, AppError>;

/// Product error type used by the generated service skeleton.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// Database or shared persistence failure.
    #[error("database error: {0}")]
    Database(String),
    /// Runtime assembly or lifecycle failure.
    #[error("runtime error: {0}")]
    Runtime(String),
    /// Runtime configuration or config-sync failure.
    #[error("config error: {0}")]
    Config(String),
    /// A Forge configuration error. Its text is fixed; the cause (for a failed load, the
    /// parser's message, which can quote a secret) is read only through
    /// [`AppError::operator_detail`].
    #[error("config error: {0}")]
    ConfigCore(aster_forge_config::ConfigCoreError),
    /// Mail delivery failure.
    #[error("mail delivery error: {0}")]
    Mail(String),
    /// Runtime data directory preparation failure.
    #[error("io error: {0}")]
    Io(String),
}

/// The error and every source, joined by `: `. Forge's database errors print no driver text
/// (the raw driver error stays behind `DriverError::driver()`), so the chain is safe to log.
pub(crate) fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(next) = source {
        text.push_str(": ");
        text.push_str(&next.to_string());
        source = next.source();
    }
    text
}

impl From<aster_forge_db::DbError> for AppError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Database(chain(&error))
    }
}

impl From<aster_forge_db::DbConfigProblem> for AppError {
    fn from(problem: aster_forge_db::DbConfigProblem) -> Self {
        Self::Config(chain(&problem))
    }
}

impl From<aster_forge_db::DbOpenError> for AppError {
    /// Opening the database is startup: a refused configuration is the operator's to fix, the
    /// rest (unreachable or unsupported server) a database failure.
    fn from(error: aster_forge_db::DbOpenError) -> Self {
        match error.kind() {
            aster_forge_db::DbOpenErrorKind::Misconfigured => Self::Config(chain(&error)),
            aster_forge_db::DbOpenErrorKind::Unreachable
            | aster_forge_db::DbOpenErrorKind::UnsupportedServer => Self::Database(chain(&error)),
        }
    }
}

impl From<aster_forge_mail::MailOutboxRetryPolicyError> for AppError {
    fn from(error: aster_forge_mail::MailOutboxRetryPolicyError) -> Self {
        Self::Config(error.to_string())
    }
}

impl From<aster_forge_mail::MailOutboxDispatchConfigError> for AppError {
    fn from(error: aster_forge_mail::MailOutboxDispatchConfigError) -> Self {
        Self::Config(error.to_string())
    }
}

impl From<aster_forge_mail::MailOutboxStoreError> for AppError {
    fn from(error: aster_forge_mail::MailOutboxStoreError) -> Self {
        // The display text names the operation; the classification is in the source chain.
        Self::Database(chain(&error))
    }
}

impl From<sea_orm::DbErr> for AppError {
    fn from(error: sea_orm::DbErr) -> Self {
        // Through `DbError`: the raw driver text (SQL, values) stays out of the message.
        Self::from(aster_forge_db::DbError::from(error))
    }
}

impl From<aster_forge_runtime::AsterRuntimeError> for AppError {
    fn from(error: aster_forge_runtime::AsterRuntimeError) -> Self {
        Self::Runtime(error.to_string())
    }
}

impl From<aster_forge_config::ConfigCoreError> for AppError {
    fn from(error: aster_forge_config::ConfigCoreError) -> Self {
        Self::ConfigCore(error)
    }
}

impl AppError {
    /// The full text for the operator at startup (stderr or the startup log): for a Forge
    /// configuration error it includes the loader's or the section's own message, with the line
    /// and column of a parse error. Never return it to a client or put it in a response: it may
    /// quote config values, secrets included.
    #[must_use]
    pub fn operator_detail(&self) -> String {
        match self {
            Self::ConfigCore(error) => format!("config error: {}", error.operator_detail()),
            other => other.to_string(),
        }
    }
}

impl From<aster_forge_cache::CacheError> for AppError {
    fn from(error: aster_forge_cache::CacheError) -> Self {
        Self::Config(error.to_string())
    }
}

impl From<config::ConfigError> for AppError {
    fn from(error: config::ConfigError) -> Self {
        Self::Config(error.to_string())
    }
}

impl From<aster_forge_mail::MailDeliveryError> for AppError {
    fn from(error: aster_forge_mail::MailDeliveryError) -> Self {
        Self::Mail(error.to_string())
    }
}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}
