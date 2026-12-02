//! Build script: exports `ASTER_FORGE_DB_MIGRATION_SOURCE_FINGERPRINT`, a hash of this build's
//! sources and enabled features (the table features decide what `forge_migrations()` contains),
//! for [`forge_schema_fingerprint`](crate::forge_schema_fingerprint).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const SOURCE_FINGERPRINT_ENV: &str = "ASTER_FORGE_DB_MIGRATION_SOURCE_FINGERPRINT";

fn main() {
    // An explicit `rerun-if` list replaces Cargo's default; a different feature set is already a
    // separate build-script run.
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src");
    match source_fingerprint() {
        Ok(fingerprint) => {
            println!("cargo::rustc-env={SOURCE_FINGERPRINT_ENV}={fingerprint}");
        }
        Err(error) => {
            println!(
                "cargo::error=cannot fingerprint the aster_forge_db_migration sources: {error}"
            );
        }
    }
}

/// Hashes every file under `src/` (relative path and bytes, in path order) and the enabled
/// features of this build with FNV-1a-64, stable across toolchains and platforms.
fn source_fingerprint() -> std::io::Result<String> {
    fn collect(directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                collect(&path, files)?;
            } else {
                files.push(path);
            }
        }
        Ok(())
    }
    fn write(hash: &mut u64, bytes: impl IntoIterator<Item = u8>) {
        for byte in bytes.into_iter().chain([0xff]) {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::other("CARGO_MANIFEST_DIR is not set"))?;
    let root = manifest_dir.join("src");
    let mut files = Vec::new();
    collect(&root, &mut files)?;
    let mut relative: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|file| {
            let name = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            (name, file)
        })
        .collect();
    relative.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, file) in relative {
        write(&mut hash, name.bytes());
        write(&mut hash, fs::read(file)?);
    }
    // Keys only: a non-UTF-8 value of an unrelated variable must not abort the build.
    let mut features: Vec<String> = env::vars_os()
        .filter_map(|(key, _)| {
            key.to_str()?
                .strip_prefix("CARGO_FEATURE_")
                .map(str::to_owned)
        })
        .collect();
    features.sort();
    for feature in features {
        write(&mut hash, feature.bytes());
    }
    Ok(format!("{hash:016x}"))
}
