//! Migration CLI.
//!
//! Every form of `up` (including no subcommand) runs through the same path as service startup:
//! the Forge migrations, then this service's, under one cross-process migration lock, then the
//! Forge verification (the history under the lock, the tables after the commit and unlock).
//! `up -n` is refused: the locked runner applies every pending migration.
//! `status` lists both histories: the Forge migrations (`aster_forge_migrations`) and this
//! service's (`seaql_migrations`). For `up` and `status`, the database URL and schema come from
//! `-u/--database-url` and `-s/--database-schema`, or the exported `DATABASE_URL` and
//! `DATABASE_SCHEMA`; no `.env` file is read. The local-development `down`, `fresh`, `refresh`
//! and `reset` go to `SeaORM`'s CLI unchanged (it also reads a `.env` file) and act on this
//! service's migrations only; `fresh` drops every table, including Forge's, so follow it with
//! `up`.
//!
//! Unlike the service entrypoint, which logs operator errors to stderr, this CLI's stdout is
//! the operator's status output (`status`); keep `println!` here and do not copy it
//! into Forge crates, where `print_stdout` is denied. `up` prints nothing on success; its
//! failures go to `main`'s error return.

use std::sync::Arc;

use aster_forge_db::clock::Clock;
use aster_forge_db_migration::{FORGE_MIGRATION_TABLE, ForgeHistory, inspect_forge_history};
use aster_forge_utils::time::SystemClock;
use sea_orm_migration::MigratorTrait;
use sea_orm_migration::cli;
use sea_orm_migration::sea_orm::{ConnectOptions, Database, DatabaseConnection};

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// `up` through the migration lock.
    LockedUp {
        url: Option<String>,
        schema: Option<String>,
    },
    /// `status` of both histories.
    Status {
        url: Option<String>,
        schema: Option<String>,
    },
    /// Anything else, handed to `SeaORM`'s CLI unchanged.
    SeaOrm,
}

fn parse(args: &[String]) -> Result<Command, String> {
    let mut url = None;
    let mut schema = None;
    let mut subcommand = None;
    let mut rest = Vec::new();
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let token = token.as_str();
        // A separate value must not be another option (`up -s --help` is not schema `--help`).
        let mut value = |name: &str| match tokens.next() {
            Some(value) if !value.starts_with('-') => Ok(value.clone()),
            _ => Err(format!("{name} needs a value")),
        };
        match token {
            "-h" | "--help" | "-V" | "--version" => return Ok(Command::SeaOrm),
            "-v" | "--verbose" => {}
            "-u" | "--database-url" => url = Some(value(token)?),
            "-s" | "--database-schema" => schema = Some(value(token)?),
            _ => {
                // Attached values, as clap accepts them: `--database-url=…`, `-u=…`, `-u…`.
                if let Some(attached) = attached_value(token, "--database-url", "-u") {
                    url = Some(attached.to_owned());
                } else if let Some(attached) = attached_value(token, "--database-schema", "-s") {
                    schema = Some(attached.to_owned());
                } else if subcommand.is_none() && !token.starts_with('-') {
                    subcommand = Some(token);
                } else {
                    rest.push(token);
                }
            }
        }
    }
    match subcommand {
        None | Some("up") if rest.is_empty() => Ok(Command::LockedUp { url, schema }),
        None | Some("up") => Err(format!(
            "`up` applies every pending migration under the migration lock; unsupported \
             arguments: {}",
            rest.join(" ")
        )),
        Some("status") if rest.is_empty() => Ok(Command::Status { url, schema }),
        Some("status") => Err(format!(
            "`status` lists both histories and takes only -u and -s; unsupported arguments: {}",
            rest.join(" ")
        )),
        Some(_) => Ok(Command::SeaOrm),
    }
}

/// The value attached to `--long=value`, `-s=value` or `-svalue`, if `token` is one of those.
fn attached_value<'a>(token: &'a str, long: &str, short: &str) -> Option<&'a str> {
    token
        .strip_prefix(long)
        .and_then(|rest| rest.strip_prefix('='))
        .or_else(|| {
            token
                .strip_prefix(short)
                .map(|rest| rest.strip_prefix('=').unwrap_or(rest))
        })
        .filter(|value| !value.is_empty())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args)? {
        Command::LockedUp { url, schema } => {
            let db = connect(url, schema).await?;
            {{crate_name}}_migration::run(&db, Clock::new(Arc::new(SystemClock))).await?;
            db.close().await?;
        }
        Command::Status { url, schema } => {
            let db = connect(url, schema).await?;
            print_forge_status(&db).await?;
            print_status::<{{crate_name}}_migration::Migrator>(&db, "seaql_migrations")
                .await?;
            db.close().await?;
        }
        Command::SeaOrm => cli::run_cli({{crate_name}}_migration::Migrator).await,
    }
    Ok(())
}

