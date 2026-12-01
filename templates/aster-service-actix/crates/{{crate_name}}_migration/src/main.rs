//! Migration CLI. `up` (or no subcommand) runs through the same cross-process lock and Forge
//! verification as service startup; other subcommands are `SeaORM`'s CLI for local development.

use sea_orm_migration::cli;
use sea_orm_migration::sea_orm::Database;
use {{crate_name}}_migration::Migrator;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let locked_up = matches!(args.next().as_deref(), None | Some("up")) && args.next().is_none();
    if locked_up {
        let url = std::env::var("DATABASE_URL")
            .map_err(|_| "DATABASE_URL must name the database to migrate")?;
        let db = Database::connect(&url).await?;
        {{crate_name}}_migration::run(&db).await?;
        db.close().await?;
        return Ok(());
    }
    cli::run_cli(Migrator).await;
    Ok(())
}
