//! Generated secret keys written back to the product's `config.toml`.
//!
//! On first start a product needs stable secrets (signing keys, encryption
//! master keys) that nobody configured. [`ensure_generated_secrets`] fills in
//! each missing one with a freshly generated value and persists it to the
//! configuration file, so the next start reads the same value. The file is
//! rewritten through [`config_file`]'s write path (comments
//! kept, sidecar lock, atomic and durable replace, links and read-only files
//! refused); in addition:
//!
//! - A missing file is created from the product's template, complete with the generated secrets,
//!   also when the environment supplies every secret. Missing directories on its path are
//!   created. An existing file, even an empty one, never takes anything from the template. The
//!   template is checked on every call all the same, so a broken one fails every start, not only
//!   a fresh install.
//! - An existing file that holds one of the secrets is kept private to the service user: on Unix
//!   the permissions of its group and other users are removed. Where that is not possible (a
//!   read-only mount, another owner) the report warns and the start goes on, a deliberate
//!   exception to failing fast, since the operator often cannot change a mounted file in place.
//!   See [`FileAccess`]. On Windows the directory's ACL applies; nothing is checked.
//! - A secret supplied through its environment override is never written
//!   back (the operator chose where it lives).
//! - Concurrent starts: the first one generates and writes, the others re-read
//!   under the lock and find the keys present, so every start uses the same
//!   value.
//! - An empty value counts as missing and is replaced in place. A product
//!   whose existing data may be sealed with an empty key must refuse that
//!   configuration before calling this (`MasterKey::new` already refuses an
//!   empty key for anything sealed from now on).
//! - Inline tables (`auth = { ... }`) are read and extended like standard
//!   ones; missing tables are created as standard tables.
//! - Values never reach logs or errors.
//!
//! [`ensure_generated_secrets`] runs before the configuration is loaded, so before logging is set
//! up from it, and it logs nothing: which secrets it generated comes back in the
//! [`GeneratedSecretsReport`], which the product prints to the operator (stderr) before it starts
//! logging. The report names keys and the file, never a value.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, value};

use crate::config_file::{self, ConfigFileError, Pauses, Rewrite, TomlPosition};
#[cfg(test)]
use crate::config_file::{lock_path, parent_dir};

mod file_access;

use file_access::Notice;
pub use file_access::{FileAccess, OpenReason};

/// Why [`ensure_generated_secrets`] failed. Never contains values or file content.
#[derive(Debug, thiserror::Error)]
pub enum GeneratedSecretsError {
    /// The configuration file could not be read, created or rewritten.
    #[error(transparent)]
    File(#[from] ConfigFileError),
    /// The product's template is unusable: a bug in the product. It is checked on every call,
    /// whether or not the file exists, and nothing is read, created or written then.
    #[error("the configuration template is unusable")]
    Template(#[from] TemplateError),
}

/// Why the product's template is unusable. Never contains values.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// The template is not valid TOML.
    #[error("the template is not valid TOML ({})", TomlPosition(span.as_ref()))]
    InvalidToml {
        /// Byte range of the problem, when known.
        span: Option<std::ops::Range<usize>>,
    },
    /// The template sets one of the secrets, which would then not be generated, or would be
    /// written although the environment supplies it.
    #[error("the template sets {key}, which must be generated")]
    SetsSecret {
        /// Dotted name of the secret.
        key: String,
    },
    /// A table on a secret's path is something else in the template.
    #[error("`{name}` in the template must be a table")]
    NotATable {
        /// Dotted name of the offending item.
        name: String,
    },
}

/// One secret the product generates when it is missing.
pub struct GeneratedSecret<'a> {
    /// Path of tables holding the key, such as `["auth"]`.
    pub table: &'a [&'a str],
    /// The key, such as `"mfa_secret_key"`. When the environment sets the key (see
    /// [`ensure_generated_secrets`]), nothing is generated or written back.
    pub key: &'a str,
    /// Produces a new value; for an encryption key,
    /// `&|| aster_forge_crypto::MasterKey::generate().expose_secret().to_owned()`.
    pub generate: &'a dyn Fn() -> String,
}

