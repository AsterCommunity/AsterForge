//! The two halves of every Forge table agree, on every backend:
//!
//! 1. **Schema equals entity.** An empty database migrated by [`ForgeMigrator`] is introspected
//!    (columns with normalized types, nullability and defaults, primary key, unique keys, named
//!    indexes) and compared with the same introspection of a database whose tables come from the
//!    current entities (`Schema::create_table_from_entity`) plus the declared index set below.
//!    Changing an entity without a new migration entry, or the reverse, fails here.
//! 2. **Facade round trip.** One row per table, written through the public store with every field
//!    populated and edge values (microsecond timestamps, maximum lengths, ids that differ only in
//!    case), reads back equal, field by field.
//!
//! `SQLite` always runs; `PostgreSQL` and `MySQL` use the shared test services (`MySQL` in CI).

mod common;

use std::collections::{BTreeMap, BTreeSet};

use aster_forge_config::{ConfigRegistry, ConfigVisibility};
use aster_forge_db::schema;
use aster_forge_db::system_config::SystemConfigUpsert;
use aster_forge_db::{
    AuditLogCreate, AuditLogDbStore, MailOutboxCreate, MailOutboxDbStore, RuntimeLeaseDbStore,
    ScheduledTaskDbStore, SystemConfigDbStore,
};
use aster_forge_db_migration::ForgeMigrator;
use aster_forge_mail::{MailTemplateCode, StoredMailPayload};
use aster_forge_runtime::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseStore};
use aster_forge_tasks::ScheduledTaskCatalogEntry;
use chrono::{DateTime, TimeZone, Utc};
use common::TestDatabase;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, EntityTrait, Schema, Statement,
};

/// One column as the catalog describes it, normalized across backends.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Column {
    kind: String,
    nullable: bool,
    default: Option<String>,
    auto_increment: bool,
}

/// One table as the catalog describes it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Shape {
    columns: BTreeMap<String, Column>,
    primary_key: Vec<String>,
    /// Unique column sets other than the primary key, whatever their index or constraint name.
    unique: BTreeSet<Vec<String>>,
    /// Indexes by name (primary key and unnamed constraint indexes excluded): unique, columns.
    named_indexes: BTreeMap<String, (bool, Vec<String>)>,
}

