//! Migration CLI.
//!
//! Every form of `up` (including no subcommand) runs through the same cross-process migration
//! lock and Forge verification as service startup. `up -n` is refused: the locked runner applies
//! every pending migration. For `up`, the database URL and schema come from `-u/--database-url`
//! and `-s/--database-schema`, or the exported `DATABASE_URL` and `DATABASE_SCHEMA`; no `.env`
//! file is read. Other subcommands (`status`, and the local-development `down`, `fresh`,
//! `refresh`, `reset`) go to `SeaORM`'s CLI unchanged, which also reads a `.env` file.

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