impl std::fmt::Debug for GeneratedSecret<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GeneratedSecret")
            .field("table", &self.table)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Outcome of [`ensure_generated_secrets`]: the only record of what it wrote, since it runs
/// before logging exists.
///
/// Its lines name keys and the file, never a value. [`info`](Self::info) has one line when the
/// file was created, one per generated secret and one when the file's mode was tightened;
/// [`warnings`](Self::warnings) has one when the mode could not be (see
/// [`file_access`](Self::file_access)) and one when the directory could not be synced before using
/// a file another start wrote (see [`unsynced_directory`](Self::unsynced_directory)). A product
/// that prints with levels prints the two lists itself; `Display` is both, each warning starting
/// with `warning: `. Print it to stderr at startup unless [`is_empty`](Self::is_empty):
///
/// ```no_run
/// # fn run(report: aster_forge_config::generated_secrets::GeneratedSecretsReport) {
/// if !report.is_empty() {
///     eprintln!("{report}");
/// }
/// # }
/// ```
///
/// ```text
/// created config.toml with the default configuration
/// generated auth.mfa_secret_key and saved it in config.toml
/// ```
#[derive(Clone)]
pub struct GeneratedSecretsReport {
    file: PathBuf,
    content: String,
    created: bool,
    written: Vec<String>,
    file_access: Option<FileAccess>,
    unsynced_directory: Option<std::io::ErrorKind>,
}

impl GeneratedSecretsReport {
    /// Whether this call created the file from the template. Of several concurrent first starts,
    /// one reports it.
    #[must_use]
    pub fn created(&self) -> bool {
        self.created
    }

    /// The configuration file's content after the call. Load configuration
    /// from it, then apply environment overrides as usual: it holds the
    /// file's values, never an override's. Loading it (rather than reading
    /// the file again) guarantees that a secret generated by this call is
    /// the one persisted.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Dotted names (`auth.mfa_secret_key`) of the secrets this call
    /// generated and wrote; empty when nothing was missing.
    #[must_use]
    pub fn written(&self) -> &[String] {
        &self.written
    }

    /// What was done about an existing file that holds secrets and that its group or other users
    /// could access; `None` when it was private, when this call wrote it, and on Windows.
    #[must_use]
    pub fn file_access(&self) -> Option<FileAccess> {
        self.file_access
    }

    /// The operator's information lines: the file was created, a secret was generated, the
    /// file's mode was tightened.
    #[must_use]
    pub fn info(&self) -> Vec<String> {
        let file = self.file.display();
        let mut lines: Vec<String> = self
            .created
            .then(|| format!("created {file} with the default configuration"))
            .into_iter()
            .chain(
                self.written
                    .iter()
                    .map(|key| format!("generated {key} and saved it in {file}")),
            )
            .collect();
        if let Some(Notice::Info(line)) = self.file_notice() {
            lines.push(line);
        }
        lines
    }

    /// The operator's warnings, without a `warning: ` prefix: the file's mode gives others access
    /// and could not be changed, or the directory could not be synced before use. The start goes
    /// on in both cases.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(Notice::Warning(line)) = self.file_notice() {
            lines.push(line);
        }
        lines.extend(
            self.unsynced_directory
                .map(|kind| config_file::unsynced_directory_notice(&self.file, kind)),
        );
        lines
    }

    fn file_notice(&self) -> Option<Notice> {
        self.file_access.map(|access| access.notice(&self.file))
    }

    /// Whether there is nothing to tell the operator: the file existed and was private, no secret
    /// was generated, and the directory sync before use (if any) succeeded. `Display` is empty
    /// then.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.created
            && self.written.is_empty()
            && self.file_access.is_none()
            && self.unsynced_directory.is_none()
    }

    /// Why syncing the configuration's directory failed when this start used a file another
    /// start had written, if it did (a read-only mount, for example). The file is used as it
    /// is; a writer that crashed between its rename and its sync may have left the secrets
    /// undurable.
    #[must_use]
    pub fn unsynced_directory(&self) -> Option<std::io::ErrorKind> {
        self.unsynced_directory
    }
}