/// The declared index set of each table: what the entities cannot express. Unique keys the
/// entity declares (`#[sea_orm(unique)]`) are compared through `Shape::unique` instead.
fn declared_indexes(table: &str) -> Vec<(&'static str, bool, Vec<&'static str>)> {
    use schema::{audit_logs as audit, mail_outbox as mail, scheduled_tasks as tasks};
    match table {
        schema::scheduled_tasks::TABLE => vec![
            (
                tasks::NAMESPACE_NAME_UNIQUE_INDEX,
                true,
                vec![tasks::NAMESPACE, tasks::NAME],
            ),
            (tasks::NEXT_RUN_INDEX, false, vec![tasks::NEXT_RUN_AT]),
        ],
        schema::mail_outbox::TABLE => vec![
            (
                mail::DUE_INDEX,
                false,
                vec![mail::STATUS, mail::NEXT_ATTEMPT_AT, mail::CREATED_AT],
            ),
            (
                mail::PROCESSING_INDEX,
                false,
                vec![mail::STATUS, mail::PROCESSING_STARTED_AT, mail::CREATED_AT],
            ),
            (mail::SENT_AT_INDEX, false, vec![mail::SENT_AT]),
        ],
        schema::audit_logs::TABLE => vec![
            (audit::CREATED_AT_INDEX, false, vec![audit::CREATED_AT]),
            (audit::ACTION_INDEX, false, vec![audit::ACTION]),
            (audit::USER_ID_INDEX, false, vec![audit::USER_ID]),
            (
                audit::ACTION_CREATED_USER_INDEX,
                false,
                vec![audit::ACTION, audit::CREATED_AT, audit::USER_ID],
            ),
            (
                audit::CREATED_ID_INDEX,
                false,
                vec![audit::CREATED_AT, audit::ID],
            ),
            (
                audit::USER_CREATED_ID_INDEX,
                false,
                vec![audit::USER_ID, audit::CREATED_AT, audit::ID],
            ),
            (
                audit::ACTION_CREATED_ID_INDEX,
                false,
                vec![audit::ACTION, audit::CREATED_AT, audit::ID],
            ),
            (
                audit::ENTITY_TYPE_CREATED_ID_INDEX,
                false,
                vec![audit::ENTITY_TYPE, audit::CREATED_AT, audit::ID],
            ),
        ],
        schema::system_config::TABLE => vec![(
            schema::system_config::KEY_UNIQUE_INDEX,
            true,
            vec![schema::system_config::KEY],
        )],
        schema::verification_tokens::TABLE => {
            use schema::verification_tokens as tokens;
            vec![
                (tokens::TOKEN_HASH_INDEX, false, vec![tokens::TOKEN_HASH]),
                (tokens::EXPIRES_AT_INDEX, false, vec![tokens::EXPIRES_AT]),
            ]
        }
        schema::verification_cooldowns::TABLE => {
            use schema::verification_cooldowns as cooldowns;
            vec![(
                cooldowns::AVAILABLE_AT_INDEX,
                false,
                vec![cooldowns::AVAILABLE_AT],
            )]
        }
        schema::external_auth_login_flows::TABLE => {
            use schema::external_auth_login_flows as login;
            vec![(login::EXPIRES_AT_INDEX, false, vec![login::EXPIRES_AT])]
        }
        schema::external_auth_pending_flows::TABLE => {
            use schema::external_auth_pending_flows as pending;
            vec![(pending::EXPIRES_AT_INDEX, false, vec![pending::EXPIRES_AT])]
        }
        schema::external_auth_identities::TABLE => {
            use schema::external_auth_identities as identities;
            vec![(identities::ACCOUNT_INDEX, false, vec![identities::ACCOUNT])]
        }
        _ => Vec::new(),
    }
}

/// Every Forge table, with its entity's create statement.
fn entity_tables(backend: DatabaseBackend) -> Vec<(&'static str, TableCreateStatement)> {
    let schema_builder = Schema::new(backend);
    vec![
        (
            schema::runtime_leases::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::runtime_lease::Entity),
        ),
        (
            schema::scheduled_tasks::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::scheduled_task::Entity),
        ),
        (
            schema::mail_outbox::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::mail_outbox::Entity),
        ),
        (
            schema::audit_logs::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::audit_log::Entity),
        ),
        (
            schema::system_config::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::system_config::Entity),
        ),
        (
            schema::verification_tokens::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::verification::token::Entity),
        ),
        (
            schema::verification_cooldowns::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::verification::cooldown::Entity),
        ),
        (
            schema::external_auth_login_flows::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::external_auth::login::Entity),
        ),
        (
            schema::external_auth_pending_flows::TABLE,
            schema_builder.create_table_from_entity(aster_forge_db::external_auth::pending::Entity),
        ),
        (
            schema::external_auth_identities::TABLE,
            schema_builder
                .create_table_from_entity(aster_forge_db::external_auth::identity::Entity),
        ),
    ]
}

async fn rows(
    db: &DatabaseConnection,
    sql: &str,
    table: &str,
) -> Vec<sea_orm_migration::sea_orm::QueryResult> {
    db.query_all_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        sql,
        [table.into()],
    ))
    .await
    .unwrap_or_else(|error| panic!("catalog query ({sql}): {error}"))
}

fn text(row: &sea_orm_migration::sea_orm::QueryResult, index: usize) -> Option<String> {
    row.try_get_by_index::<Option<String>>(index)
        .unwrap_or_else(|error| panic!("catalog column {index}: {error}"))
}

