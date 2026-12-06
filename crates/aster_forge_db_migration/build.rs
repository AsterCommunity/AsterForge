//! Build script: refuse a build in which `aster_forge_db` compiles a database backend that this
//! crate does not (#293, RFC 0003 "Database backends").
//!
//! sea-orm-migration compiles its table probes per backend, from its own features, which this
//! crate's `sqlite`, `postgres` and `mysql` features enable. Migrations on a backend that
//! `aster_forge_db` connects to without them fail (sea-orm-migration's `get_current_schema` even
//! panics). This crate's backend features forward to `aster_forge_db`, so it never has more than
//! `aster_forge_db`; the opposite, a product selecting a backend on `aster_forge_db` alone, is
//! what this script refuses. `aster_forge_db` publishes its backends through its `links` metadata
//! (`cargo::metadata=backends=...`), which Cargo passes here as `DEP_ASTER_FORGE_DB_BACKENDS`.

use std::env;

const BACKENDS_ENV: &str = "DEP_ASTER_FORGE_DB_BACKENDS";

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed={BACKENDS_ENV}");

    // `aster_forge_db` always publishes the list, empty without a backend. Without it (an
    // override of its build script that omits it) nothing could be checked, so refuse.
    let Ok(compiled) = env::var(BACKENDS_ENV) else {
        println!(
            "cargo::error=aster_forge_db published no `backends` metadata ({BACKENDS_ENV} is \
             unset), so the database backends cannot be checked: an override of the \
             `links = \"aster_forge_db\"` build script must print \
             `cargo::metadata=backends=<comma-separated backends>`"
        );
        return;
    };
    for backend in compiled.split(',').filter(|backend| !backend.is_empty()) {
        let feature = format!("CARGO_FEATURE_{}", backend.to_uppercase());
        if env::var_os(feature).is_none() {
            println!(
                "cargo::error=aster_forge_db compiles the `{backend}` database backend but \
                 aster_forge_db_migration does not, so migrations on `{backend}` would fail: \
                 select the database backends on aster_forge_db_migration (enable its `{backend}` \
                 feature, which forwards to aster_forge_db) rather than on aster_forge_db; find \
                 the edge with `cargo tree -e features -i aster_forge_db`"
            );
        }
    }
}