impl std::fmt::Debug for GeneratedSecretsReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GeneratedSecretsReport")
            .field("file", &self.file)
            .field("created", &self.created)
            .field("written", &self.written)
            .field("file_access", &self.file_access)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for GeneratedSecretsReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let warnings = self
            .warnings()
            .into_iter()
            .map(|line| format!("warning: {line}"));
        for (index, line) in self.info().into_iter().chain(warnings).enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            formatter.write_str(&line)?;
        }
        Ok(())
    }
}

/// Fills in every missing secret of `secrets` in the configuration at `path`
/// and persists them, unless the secret's environment override is set.
///
/// `template` is the text of the product's default configuration, with its comments. It is used
/// only when there is no file at `path`: the file is then created from it, with the generated
/// secrets added and the missing directories on its path created. It must be valid TOML and leave
/// the secrets out (or empty); that is checked on every call.
///
/// `env_sets_key` reports whether the environment sets the key at a path
/// (`&["auth", "mfa_secret_key"]`) as the product reads it, as
/// `config_migrations::migrate_config` asks it too:
/// a product that loads through config-rs's
/// `Environment::with_prefix(prefix).separator("__")` passes `|path| keys.sets(path)`
/// with `keys` an [`EnvironmentKeys::from_process`](crate::environment::EnvironmentKeys::from_process), and `|_| false` when it
/// reads no environment. It is a parameter so tests do not touch the process
/// environment. It logs nothing (logging is not set up yet): print
/// the returned report to the operator. Blocks while another process holds the lock, so
/// call it at startup, before the async runtime serves requests.
///
/// # Errors
///
/// Returns [`GeneratedSecretsError::Template`] when the template is unusable, before anything is
/// read or created, and [`GeneratedSecretsError::File`] when the file cannot be read, locked,
/// parsed, created or replaced, is a link or read-only and has to be rewritten,
/// or a table on a secret's path is not a table. The configuration file is not replaced in that
/// case; directories created for a new file and the sidecar `<file>.lock` may already exist and
/// are left in place.
/// The one exception is [`ConfigFileError::DirectorySync`]: the file was
/// replaced, but its durability is unknown, so the secrets must not be used.
pub fn ensure_generated_secrets(
    path: &Path,
    secrets: &[GeneratedSecret<'_>],
    template: &str,
    env_sets_key: impl Fn(&[&str]) -> bool,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    ensure_with_pauses(
        path,
        secrets,
        template,
        env_sets_key,
        &mut Pauses::default(),
    )
}

fn ensure_with_pauses(
    path: &Path,
    secrets: &[GeneratedSecret<'_>],
    template: &str,
    env_sets_key: impl Fn(&[&str]) -> bool,
    pauses: &mut Pauses<'_>,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    let missing = MissingSecrets {
        secrets,
        template: parse_template(template, secrets)?,
        env_sets_key,
    };
    let rewritten = config_file::rewrite(path, &missing, None, pauses)?;
    #[cfg(unix)]
    let file_access = rewritten
        .opened
        .filter(|_| holds_a_secret(secrets, &rewritten.content, path))
        .and_then(|file| file_access::restrict(&file, rustix::process::geteuid().as_raw()));
    #[cfg(not(unix))]
    let file_access = None;
    let Applied { created, written } = rewritten.applied.unwrap_or_default();
    Ok(GeneratedSecretsReport {
        file: path.to_path_buf(),
        content: rewritten.content,
        created,
        written,
        file_access,
        unsynced_directory: rewritten.unsynced_directory,
    })
}

/// Whether the configuration sets any of `secrets`, including one the environment overrides: the
/// file exposes it all the same.
#[cfg(unix)]
fn holds_a_secret(secrets: &[GeneratedSecret<'_>], content: &str, file: &Path) -> bool {
    config_file::parse(file, content).is_ok_and(|document| {
        secrets.iter().any(|secret| {
            config_file::table(&document, secret.table, file)
                .ok()
                .flatten()
                .is_some_and(|table| is_present(table.get(secret.key)))
        })
    })
}

/// The product's template as the document of a new file: valid TOML, without a value for any of
/// `secrets`, every table on their paths a table.
fn parse_template(
    template: &str,
    secrets: &[GeneratedSecret<'_>],
) -> Result<DocumentMut, TemplateError> {
    let document = template
        .parse::<DocumentMut>()
        .map_err(|error| TemplateError::InvalidToml { span: error.span() })?;
    for secret in secrets {
        let mut table: &dyn toml_edit::TableLike = document.as_table();
        let mut found = true;
        for (depth, name) in secret.table.iter().enumerate() {
            let Some(item) = table.get(name) else {
                found = false;
                break;
            };
            table = item
                .as_table_like()
                .ok_or_else(|| TemplateError::NotATable {
                    name: secret.table[..=depth].join("."),
                })?;
        }
        if found && is_present(table.get(secret.key)) {
            return Err(TemplateError::SetsSecret {
                key: dotted(secret),
            });
        }
    }
    Ok(document)
}

/// What [`MissingSecrets`] wrote.
#[derive(Default)]
struct Applied {
    created: bool,
    written: Vec<String>,
}

/// The change [`ensure_generated_secrets`] writes: the secrets without an environment override
/// that are absent, and the template when there is no file.
struct MissingSecrets<'s, 'a, F> {
    secrets: &'s [GeneratedSecret<'a>],
    /// The document of a new file, checked by [`parse_template`].
    template: DocumentMut,
    env_sets_key: F,
}

impl<F: Fn(&[&str]) -> bool> MissingSecrets<'_, '_, F> {
    fn overridden(&self, secret: &GeneratedSecret<'_>) -> bool {
        (self.env_sets_key)(&key_path(secret))
    }

    fn to_write(&self) -> impl Iterator<Item = &GeneratedSecret<'_>> {
        self.secrets
            .iter()
            .filter(|secret| !self.overridden(secret))
    }
}

impl<F: Fn(&[&str]) -> bool> Rewrite for MissingSecrets<'_, '_, F> {
    type Error = GeneratedSecretsError;
    type Applied = Applied;

    fn needed(
        &self,
        document: Option<&DocumentMut>,
        file: &Path,
    ) -> Result<bool, GeneratedSecretsError> {
        let Some(document) = document else {
            return Ok(true);
        };
        for secret in self.to_write() {
            let table = config_file::table(document, secret.table, file)?;
            if !is_present(table.and_then(|table| table.get(secret.key))) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn apply(
        &self,
        document: Option<DocumentMut>,
        file: &Path,
    ) -> Result<(DocumentMut, Applied), GeneratedSecretsError> {
        let created = document.is_none();
        let mut document = match document {
            Some(document) => document,
            None => self.template.clone(),
        };
        let mut written = Vec::new();
        for secret in self.to_write() {
            let table = config_file::table_mut(&mut document, secret.table, file)?;
            if is_present(table.get(secret.key)) {
                continue;
            }
            let generated = value((secret.generate)());
            match table.get_mut(secret.key) {
                // An empty value counts as missing and is replaced where it
                // stands: the key and its comments stay, and the new value takes
                // over the old one's surrounding whitespace and trailing comment.
                Some(item) => {
                    let decor = item.as_value().map(|old| old.decor().clone());
                    *item = generated;
                    if let (Some(decor), Some(new)) = (decor, item.as_value_mut()) {
                        *new.decor_mut() = decor;
                    }
                }
                None => {
                    table.insert(secret.key, generated);
                }
            }
            written.push(dotted(secret));
        }
        Ok((document, Applied { created, written }))
    }
}

/// Whether a configured secret is set: present and not an empty string.
fn is_present(item: Option<&toml_edit::Item>) -> bool {
    item.is_some_and(|item| item.as_str() != Some(""))
}

/// The secret's key path: its tables, then the key.
fn key_path<'a>(secret: &GeneratedSecret<'a>) -> Vec<&'a str> {
    let mut path = secret.table.to_vec();
    path.push(secret.key);
    path
}

fn dotted(secret: &GeneratedSecret<'_>) -> String {
    key_path(secret).join(".")
}

#[cfg(test)]
mod tests;
