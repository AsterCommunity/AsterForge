//! Migration CLI.
//!
//! Every form of `up` (including no subcommand) runs through the same cross-process migration
//! lock and Forge verification as service startup. `up -n` is refused: the locked runner applies
//! every pending migration. Other subcommands (`status`, and the local-development `down`,
//! `fresh`, `refresh`, `reset`) go to `SeaORM`'s CLI. The database URL and schema come from
//! `-u/--database-url` and `-s/--database-schema`, or the exported `DATABASE_URL` and
//! `DATABASE_SCHEMA`; no `.env` file is read.

use sea_orm_migration::cli;
use sea_orm_migration::sea_orm::{ConnectOptions, Database};

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// `up` through the migration lock.
    LockedUp {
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
        let mut value = |name: &str| {
            tokens
                .next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match token {
            "-h" | "--help" | "-V" | "--version" => return Ok(Command::SeaOrm),
            "-v" | "--verbose" => {}
            "-u" | "--database-url" => url = Some(value(token)?),
            "-s" | "--database-schema" => schema = Some(value(token)?),
            _ if token.starts_with("--database-url=") => {
                url = Some(token["--database-url=".len()..].to_owned());
            }
            _ if token.starts_with("--database-schema=") => {
                schema = Some(token["--database-schema=".len()..].to_owned());
            }
            _ if subcommand.is_none() && !token.starts_with('-') => subcommand = Some(token),
            _ => rest.push(token),
        }
    }
    match subcommand {
        None | Some("up") if rest.is_empty() => Ok(Command::LockedUp { url, schema }),
        None | Some("up") => Err(format!(
            "`up` applies every pending migration under the migration lock; unsupported \
             arguments: {}",
            rest.join(" ")
        )),
        Some(_) => Ok(Command::SeaOrm),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Command::LockedUp { url, schema } = parse(&args)? else {
        cli::run_cli({{crate_name}}_migration::Migrator).await;
        return Ok(());
    };
    let url = url
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .ok_or("export DATABASE_URL (or pass -u) to name the database to migrate")?;
    let mut options = ConnectOptions::new(url);
    // The locked runner and the Forge verification reuse these options, so both see the schema.
    if let Some(schema) = schema.or_else(|| std::env::var("DATABASE_SCHEMA").ok()) {
        options.set_schema_search_path(schema);
    }
    let db = Database::connect(options).await?;
    {{crate_name}}_migration::run(&db).await?;
    db.close().await?;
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
    }

    #[test]
    fn partial_or_unknown_up_options_are_refused() {
        for line in ["up -n 1", "up --num 2", "up --unknown", "up extra"] {
            assert!(parse(&args(line)).is_err(), "{line:?}");
        }
        assert!(parse(&args("up -u")).is_err(), "missing value");
    }

    #[test]
    fn other_subcommands_and_help_go_to_seaorm() {
        for line in [
            "status",
            "down -n 2",
            "fresh",
            "-u x status",
            "up --help",
            "-h",
        ] {
            assert_eq!(parse(&args(line)), Ok(Command::SeaOrm), "{line:?}");
        }
    }
}
