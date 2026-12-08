//! The `[logging]` keys products had before `aster_forge_logging::LoggingConfig`.

use toml_edit::{ArrayOfTables, Item, Table, TableLike, value};

use super::{ConfigMigration, SectionTransform, TransformRefusal};

/// Replaces the `[logging]` keys `format`, `file`, `enable_rotation` and `max_backups`, which
/// `AsterDrive` and `AsterYggdrasil` wrote before they adopted `aster_forge_logging`, with one
/// `[[logging.outputs]]` entry. `level` stays as it is.
///
/// | Old | New |
/// | --- | --- |
/// | no `file`, or `file = ""` | `kind = "console"` |
/// | `file = "<path>"` | `kind = "file"`, `path = "<path>"` (the old shape wrote only to the file) |
/// | `format = "text"` / `"json"` (default `text`) | the output's `format` |
/// | `enable_rotation = true` (default) / `false` | `rotation = "daily"` / `"never"` |
/// | `max_backups = n` (n ≥ 1) | `retention = n`, with rotation only (the default, 5, is the same) |
///
/// Refused, for a manual edit: a section that also has `outputs`, a value of the wrong type, a
/// `format` other than `text` or `json`, and `max_backups = 0`, which has no equivalent.
// TODO(1.0): the [logging] shape of AsterDrive and AsterYggdrasil before aster_forge_logging;
// remove when every supported upgrade starts from a product release that writes
// [[logging.outputs]] (#399).
pub const LEGACY_LOGGING_OUTPUTS: ConfigMigration<'static> =
    ConfigMigration::Transform(SectionTransform {
        table: &["logging"],
        keys: &["format", "file", "enable_rotation", "max_backups"],
        replacement: "[[logging.outputs]]",
        transform: &reshape,
    });

fn reshape(section: &mut dyn TableLike) -> Result<(), TransformRefusal> {
    if section.contains_key("outputs") {
        return Err(TransformRefusal::new(
            "outputs",
            "the section also sets the old keys; keep outputs and delete format, file, \
             enable_rotation and max_backups",
        ));
    }
    let format = match section.get("format") {
        None => "text",
        Some(item) => match item.as_str() {
            Some(format @ ("text" | "json")) => format,
            _ => {
                return Err(TransformRefusal::new(
                    "format",
                    "must be \"text\" or \"json\"",
                ));
            }
        },
    };
    let file = match section.get("file") {
        None => None,
        Some(item) => match item.as_str() {
            Some("") => None,
            Some(path) => Some(path.to_owned()),
            None => return Err(TransformRefusal::new("file", "must be a string")),
        },
    };
    let rotate = match section.get("enable_rotation") {
        None => true,
        Some(item) => item
            .as_bool()
            .ok_or_else(|| TransformRefusal::new("enable_rotation", "must be true or false"))?,
    };
    let retention = match section.get("max_backups") {
        None => None,
        Some(item) => match item.as_integer() {
            Some(count) if count >= 1 => Some(count),
            Some(_) => {
                return Err(TransformRefusal::new(
                    "max_backups",
                    "must be at least 1; set retention on a file output by hand",
                ));
            }
            None => return Err(TransformRefusal::new("max_backups", "must be an integer")),
        },
    };

    let mut output = Table::new();
    match file {
        None => {
            output.insert("kind", value("console"));
            output.insert("format", value(format));
        }
        Some(path) => {
            output.insert("kind", value("file"));
            output.insert("path", value(path));
            output.insert("format", value(format));
            output.insert("rotation", value(if rotate { "daily" } else { "never" }));
            if let (true, Some(retention)) = (rotate, retention) {
                output.insert("retention", value(retention));
            }
        }
    }
    for key in ["format", "file", "enable_rotation", "max_backups"] {
        section.remove(key);
    }
    let mut outputs = ArrayOfTables::new();
    outputs.push(output);
    section.insert("outputs", Item::ArrayOfTables(outputs));
    Ok(())
}
