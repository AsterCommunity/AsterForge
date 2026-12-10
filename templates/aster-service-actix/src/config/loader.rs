//! Static configuration loader.
//!
//! The loader keeps generated services convenient for local development while supporting real
//! deployment files. Like AsterDrive and AsterYggdrasil, first startup writes `data/config.toml`,
//! then loads that file and overlays `ASTER__...` environment variables.

use std::path::{Path, PathBuf};

use crate::errors::{AppError, Result};

/// Environment variable used to override the static configuration file path.
pub const CONFIG_ENV_VAR: &str = "ASTER_CONFIG";

/// Default static configuration file path.
pub const DEFAULT_CONFIG_PATH: &str = "data/config.toml";

/// Loads static configuration from `ASTER_CONFIG` or `data/config.toml`.
pub fn load() -> Result<super::AppConfig> {
    let path = config_path();
    ensure_default_config_exists(&path, &super::AppConfig::default())?;

    let loaded = aster_forge_config::load_config(|| -> Result<super::AppConfig> {
        let mut config = ::config::Config::builder()
            .add_source(::config::File::from(path.as_path()).required(false))
            .add_source(
                ::config::Environment::with_prefix("ASTER")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()?
            .try_deserialize::<super::AppConfig>()?;
        // The logging section is checked as written: resolving a path against the config
        // directory would turn `logs/` into a file path the check no longer refuses.
        // `load_config` checks every section again after normalization.
        config
            .logging
            .validate()
            .map_err(|error| AppError::Config(error.to_string()))?;
        normalize_paths(&mut config, &path)?;
        Ok(config)
    })?;
    aster_forge_logging::info!(config_file = %path.display(), "loaded configuration file");
    Ok(loaded)
}

fn config_path() -> PathBuf {
    std::env::var_os(CONFIG_ENV_VAR)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH))
}

fn ensure_default_config_exists(path: &Path, default: &super::AppConfig) -> Result<()> {
    if path.exists() {
        return Ok(());
    }

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }

    let toml = toml::to_string_pretty(default).map_err(|error| {
        AppError::Config(format!(
            "failed to serialize default configuration: {error}"
        ))
    })?;
    let content = format!(
        "# {service} configuration file\n\
         # Generated on first startup; edit as needed.\n\
         # Relative paths are resolved against the directory containing this file.\n\n\
         {toml}",
        service = env!("CARGO_PKG_NAME")
    );
    std::fs::write(path, content)?;
    Ok(())
}