/// Normalizes a type name: lower case, `MySQL`'s `tinyint(1)` is a boolean, `int` and `int4` are
/// `integer`. One timestamp pair is allowlisted, on `MySQL` only: the migrations' `datetime(6)`
/// (microseconds and the full date range) and the entity's `DateTimeUtc`, which maps to plain
/// `timestamp`; the round trip below checks the precision. Any other spelling or precision
/// (`datetime(0)`, `timestamp(6)`, which ends in 2038) is kept, and so is `PostgreSQL`'s
/// `timestamp with time zone` against `timestamp without time zone`.
fn kind(backend: DatabaseBackend, raw: &str) -> String {
    let raw = raw.trim().to_ascii_lowercase();
    match raw.as_str() {
        "tinyint(1)" | "bool" | "boolean" => "boolean".to_owned(),
        "int" | "int4" | "integer" => "integer".to_owned(),
        "int8" | "bigint" => "bigint".to_owned(),
        "datetime(6)" | "timestamp" if backend == DatabaseBackend::MySql => "timestamp".to_owned(),
        value => value
            .replace("character varying", "varchar")
            .replace(' ', ""),
    }
}

/// Normalizes a default: no casts, no quotes, booleans as `true`/`false`.
fn default(raw: Option<String>, kind: &str) -> Option<String> {
    let raw = raw?;
    if raw.eq_ignore_ascii_case("null") || raw.starts_with("nextval(") {
        return None;
    }
    let value = raw
        .split("::")
        .next()
        .unwrap_or(&raw)
        .trim()
        .trim_matches('\'')
        .to_owned();
    Some(if kind == "boolean" {
        match value.to_ascii_lowercase().as_str() {
            "0" | "false" | "f" => "false".to_owned(),
            "1" | "true" | "t" => "true".to_owned(),
            other => other.to_owned(),
        }
    } else {
        value
    })
}

async fn introspect(db: &DatabaseConnection, table: &str) -> Shape {
    match db.get_database_backend() {
        DatabaseBackend::Postgres => introspect_postgres(db, table).await,
        DatabaseBackend::MySql => introspect_mysql(db, table).await,
        _ => introspect_sqlite(db, table).await,
    }
}

async fn introspect_postgres(db: &DatabaseConnection, table: &str) -> Shape {
    let mut shape = Shape::default();
    for row in rows(
        db,
        "SELECT column_name::text, data_type::text, \
         CAST(character_maximum_length AS TEXT), is_nullable::text, column_default::text, \
         is_identity::text FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = $1",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let mut raw = text(&row, 1).unwrap_or_default();
        // The catalog's type name keeps `character` (padded) apart from `character varying`.
        if let Some(length) = text(&row, 2) {
            raw = match raw.as_str() {
                "character varying" => format!("varchar({length})"),
                "character" => format!("char({length})"),
                other => format!("{other}({length})"),
            };
        }
        let kind = kind(DatabaseBackend::Postgres, &raw);
        let raw_default = text(&row, 4);
        let auto_increment = text(&row, 5).as_deref() == Some("YES")
            || raw_default
                .as_deref()
                .is_some_and(|value| value.starts_with("nextval("));
        shape.columns.insert(
            name,
            Column {
                default: default(raw_default, &kind),
                nullable: text(&row, 3).as_deref() == Some("YES"),
                kind,
                auto_increment,
            },
        );
    }
    for row in rows(
        db,
        "SELECT i.relname::text, CAST(ix.indisunique AS TEXT), CAST(ix.indisprimary AS TEXT), \
         CAST(c.contype AS TEXT), array_to_string(array_agg(a.attname::text ORDER BY k.n), ',') \
         FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS k(attnum, n) ON true \
         JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum \
         LEFT JOIN pg_constraint c ON c.conindid = ix.indexrelid \
         WHERE ix.indrelid = to_regclass($1) \
         GROUP BY i.relname, ix.indisunique, ix.indisprimary, c.contype",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let unique = text(&row, 1).as_deref() == Some("true");
        let primary = text(&row, 2).as_deref() == Some("true");
        let constraint = text(&row, 3).is_some();
        let columns: Vec<String> = text(&row, 4)
            .unwrap_or_default()
            .split(',')
            .map(str::to_owned)
            .collect();
        record_index(&mut shape, &name, unique, primary, constraint, columns);
    }
    shape
}

