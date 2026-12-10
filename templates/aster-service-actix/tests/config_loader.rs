//! Static configuration loader integration tests.

use aster_forge_test::temp::TestTempDir;
use {{crate_name}} as service;
use std::fs;
use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn default_config_uses_generated_data_paths() {
    let config = service::config::AppConfig::default();

    assert_eq!(config.server.temp_dir, ".tmp");
    assert_eq!(
        config
            .database
            .url
            .as_ref()
            .and_then(aster_forge_utils::url::CredentialedUrl::as_url),
        Some("sqlite://{{project-name}}.db?mode=rwc")
    );
    assert_eq!(
        config.logging,
        aster_forge_logging::LoggingConfig::default()
    );
}

#[test]
fn default_config_file_is_created_under_data_dir() {
    let _guard = EnvGuard::capture();
    let directory = unique_project_temp_dir();
    let dir = directory.path();
    fs::create_dir_all(dir).expect("create temp config dir");
    let config_path = dir.join("data").join("config.toml");

    unsafe {
        std::env::set_var(service::config::CONFIG_ENV_VAR, &config_path);
    }
    let loaded = service::config::load().expect("load config");
    let generated = fs::read_to_string(&config_path).expect("read generated config");

    assert_eq!(
        loaded.server.temp_dir,
        runtime_relative_path(dir.join("data").join(".tmp"))
    );
    let expected_database_url = format!(
        "sqlite://{}?mode=rwc",
        runtime_relative_path(dir.join("data").join("{{project-name}}.db"))
    );
    assert_eq!(
        loaded
            .database
            .url
            .as_ref()
            .and_then(aster_forge_utils::url::CredentialedUrl::as_url),
        Some(expected_database_url.as_str())
    );
    assert!(config_path.exists());
    assert!(generated.contains("# {{project-name}} configuration file"));
    assert!(generated.contains(r#"temp_dir = ".tmp""#));
    assert!(generated.contains(r#"url = "sqlite://{{project-name}}.db?mode=rwc""#));
    assert!(generated.contains("[[logging.outputs]]"));
    assert!(generated.contains(r#"kind = "console""#));
}

#[test]
fn config_file_overrides_are_loaded_and_relative_paths_resolve_from_config_dir() {
    let _guard = EnvGuard::capture();
    let directory = unique_project_temp_dir();
    let dir = directory.path();
    let config_path = dir.join("data").join("config.toml");
    fs::create_dir_all(
        config_path
            .parent()
            .expect("config path should have parent"),
    )
    .expect("create temp config dir");
    fs::write(
        &config_path,
        r#"
[server]
temp_dir = ".tmp"

[database]
url = "sqlite://custom.db?mode=rwc"

[[logging.outputs]]
kind = "file"
path = "service.log"
"#,
    )
    .expect("write config");

    unsafe {
        std::env::set_var(service::config::CONFIG_ENV_VAR, &config_path);
    }
    let loaded = service::config::load().expect("load config");

    assert_eq!(
        loaded.server.temp_dir,
        runtime_relative_path(dir.join("data").join(".tmp"))
    );
    let expected_database_url = format!(
        "sqlite://{}?mode=rwc",
        runtime_relative_path(dir.join("data").join("custom.db"))
    );
    assert_eq!(
        loaded
            .database
            .url
            .as_ref()
            .and_then(aster_forge_utils::url::CredentialedUrl::as_url),
        Some(expected_database_url.as_str())
    );
    assert_eq!(
        loaded.logging.outputs,
        [aster_forge_logging::OutputConfig::File {
            path: runtime_relative_path(dir.join("data").join("service.log")).into(),
            format: aster_forge_logging::LogFormat::Text,
            rotation: aster_forge_logging::Rotation::Daily,
            retention: None,
        }]
    );
}

/// A logging file path that names a directory is refused as written, before it is resolved
/// against the config directory, which would turn it into a file path.
#[test]
fn a_logging_file_path_naming_a_directory_is_refused_before_resolution() {
    let _guard = EnvGuard::capture();
    let directory = unique_project_temp_dir();
    let config_path = directory.path().join("data").join("config.toml");
    fs::create_dir_all(
        config_path
            .parent()
            .expect("config path should have parent"),
    )
    .expect("create temp config dir");
    fs::write(
        &config_path,
        r#"
[[logging.outputs]]
kind = "file"
path = "logs/"
"#,
    )
    .expect("write config");

    unsafe {
        std::env::set_var(service::config::CONFIG_ENV_VAR, &config_path);
    }
    let error = service::config::load().expect_err("a directory is not a log file");

    let message = error.operator_detail();
    assert!(
        message.contains("logging file output path `logs/` must end in a UTF-8 file name"),
        "{message}"
    );
}

const SENTINEL: &str = "SENTINEL-config-secret";

/// Writes a config whose secret sits on a line with a TOML syntax error.
fn write_unparseable_config(directory: &TestTempDir) -> std::path::PathBuf {
    let config_path = directory.path().join("data").join("config.toml");
    fs::create_dir_all(
        config_path
            .parent()
            .expect("config path should have parent"),
    )
    .expect("create temp config dir");
    fs::write(
        &config_path,
        format!("[server]\nhost = \"127.0.0.1\"\napi_key = \"{SENTINEL}\" oops\n"),
    )
    .expect("write config");
    config_path
}

/// A parse error quotes the refused line, secret included: only the operator detail shows it.
#[test]
fn an_unparseable_config_is_reported_only_through_the_operator_detail() {
    let _guard = EnvGuard::capture();
    let directory = unique_project_temp_dir();
    let config_path = write_unparseable_config(&directory);
    unsafe {
        std::env::set_var(service::config::CONFIG_ENV_VAR, &config_path);
    }

    let error = service::config::load().expect_err("the file does not parse");

    let mut rendered = vec![error.to_string(), format!("{error:?}")];
    let mut cause = std::error::Error::source(&error);
    while let Some(link) = cause {
        rendered.push(link.to_string());
        rendered.push(format!("{link:?}"));
        cause = link.source();
    }
    for text in &rendered {
        assert!(!text.contains(SENTINEL), "{text}");
    }
    let detail = error.operator_detail();
    assert!(detail.contains("line 3"), "{detail}");
}

/// The service refuses to start: the operator detail goes to stderr and the exit status is
/// non-zero.
#[test]
fn startup_with_an_unparseable_config_prints_the_detail_and_exits_non_zero() {
    let directory = unique_project_temp_dir();
    let config_path = write_unparseable_config(&directory);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_{{project-name}}"))
        .env(service::config::CONFIG_ENV_VAR, &config_path)
        .current_dir(directory.path())
        .output()
        .expect("run the service binary");

    assert!(!output.status.success(), "{:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("loading the configuration failed"),
        "{stderr}"
    );
    assert!(stderr.contains("line 3"), "{stderr}");
    assert!(output.stdout.is_empty(), "nothing on stdout");
}

#[test]
fn environment_overrides_static_config() {
    let _guard = EnvGuard::capture();

    unsafe {
        std::env::remove_var(service::config::CONFIG_ENV_VAR);
        std::env::set_var("ASTER__SERVER__HOST", "0.0.0.0");
    }

    let loaded = service::config::load().expect("load config");

    assert_eq!(loaded.server.host, "0.0.0.0");
}

/// `[config_sync].topic` was removed (the reload topic derives from `PRODUCT_NAMESPACE`): set
/// through the environment it is refused, not ignored, and the error names the variable.
#[test]
fn a_config_sync_topic_from_the_environment_is_refused() {
    let _guard = EnvGuard::capture();

    unsafe {
        std::env::remove_var(service::config::CONFIG_ENV_VAR);
        std::env::set_var(CONFIG_SYNC_TOPIC_ENV_VAR, "aster.config_reload");
    }

    let error = service::config::load().expect_err("the removed key is refused");

    let message = error.operator_detail();
    assert!(message.contains("ASTER__CONFIG_SYNC__TOPIC"), "{message}");
}

/// The config-sync reload topic `<PRODUCT_NAMESPACE>.config_reload` fits a reverse-DNS name, so
/// building the runtime never fails on it at startup.
#[test]
fn the_product_namespace_has_room_for_its_reload_topic() {
    service::PRODUCT_NAMESPACE
        .join("config_reload")
        .expect("the reload topic");
}

const CONFIG_SYNC_TOPIC_ENV_VAR: &str = "ASTER__CONFIG_SYNC__TOPIC";

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    config_path: Option<std::ffi::OsString>,
    server_host: Option<std::ffi::OsString>,
    config_sync_topic: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn capture() -> Self {
        let lock = ENV_LOCK.lock().expect("env lock poisoned");
        Self {
            _lock: lock,
            config_path: std::env::var_os(service::config::CONFIG_ENV_VAR),
            server_host: std::env::var_os("ASTER__SERVER__HOST"),
            config_sync_topic: std::env::var_os(CONFIG_SYNC_TOPIC_ENV_VAR),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe {
            restore_env_var(service::config::CONFIG_ENV_VAR, self.config_path.clone());
            restore_env_var("ASTER__SERVER__HOST", self.server_host.clone());
            restore_env_var(CONFIG_SYNC_TOPIC_ENV_VAR, self.config_sync_topic.clone());
        }
    }
}

unsafe fn restore_env_var(key: &str, value: Option<std::ffi::OsString>) {
    match value {
        Some(value) => unsafe {
            std::env::set_var(key, value);
        },
        None => unsafe {
            std::env::remove_var(key);
        },
    }
}

fn unique_project_temp_dir() -> TestTempDir {
    let root = std::env::current_dir()
        .expect("resolve current dir")
        .join("target")
        .join("config-loader-tests");
    TestTempDir::new_in(root, "config-loader")
}

fn runtime_relative_path(path: std::path::PathBuf) -> String {
    let cwd = std::env::current_dir().expect("resolve current dir");
    path.strip_prefix(&cwd)
        .expect("test path should be under current dir")
        .to_string_lossy()
        .into_owned()
}