fn normalize_paths(config: &mut super::AppConfig, config_path: &Path) -> Result<()> {
    let base_dir = std::env::current_dir()?;
    let raw_config_dir = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let config_dir = if raw_config_dir.is_absolute() {
        raw_config_dir.to_path_buf()
    } else {
        base_dir.join(raw_config_dir)
    };

    config.server.temp_dir = aster_forge_utils::paths::resolve_config_relative_path(
        &base_dir,
        &config_dir,
        &config.server.temp_dir,
    )
    .map_err(|error| AppError::Config(error.to_string()))?;
    for output in &mut config.logging.outputs {
        if let aster_forge_logging::OutputConfig::File { path, .. } = output {
            let relative = path.to_str().ok_or_else(|| {
                AppError::Config(format!(
                    "logging file output path `{}` is not UTF-8",
                    path.display()
                ))
            })?;
            *path = aster_forge_utils::paths::resolve_config_relative_path(
                &base_dir,
                &config_dir,
                relative,
            )
            .map_err(|error| AppError::Config(error.to_string()))?
            .into();
        }
    }
    let database_url = config
        .database
        .url
        .get_or_insert_with(|| super::DEFAULT_DATABASE_URL.into());
    if let aster_forge_utils::url::CredentialedUrl::Url(database_url) = database_url {
        *database_url = aster_forge_utils::paths::resolve_config_relative_sqlite_url(
            &base_dir,
            &config_dir,
            database_url,
        )
        .map_err(|error| AppError::Config(error.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_default_file_uses_config_relative_paths() {
        let directory = aster_forge_test::temp::TestTempDir::new("loader-default");
        let path = directory.join("config.toml");

        ensure_default_config_exists(&path, &crate::config::AppConfig::default())
            .expect("write default config");
        let generated = std::fs::read_to_string(&path).expect("read default config");

        assert!(generated.contains(r#"temp_dir = ".tmp""#));
        assert!(generated.contains(r#"url = "sqlite://{{project-name}}.db?mode=rwc""#));
    }

    /// A `[database]` section without `url` (here only a pool size) gets the service's default
    /// URL, resolved against the config directory like an explicit one.
    #[test]
    fn a_database_section_without_url_gets_the_default_url() {
        let directory = aster_forge_test::temp::TestTempDir::new_in(
            std::env::current_dir()
                .expect("resolve current dir")
                .join("target")
                .join("config-loader-tests"),
            "loader-default-url",
        );
        let path = directory.join("config.toml");
        std::fs::write(&path, "[database]\npool_size = 20\n").expect("write config");

        let mut loaded = ::config::Config::builder()
            .add_source(::config::File::from(path.as_path()))
            .build()
            .expect("build config")
            .try_deserialize::<crate::config::AppConfig>()
            .expect("deserialize config");
        assert_eq!(loaded.database.url, None);
        normalize_paths(&mut loaded, &path).expect("normalize config");

        assert_eq!(loaded.database.pool_size, 20);
        assert_eq!(
            loaded.database.retry_count,
            aster_forge_db::DEFAULT_RETRY_COUNT
        );
        let url = loaded
            .database
            .url
            .as_ref()
            .and_then(aster_forge_utils::url::CredentialedUrl::as_url)
            .expect("the default URL")
            .to_owned();
        assert!(
            url.starts_with("sqlite://") && url.ends_with("{{project-name}}.db?mode=rwc"),
            "{url}"
        );
        aster_forge_config::ValidatableConfig::validate(&loaded.database).expect("valid");
        let resolved = loaded
            .database
            .resolve(crate::config::DEFAULT_DATABASE_URL)
            .expect("resolved");
        assert_eq!(
            resolved.url.as_url(),
            Some(url.as_str()),
            "the loader's default is kept"
        );
    }

    #[test]
    fn structured_database_credentials_preserve_base_url_and_secrets_stay_out_of_serde() {
        let directory = aster_forge_test::temp::TestTempDir::new_in(
            std::env::current_dir()
                .expect("resolve current dir")
                .join("target")
                .join("config-loader-tests"),
            "loader-credentials",
        );
        let path = directory.join("config.toml");
        std::fs::write(
            &path,
            r#"
[database]
url = { base_url = "postgres://db.example:5432/app", username = "raw-user@example.com", password = "raw#[]{}secret" }
"#,
        )
        .expect("write credential config");

        let mut loaded = ::config::Config::builder()
            .add_source(::config::File::from(path.as_path()))
            .build()
            .expect("build credential config")
            .try_deserialize::<crate::config::AppConfig>()
            .expect("deserialize credential config");
        normalize_paths(&mut loaded, &path).expect("normalize credential config");

        assert_eq!(
            loaded.database.url,
            Some(aster_forge_utils::url::CredentialedUrl::Credentials {
                base_url: "postgres://db.example:5432/app".into(),
                username: Some("raw-user@example.com".to_string()),
                password: Some("raw#[]{}secret".to_string()),
            })
        );

        let serialized = toml::to_string(&loaded).expect("serialize loaded config");
        assert!(serialized.contains("postgres://db.example:5432/app"));
        assert!(!serialized.contains("raw-user@example.com"));
        assert!(!serialized.contains("raw#[]{}secret"));
        assert!(!serialized.contains("raw%23%5B%5D"));
    }
}