async fn introspect_mysql(db: &DatabaseConnection, table: &str) -> Shape {
    let mut shape = Shape::default();
    for row in rows(
        db,
        "SELECT column_name, CAST(column_type AS CHAR), is_nullable, column_default, extra \
         FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ?",
        table,
    )
    .await
    {
        let kind = kind(DatabaseBackend::MySql, &text(&row, 1).unwrap_or_default());
        shape.columns.insert(
            text(&row, 0).unwrap_or_default(),
            Column {
                default: default(text(&row, 3), &kind),
                nullable: text(&row, 2).as_deref() == Some("YES"),
                auto_increment: text(&row, 4).is_some_and(|extra| extra.contains("auto_increment")),
                kind,
            },
        );
    }
    let mut indexes: BTreeMap<String, (bool, Vec<(i64, String)>)> = BTreeMap::new();
    for row in rows(
        db,
        "SELECT index_name, CAST(non_unique AS CHAR), column_name, CAST(seq_in_index AS CHAR) \
         FROM information_schema.statistics WHERE table_schema = DATABASE() AND table_name = ?",
        table,
    )
    .await
    {
        let entry = indexes
            .entry(text(&row, 0).unwrap_or_default())
            .or_insert((text(&row, 1).as_deref() == Some("0"), Vec::new()));
        entry.1.push((
            text(&row, 3).and_then(|seq| seq.parse().ok()).unwrap_or(0),
            text(&row, 2).unwrap_or_default(),
        ));
    }
    for (name, (unique, mut columns)) in indexes {
        columns.sort();
        let columns = columns.into_iter().map(|(_, column)| column).collect();
        let primary = name == "PRIMARY";
        // A unique column constraint gets an index named after the column.
        let constraint = unique && !primary && !name.starts_with("idx_");
        record_index(&mut shape, &name, unique, primary, constraint, columns);
    }
    shape
}

async fn introspect_sqlite(db: &DatabaseConnection, table: &str) -> Shape {
    let mut shape = Shape::default();
    let create_sql: String = rows(
        db,
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
        table,
    )
    .await
    .first()
    .and_then(|row| text(row, 0))
    .unwrap_or_default();
    let mut primary_key = Vec::new();
    for row in rows(
        db,
        "SELECT name, type, CAST(\"notnull\" AS TEXT), dflt_value, CAST(pk AS TEXT) \
         FROM pragma_table_info(?)",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let kind = kind(DatabaseBackend::Sqlite, &text(&row, 1).unwrap_or_default());
        let primary = text(&row, 4).as_deref() != Some("0");
        if primary {
            primary_key.push(name.clone());
        }
        shape.columns.insert(
            name,
            Column {
                default: default(text(&row, 3), &kind),
                nullable: text(&row, 2).as_deref() == Some("0"),
                auto_increment: primary
                    && create_sql.to_ascii_uppercase().contains("AUTOINCREMENT"),
                kind,
            },
        );
    }
    shape.primary_key = primary_key;
    for row in rows(
        db,
        "SELECT name, CAST(\"unique\" AS TEXT), origin FROM pragma_index_list(?)",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let origin = text(&row, 2).unwrap_or_default();
        let columns: Vec<String> = rows(
            db,
            "SELECT name FROM pragma_index_info(?) ORDER BY seqno",
            &name,
        )
        .await
        .iter()
        .map(|column| text(column, 0).unwrap_or_default())
        .collect();
        record_index(
            &mut shape,
            &name,
            text(&row, 1).as_deref() == Some("1"),
            origin == "pk",
            origin == "u",
            columns,
        );
    }
    shape
}

