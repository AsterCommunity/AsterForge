//! Product process entrypoint.
//!
//! Keep `main.rs` thin. The entrypoint installs common process hooks, prepares product resources,
//! and then hands control to the Forge runtime component graph.

use std::io;
use std::path::Path;

/// Runs the service until a shutdown signal is received.
pub async fn run() -> io::Result<()> {
    aster_forge_panic::install_panic_hook(aster_forge_panic::PanicHookConfig::new(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_REPOSITORY"),
    ));

    let config = match crate::config::load() {
        Ok(config) => config,
        Err(error) => {
            // Logging is not set up yet, and the operator needs the parser's line and column.
            // The detail can quote config values, so it goes to stderr only, never to a client.
            eprintln!("{}: {}", env!("CARGO_PKG_NAME"), error.operator_detail());
            std::process::exit(1);
        }
    };
    prepare_runtime_directories(&config).map_err(to_io_error)?;
    // Fails fast: an unopenable log file, an invalid `RUST_LOG` or a second subscriber stops
    // startup. Keep the guard until the process exits.
    // The template runs no configuration file work before logging (no migration, no generated
    // secret), so it has no notes. Once it does, its loader returns the notes with the config,
    // and they go here instead.
    let logging = std::sync::Arc::new(
        aster_forge_logging::Logging::from_config(&config.logging)
            .init(aster_forge_logging::StartupNotes::without_config_file())
            .map_err(to_io_error)?,
    );
    let logging_health: crate::runtime::LoggingHealth = {
        let logging = std::sync::Arc::clone(&logging);
        std::sync::Arc::new(move || logging.sink_health())
    };

    // The process's one clock, built once here and passed down.
    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    let state = crate::runtime::assembly::prepare_state(config, clock, Some(logging_health))
        .await
        .map_err(to_io_error)?;
    crate::runtime::assembly::run(state).await
}

fn to_io_error(error: impl ToString) -> io::Error {
    io::Error::other(error.to_string())
}

fn prepare_runtime_directories(config: &crate::config::AppConfig) -> crate::errors::Result<()> {
    std::fs::create_dir_all(&config.server.temp_dir)?;
    if let Some(database_url) = config
        .database
        .url
        .as_ref()
        .and_then(aster_forge_utils::url::CredentialedUrl::as_url)
    {
        create_sqlite_parent_dir(database_url)?;
    }
    Ok(())
}

fn create_sqlite_parent_dir(url: &str) -> crate::errors::Result<()> {
    let Some(path_and_query) = url.strip_prefix("sqlite://") else {
        return Ok(());
    };
    if path_and_query.starts_with(":memory:") || path_and_query.contains("mode=memory") {
        return Ok(());
    }
    let path = path_and_query
        .split_once('?')
        .map_or(path_and_query, |(path, _query)| path);
    create_parent_dir(path)
}

fn create_parent_dir(path: &str) -> crate::errors::Result<()> {
    let parent = Path::new(path).parent();
    if let Some(parent) = parent.filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}
