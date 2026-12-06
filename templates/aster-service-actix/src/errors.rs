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

impl From<aster_forge_db::DbError> for AppError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Database(error.to_string())
    }
}

impl From<aster_forge_mail::MailOutboxStoreError> for AppError {
    fn from(error: aster_forge_mail::MailOutboxStoreError) -> Self {
        // The display text names the operation; the driver detail is in the source chain.
        let detail = std::error::Error::source(&error)
            .map_or_else(String::new, |source| format!(": {source}"));
        Self::Database(format!("{error}{detail}"))
    }
}

impl From<sea_orm::DbErr> for AppError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(error.to_string())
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
