//! The startup check of [`Sessions::connect`](super::Sessions::connect): the database's tables as
//! the session store needs them, and every foreign key into the sessions and pending sign-in
//! tables cascading.

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm::{ConnectionTrait as _, DatabaseBackend, DatabaseConnection, DbErr, Statement};

use super::ForeignKeyAction;
use crate::accounts::ACCOUNTS_DOMAIN;
use crate::{PENDING_SIGN_INS_TABLE, SESSIONS_TABLE};

/// The verified connection and the process's clock: the account and session tables, checked as
/// every `ForgeStore` is.
pub(super) struct Tables {
    /// The verified connection.
    pub(super) db: DatabaseConnection,
    /// The `ForgeReady`'s clock.
    pub(super) clock: Clock,
}

impl ForgeStore for Tables {
    const DOMAIN: ReverseDns = ACCOUNTS_DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        crate::accounts::rows::tables()
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

/// A foreign key into the sessions table that does not delete with the session.
pub(super) struct NotCascading {
    /// The referencing table.
    pub(super) table: String,
    /// The constraint's name (`SQLite`: the referencing columns, its keys have no names).
    pub(super) constraint: String,
    /// Its delete action.
    pub(super) on_delete: ForeignKeyAction,
}

/// The tables products key their extras to.
const KEYED: [&str; 2] = [SESSIONS_TABLE, PENDING_SIGN_INS_TABLE];

/// The first foreign key into the sessions or pending sign-in table, in the database's catalog,
/// whose delete action is not `CASCADE`, if any.
pub(super) async fn not_cascading(db: &DatabaseConnection) -> Result<Option<NotCascading>, DbErr> {
    for table in KEYED {
        if let Some(key) = not_cascading_into(db, table).await? {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// The first foreign key into `table` whose delete action is not `CASCADE`, if any. A Forge
/// table's own keys point at the account table, never into these.
async fn not_cascading_into(
    db: &DatabaseConnection,
    table: &str,
) -> Result<Option<NotCascading>, DbErr> {
    let backend = db.get_database_backend();
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm \
                  adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    let query = match backend {
        DatabaseBackend::Postgres => Statement::from_sql_and_values(
            backend,
            "SELECT c.conrelid::regclass::text, c.conname::text, \
             CASE c.confdeltype WHEN 'c' THEN 'CASCADE' WHEN 'r' THEN 'RESTRICT' \
             WHEN 'a' THEN 'NO ACTION' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
             ELSE c.confdeltype::text END \
             FROM pg_constraint c WHERE c.contype = 'f' AND c.confrelid = to_regclass($1) \
             ORDER BY 1, 2",
            [table.into()],
        ),
        DatabaseBackend::MySql => Statement::from_sql_and_values(
            backend,
            "SELECT TABLE_NAME, CONSTRAINT_NAME, DELETE_RULE \
             FROM information_schema.REFERENTIAL_CONSTRAINTS \
             WHERE CONSTRAINT_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME = ? \
             ORDER BY TABLE_NAME, CONSTRAINT_NAME",
            [table.into()],
        ),
        _ => Statement::from_sql_and_values(
            backend,
            "SELECT m.name, group_concat(f.\"from\"), max(f.on_delete) \
             FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
             WHERE m.type = 'table' AND f.\"table\" = ? COLLATE NOCASE \
             GROUP BY m.name, f.id ORDER BY m.name, f.id",
            [table.into()],
        ),
    };
    for row in db.query_all_raw(query).await? {
        let action: String = row.try_get_by_index(2)?;
        let on_delete = match action.to_ascii_uppercase().as_str() {
            "CASCADE" => continue,
            "RESTRICT" => ForeignKeyAction::Restrict,
            "NO ACTION" => ForeignKeyAction::NoAction,
            "SET NULL" => ForeignKeyAction::SetNull,
            "SET DEFAULT" => ForeignKeyAction::SetDefault,
            _ => {
                return Err(DbErr::Custom(
                    "a foreign key into a session table has a delete action no backend names"
                        .to_owned(),
                ));
            }
        };
        return Ok(Some(NotCascading {
            table: row.try_get_by_index(0)?,
            constraint: row.try_get_by_index(1)?,
            on_delete,
        }));
    }
    Ok(None)
}