fn record_index(
    shape: &mut Shape,
    name: &str,
    unique: bool,
    primary: bool,
    constraint: bool,
    columns: Vec<String>,
) {
    if primary {
        if shape.primary_key.is_empty() {
            shape.primary_key = columns;
        }
        return;
    }
    if unique {
        shape.unique.insert(columns.clone());
    }
    if !constraint {
        shape
            .named_indexes
            .insert(name.to_owned(), (unique, columns));
    }
}

/// Test 1 on one backend: `migrated` holds the Forge migrations, `expected` gets the entity
/// tables and the declared indexes.
async fn schema_equals_entities(migrated: &DatabaseConnection, expected: &DatabaseConnection) {
    ForgeMigrator::up(migrated, None)
        .await
        .expect("Forge migrations");
    let backend = expected.get_database_backend();
    for (table, create) in entity_tables(backend) {
        expected.execute(&create).await.expect("entity table");
        for (name, unique, columns) in declared_indexes(table) {
            let mut index = Index::create();
            index.name(name).table(Alias::new(table));
            for column in &columns {
                index.col(Alias::new(*column));
            }
            if unique {
                index.unique();
            }
            expected.execute(&index).await.expect("declared index");
        }
    }
    for (table, _) in entity_tables(backend) {
        let actual = introspect(migrated, table).await;
        let mut wanted = introspect(expected, table).await;
        assert!(!actual.columns.is_empty(), "{table} was migrated");
        // The entity declares a unique key as a column constraint; the migration as a named
        // unique index. The unique column sets are compared either way; the names come from the
        // declared set.
        wanted.named_indexes = declared_indexes(table)
            .into_iter()
            .map(|(name, unique, columns)| {
                (
                    name.to_owned(),
                    (unique, columns.into_iter().map(str::to_owned).collect()),
                )
            })
            .collect();
        assert_eq!(
            actual.columns, wanted.columns,
            "{table} columns ({backend:?})"
        );
        assert_eq!(
            actual.primary_key, wanted.primary_key,
            "{table} primary key"
        );
        assert_eq!(actual.unique, wanted.unique, "{table} unique keys");
        assert_eq!(
            actual.named_indexes, wanted.named_indexes,
            "{table} indexes ({backend:?})"
        );
    }
}

fn at_micros(seconds: i64, micros: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + seconds, micros * 1_000)
        .single()
        .expect("timestamp")
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

static REGISTRY: ConfigRegistry = ConfigRegistry::new(&[]);

/// Test 2: one row per table through the public stores, read back field by field.
async fn facade_round_trip(db: &DatabaseConnection) {
    round_trip_runtime_leases(db).await;
    round_trip_scheduled_tasks(db).await;
    round_trip_mail_outbox(db).await;
    round_trip_audit_logs(db).await;
    round_trip_system_config(db).await;
    round_trip_verification(db).await;
    round_trip_external_auth(db).await;
}