async fn connect(
    url: Option<String>,
    schema: Option<String>,
) -> Result<DatabaseConnection, Box<dyn std::error::Error>> {
    let url = url
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .ok_or("export DATABASE_URL (or pass -u) to name the database")?;
    let mut options = ConnectOptions::new(url);
    // The locked runner and the Forge verification reuse these options, so both see the schema.
    if let Some(schema) = schema.or_else(|| std::env::var("DATABASE_SCHEMA").ok()) {
        options.set_schema_search_path(schema);
    }
    Ok(Database::connect(options).await?)
}

/// Prints the Forge history of the extended sets without creating its table.
async fn print_forge_status(db: &DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    println!("{FORGE_MIGRATION_TABLE}:");
    match inspect_forge_history(db, &{{crate_name}}_migration::forge_migrations()).await? {
        ForgeHistory::Empty => println!("  no Forge migration has run"),
        ForgeHistory::Current { pending } if pending.is_empty() => {
            println!("  every Forge migration is applied");
        }
        ForgeHistory::Current { pending } => {
            for name in pending {
                println!("  Pending {name}");
            }
        }
    }
    Ok(())
}

/// Prints one history without creating its table.
async fn print_status<M: MigratorTrait>(
    db: &DatabaseConnection,
    table: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("{table}:");
    for migration in M::get_migration_with_status_read_only(db).await? {
        println!("  {} {}", migration.status(), migration.name());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Command, parse};

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn locked(url: Option<&str>, schema: Option<&str>) -> Command {
        Command::LockedUp {
            url: url.map(str::to_owned),
            schema: schema.map(str::to_owned),
        }
    }

    #[test]
    fn every_form_of_up_takes_the_lock() {
        for line in ["", "up", "up -v", "up --verbose", "-v up", "--verbose"] {
            assert_eq!(parse(&args(line)), Ok(locked(None, None)), "{line:?}");
        }
        assert_eq!(
            parse(&args("-u postgres://db up -s app")),
            Ok(locked(Some("postgres://db"), Some("app")))
        );
        assert_eq!(
            parse(&args("up --database-url=mysql://db --database-schema=app")),
            Ok(locked(Some("mysql://db"), Some("app")))
        );
        assert_eq!(
            parse(&args("up -u=sqlite://dev.db -sapp")),
            Ok(locked(Some("sqlite://dev.db"), Some("app")))
        );
        assert_eq!(
            parse(&args("up -usqlite://dev.db -s=app")),
            Ok(locked(Some("sqlite://dev.db"), Some("app")))
        );
        assert_eq!(parse(&args("up -s app")), Ok(locked(None, Some("app"))));
    }

    #[test]
    fn partial_or_unknown_up_options_are_refused() {
        for line in ["up -n 1", "up --num 2", "up --unknown", "up extra"] {
            assert!(parse(&args(line)).is_err(), "{line:?}");
        }
        assert!(parse(&args("up -u")).is_err(), "missing value");
        assert!(
            parse(&args("up -s --help")).is_err(),
            "an option is not a value"
        );
        assert!(
            parse(&args("-u -v up")).is_err(),
            "an option is not a value"
        );
    }

    #[test]
    fn status_covers_both_histories() {
        assert_eq!(
            parse(&args("status")),
            Ok(Command::Status {
                url: None,
                schema: None
            })
        );
        assert_eq!(
            parse(&args("-u x status -s app")),
            Ok(Command::Status {
                url: Some("x".to_owned()),
                schema: Some("app".to_owned())
            })
        );
    }

    #[test]
    fn status_refuses_other_arguments() {
        assert!(parse(&args("status --extra")).is_err());
    }

    #[test]
    fn other_subcommands_and_help_go_to_seaorm() {
        for line in ["down -n 2", "fresh", "status --help", "up --help", "-h"] {
            assert_eq!(parse(&args(line)), Ok(Command::SeaOrm), "{line:?}");
        }
    }
}