async fn round_trip_verification(db: &DatabaseConnection) {
    use aster_forge_db::verification::{
        CodeHashKey, CooldownDecision, CooldownKey, Lifetime, LinkSecret, VerificationPurpose,
        VerificationStore, VerificationSubject, VerificationTarget, token,
    };
    const PURPOSE: VerificationPurpose = VerificationPurpose::new("forge.schema.round_trip");
    let store = VerificationStore::connect(db, CodeHashKey::new(vec![7_u8; 32]).expect("code key"))
        .await
        .unwrap();
    let now = at_micros(150, 654_321);
    // Maximum-length subjects that differ only in case stay two owners.
    let upper = VerificationSubject::new(long("SUBJECT", 191)).expect("subject");
    let lower = VerificationSubject::new(long("subject", 191)).expect("subject");
    let target = VerificationTarget::new(long("target@", 512))
        .and_then(|target| target.with_binding(long("binding@", 512)))
        .expect("target");
    let mut secrets = Vec::new();
    for subject in [&upper, &lower] {
        let issued = store
            .issue_link(
                db,
                PURPOSE,
                subject,
                Some(&target),
                Lifetime::from_secs(600),
                now,
            )
            .await
            .expect("issue");
        secrets.push(issued.into_secret());
    }
    for (subject, secret) in [(&upper, &secrets[0]), (&lower, &secrets[1])] {
        let row =
            token::Entity::find_by_id((PURPOSE.as_str().to_owned(), subject.as_str().to_owned()))
                .one(db)
                .await
                .expect("read token")
                .expect("token row");
        assert_eq!(row.issued_at, now);
        assert_eq!(row.target.as_deref(), Some(target.as_str()));
        assert_eq!(row.binding.as_deref(), target.binding());
        let found = store
            .find_link(
                db,
                PURPOSE,
                &LinkSecret::parse(secret).expect("secret"),
                now,
            )
            .await
            .expect("find")
            .expect("live link");
        let consumed = store
            .consume_link(db, found, now)
            .await
            .expect("consume")
            .expect("consumed");
        assert_eq!(&consumed.subject, subject);
        assert_eq!(consumed.target.as_ref(), Some(&target));
    }
    assert_eq!(
        store
            .try_start_cooldown(
                db,
                PURPOSE,
                &CooldownKey::new("Alice"),
                Lifetime::from_secs(60),
                now
            )
            .await
            .expect("cooldown"),
        CooldownDecision::Allowed
    );
    assert_eq!(
        store
            .try_start_cooldown(
                db,
                PURPOSE,
                &CooldownKey::new("alice"),
                Lifetime::from_secs(60),
                now
            )
            .await
            .expect("cooldown"),
        CooldownDecision::Allowed,
        "keys differing only in case are two cooldowns"
    );
}

async fn round_trip_external_auth(db: &DatabaseConnection) {
    use aster_forge_db::external_auth::{
        AccountKey, BrowserBinding, ExternalAuthFlowStore, FlowHash, IdentityOwner,
        LoginFlowRecord, NewIdentity, PendingFlow, PendingFlowRecord, StateHash,
    };
    let store = ExternalAuthFlowStore::connect(db).await.unwrap();
    let now = at_micros(180, 7);
    let login = LoginFlowRecord {
        state: StateHash::of("state"),
        browser: BrowserBinding::of("browser"),
        provider_key: long("Provider-", 191),
        nonce: Some(long("nonce", 512)),
        pkce_verifier: Some(long("verifier", 512)),
        redirect_uri: long("https://app.example/", 2048),
        return_path: long("/", 2048),
        expires_at: at_micros(480, 999_999),
    };
    store
        .insert_login_flow(db, login.clone(), now)
        .await
        .expect("login flow");
    let consumed = store
        .consume_login_flow(db, &login.state, &login.browser, now)
        .await
        .expect("consume login")
        .expect("login row");
    assert_eq!(consumed, login);
    let pending = PendingFlow {
        flow: FlowHash::of("token"),
        browser: BrowserBinding::of("browser"),
        provider_key: long("provider-", 191),
        identity_namespace: long("https://issuer.example/", 512),
        subject: long("Subject", 512),
        provider_email: Some(long("mail@", 320)),
        display_name: Some(long("Name ", 255)),
        preferred_username: Some(long("user", 255)),
        return_path: long("/", 2048),
        expires_at: at_micros(1_980, 1),
    };
    store
        .insert_pending_flow(db, pending.clone(), now)
        .await
        .expect("pending flow");
    assert_eq!(
        store
            .find_pending_flow(db, &pending.flow, &pending.browser, now)
            .await
            .expect("find pending"),
        Some(PendingFlowRecord {
            flow: pending.clone(),
            offer: None,
        })
    );
    // Accounts differing only in case are two accounts; one identity per subject spelling.
    for (account, subject) in [
        ("Account-1", "Abc"),
        ("account-1", "abc"),
        ("account-2", "abç"),
    ] {
        let link = NewIdentity {
            account: AccountKey::new(long(account, 191)).expect("account"),
            provider_key: long("provider-", 191),
            identity_namespace: long("https://issuer.example/", 512),
            subject: subject.to_owned(),
            email_snapshot: Some(long("mail@", 320)),
            display_name_snapshot: Some(long("Name ", 255)),
            linked_at: now,
        };
        assert_eq!(
            store.insert_identity(db, &link).await.expect("identity"),
            IdentityOwner::ThisAccount,
            "{subject}"
        );
        let listed = store
            .list_identities(db, &link.account)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1, "{account}");
        assert_eq!(listed[0].subject, subject);
        assert_eq!(listed[0].created_at, now);
        assert_eq!(listed[0].email_snapshot, link.email_snapshot);
    }
}

async fn round_trip_runtime_leases(db: &DatabaseConnection) {
    use aster_forge_db::runtime_lease;

    // Runtime leases: maximum-length ids that differ only in case stay two leases.
    let now = at_micros(0, 123_456);
    let leases = RuntimeLeaseDbStore::new(db.clone());
    let upper = long("Lease.", 191);
    let lower = upper.to_ascii_lowercase();
    for lease in [&upper, &lower] {
        assert_eq!(
            leases
                .try_acquire(RuntimeLeaseClaim {
                    lease_id: lease,
                    owner_id: &long("owner-", 191),
                    now,
                    expires_at: at_micros(30, 654_321),
                })
                .await
                .expect("acquire"),
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
    }
    let stored = runtime_lease::Entity::find_by_id(upper.clone())
        .one(db)
        .await
        .expect("read lease")
        .expect("lease row");
    assert_eq!(stored.lease_id, upper);
    assert_eq!(stored.owner_id, long("owner-", 191));
    assert_eq!(stored.expires_at, at_micros(30, 654_321));
    assert_eq!(stored.last_renewed_at, now);
    assert_eq!(stored.created_at, now);
    assert_eq!(stored.generation, 1);
    assert!(
        runtime_lease::Entity::find_by_id(lower)
            .one(db)
            .await
            .expect("read lease")
            .is_some(),
        "a case-distinct lease id is its own row"
    );
}

async fn round_trip_scheduled_tasks(db: &DatabaseConnection) {
    use aster_forge_db::scheduled_task;

    // Scheduled tasks: the longest namespace and name, and case-distinct task ids.
    let tasks = ScheduledTaskDbStore::new(db.clone());
    let namespace = long("ns", 64);
    let name = long("Task", 191 - 65);
    for task_name in [name.clone(), name.to_ascii_lowercase()] {
        let written = tasks
            .ensure_task(ScheduledTaskCatalogEntry {
                namespace: &namespace,
                task_name: &task_name,
                display_name: &long("Display ", 191),
                first_run_at: at_micros(60, 999_999),
            })
            .await
            .expect("ensure task");
        let read = scheduled_task::Entity::find_by_id(written.task_id.clone())
            .one(db)
            .await
            .expect("read task")
            .expect("task row");
        assert_eq!(read, written);
        assert_eq!(read.next_run_at, at_micros(60, 999_999));
        assert_eq!(read.display_name, long("Display ", 191));
    }
    assert_eq!(
        scheduled_task::Entity::find()
            .all(db)
            .await
            .expect("tasks")
            .len(),
        2,
        "case-distinct task ids are two rows"
    );
}

async fn round_trip_mail_outbox(db: &DatabaseConnection) {
    use aster_forge_db::mail_outbox;

    // Mail outbox: maximum lengths, a long payload.
    let mail = MailOutboxDbStore::new(db.clone())
        .create(MailOutboxCreate {
            template_code: MailTemplateCode::LoginEmailCode,
            to_address: format!("{}@example.com", long("a", 255 - "@example.com".len())),
            to_name: Some(long("Name ", 255)),
            payload_json: StoredMailPayload::from(format!(
                "{{\"text\":\"{}\"}}",
                long("p", 60_000)
            )),
            next_attempt_at: at_micros(90, 1),
            now: at_micros(0, 2),
        })
        .await
        .expect("mail");
    let read = mail_outbox::Entity::find_by_id(mail.id)
        .one(db)
        .await
        .expect("read mail")
        .expect("mail row");
    assert_eq!(read, mail);
    assert_eq!(read.next_attempt_at, at_micros(90, 1));
    assert_eq!(read.to_address.len(), 255);
}

async fn round_trip_audit_logs(db: &DatabaseConnection) {
    use aster_forge_db::audit_log;

    // Audit logs: every optional field, maximum lengths, extreme ids.
    let audit = AuditLogDbStore::new(db.clone())
        .create(AuditLogCreate {
            user_id: i64::MAX,
            action: long("action.", 64),
            entity_type: long("entity", 64),
            entity_id: Some(i64::MIN),
            entity_name: Some(long("Entity ", 255)),
            details: Some(format!("{{\"d\":\"{}\"}}", long("d", 10_000))),
            ip_address: Some(long("2001:db8::", 128)),
            user_agent: Some(long("Agent/", 512)),
            created_at: at_micros(120, 500_001),
        })
        .await
        .expect("audit");
    let read = audit_log::Entity::find_by_id(audit.id)
        .one(db)
        .await
        .expect("read audit")
        .expect("audit row");
    assert_eq!(read, audit);
    assert_eq!(read.created_at, at_micros(120, 500_001));
}

async fn round_trip_system_config(db: &DatabaseConnection) {
    use aster_forge_db::system_config;

    // System config: a custom key of maximum length with every field set.
    let config = SystemConfigDbStore::new(db.clone(), &REGISTRY, &[])
        .upsert_prevalidated(SystemConfigUpsert {
            key: &long("custom.", 128),
            value: &long("value", 20_000),
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(i64::MAX),
        })
        .await
        .expect("config");
    let read = system_config::Entity::find_by_id(config.id)
        .one(db)
        .await
        .expect("read config")
        .expect("config row");
    assert_eq!(read, config);
    assert_eq!(read.key, long("custom.", 128));
    assert_eq!(read.updated_by, Some(i64::MAX));
}

#[tokio::test]
async fn sqlite_schema_and_facades() {
    let directory = aster_forge_test::temp::TestTempDir::new("forge-schema");
    let migrated = Database::connect(common::sqlite_options(&directory, "migrated.db"))
        .await
        .expect("sqlite");
    let expected = Database::connect(common::sqlite_options(&directory, "expected.db"))
        .await
        .expect("sqlite");
    schema_equals_entities(&migrated, &expected).await;
    facade_round_trip(&migrated).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
}

async fn container_schema_and_facades(
    migrated_database: TestDatabase,
    expected_database: TestDatabase,
) {
    let migrated = migrated_database.connect().await;
    let expected = expected_database.connect().await;
    schema_equals_entities(&migrated, &expected).await;
    facade_round_trip(&migrated).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
    migrated_database.cleanup().await;
    expected_database.cleanup().await;
}

#[tokio::test]
async fn postgres_schema_and_facades() {
    container_schema_and_facades(
        TestDatabase::postgres("forge_schema_migrated").await,
        TestDatabase::postgres("forge_schema_expected").await,
    )
    .await;
}

#[tokio::test]
async fn mysql_schema_and_facades() {
    container_schema_and_facades(
        TestDatabase::mysql("forge_schema_migrated").await,
        TestDatabase::mysql("forge_schema_expected").await,
    )
    .await;
}
