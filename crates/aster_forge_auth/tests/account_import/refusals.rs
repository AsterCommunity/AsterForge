//! What the import refuses, and the fixes that let the rows through.
#![expect(
    clippy::string_slice,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::import::{
    AccountFix, AccountFixError, AccountImport, AccountImportError, ImportField, ImportProblem,
    ImportRefusal,
};
use aster_forge_auth::accounts::{AccountStatus, EmailStanding};
use aster_forge_validation::ValidationErrorKind;

use super::*;

/// Rows with every kind of refused value (Yggdrasil's shape, so public ids are judged too).
async fn seed_refused(db: &DatabaseConnection) {
    let mut unknown_status = Legacy::new(5, "emil");
    "frozen".clone_into(&mut unknown_status.status);
    let mut no_sessions = Legacy::new(6, "frida");
    no_sessions.session_version = 0;
    let mut at_the_largest = Legacy::new(9, "ivan").email("ivan@x.example");
    at_the_largest.session_version = i64::MAX;
    let mut bad_public_id = Legacy::new(7, "gina");
    // Version 1, not 4.
    bad_public_id.public_uuid = Some(public_uuid(7).replacen("4000", "1000", 1));
    seed(
        db,
        Shape::Yggdrasil,
        &[
            Legacy::new(1, "Carol"),
            Legacy::new(2, "carol").email("carol2@x.example"),
            Legacy::new(3, "ab cd").email("ab@x.example"),
            Legacy::new(4, "dora").email("dora.x.example"),
            unknown_status,
            no_sessions,
            bad_public_id,
            Legacy::new(8, "hugo").email("CAROL@x.example"),
            at_the_largest,
        ],
    )
    .await;
}

fn refused(
    account: i64,
    field: ImportField,
    stored: &str,
    problem: ImportProblem,
    proposed: Option<AccountFix>,
) -> ImportRefusal {
    ImportRefusal {
        account: AccountId::new(account),
        field,
        stored: stored.to_owned(),
        problem,
        proposed,
    }
}

/// Every refused value is listed once, by account and field, with a fix where one can be
/// proposed; the import refuses with the same list and writes nothing.
pub(super) async fn a_refusal_lists_every_value_and_changes_nothing(backend: Backend) {
    let (database, db) = open(backend, Shape::Yggdrasil).await;
    seed_refused(&db).await;
    let manager = SchemaManager::new(&db);
    let AccountImportCheck::Refused(refusals) =
        check(&import(Shape::Yggdrasil), &db).await.expect("check")
    else {
        panic!("the check refuses");
    };
    let report = refusals.import_report();
    assert_eq!(
        report.refused,
        [
            refused(
                2,
                ImportField::Username,
                "carol",
                ImportProblem::Taken {
                    by: AccountId::new(1)
                },
                Some(AccountFix::Username("carol-2".to_owned())),
            ),
            refused(
                3,
                ImportField::Username,
                "ab cd",
                ImportProblem::Unparsable(ValidationErrorKind::ForbiddenChar),
                Some(AccountFix::Username("ab-cd".to_owned())),
            ),
            refused(
                4,
                ImportField::Email,
                "dora.x.example",
                ImportProblem::Unparsable(ValidationErrorKind::Malformed),
                None,
            ),
            refused(
                5,
                ImportField::Status,
                "frozen",
                ImportProblem::UnknownStatus,
                None,
            ),
            refused(
                6,
                ImportField::SessionVersion,
                "0",
                ImportProblem::BelowOne,
                Some(AccountFix::ResetSessionVersion),
            ),
            refused(
                7,
                ImportField::PublicId,
                &public_uuid(7).replacen("4000", "1000", 1),
                ImportProblem::NotAPublicId,
                Some(AccountFix::NewPublicId),
            ),
            refused(
                8,
                ImportField::Email,
                "CAROL@x.example",
                ImportProblem::Taken {
                    by: AccountId::new(1)
                },
                None,
            ),
            refused(
                9,
                ImportField::SessionVersion,
                &i64::MAX.to_string(),
                ImportProblem::AtTheLargest,
                Some(AccountFix::ResetSessionVersion),
            ),
        ]
    );
    let Err(AccountImportError::Refused(again)) = import(Shape::Yggdrasil).run(&manager).await
    else {
        panic!("the import refuses");
    };
    assert_eq!(again.refused, report.refused);
    assert_eq!(account_rows(&db).await, 0, "nothing written");
    close(database, db).await;
}

/// Applying the proposed fixes, and the operator's choice where there is no proposal (an address,
/// a status), makes every row importable; the import then copies them as fixed, with
/// `updated_at` from the fix.
pub(super) async fn the_proposed_fixes_make_the_rows_importable(backend: Backend) {
    let (database, db) = open(backend, Shape::Yggdrasil).await;
    seed_refused(&db).await;
    let manager = SchemaManager::new(&db);
    let import = import(Shape::Yggdrasil);
    let AccountImportCheck::Refused(refusals) = check(&import, &db).await.expect("check") else {
        panic!("the check refuses");
    };
    for refusal in refusals.import_report().refused.clone() {
        let fix = refusal.proposed.unwrap_or_else(|| match refusal.field {
            ImportField::Status => AccountFix::Status(AccountStatus::Active),
            _ => AccountFix::Email(format!("fixed-{}@x.example", refusal.account)),
        });
        import
            .fix(&manager, &clock(T0 + 99_000), refusal.account, fix)
            .await
            .expect("the fix applies");
    }
    assert_eq!(
        scalar::<DateTime<Utc>>(&db, &format!("SELECT updated_at FROM {USERS} WHERE id = 2")).await,
        Some(at(T0 + 99_000)),
        "a fix dates the row"
    );
    let AccountImportCheck::Importable(report) = check(&import, &db).await.expect("check") else {
        panic!("every row is fixed");
    };
    assert!(report.is_importable(), "{:?}", report.refused);
    import.run(&manager).await.expect("import");
    let store = store(&db).await;
    assert_eq!(account(&store, &db, 2).await.username(), "carol-2");
    assert_eq!(account(&store, &db, 3).await.username(), "ab-cd");
    assert_eq!(account(&store, &db, 4).await.email(), "fixed-4@x.example");
    assert_eq!(
        account(&store, &db, 5).await.status(),
        AccountStatus::Active
    );
    assert_eq!(
        account(&store, &db, 6).await.session_version().value(),
        2,
        "reset to 1, then moved on by one"
    );
    assert_eq!(
        account(&store, &db, 9).await.session_version().value(),
        2,
        "the largest one, reset the same way"
    );
    assert_ne!(
        account(&store, &db, 7)
            .await
            .public_id()
            .get()
            .simple()
            .to_string(),
        public_uuid(7),
        "a new public id"
    );
    close(database, db).await;
}

/// A fix is judged as the import would judge it, so it cannot introduce another refusal.
pub(super) async fn a_fix_refuses_what_the_import_would(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    seed(
        &db,
        Shape::Drive,
        &[Legacy::new(1, "anna"), Legacy::new(2, "bert")],
    )
    .await;
    let manager = SchemaManager::new(&db);
    let import = import(Shape::Drive);
    let fix = async |account: i64, fix: AccountFix| {
        import
            .fix(&manager, &clock(T0), AccountId::new(account), fix)
            .await
    };
    assert!(matches!(
        fix(2, AccountFix::Username("ANNA".to_owned())).await,
        Err(AccountFixError::Refused {
            problem: ImportProblem::Taken { by }
        }) if by == AccountId::new(1)
    ));
    assert!(matches!(
        fix(2, AccountFix::Username("x".to_owned())).await,
        Err(AccountFixError::Refused {
            problem: ImportProblem::Unparsable(ValidationErrorKind::TooShort)
        })
    ));
    assert!(matches!(
        fix(2, AccountFix::Email("Anna@X.example".to_owned())).await,
        Err(AccountFixError::Refused {
            problem: ImportProblem::Taken { .. }
        })
    ));
    assert!(matches!(
        fix(9, AccountFix::ResetSessionVersion).await,
        Err(AccountFixError::NotFound { .. })
    ));
    assert!(matches!(
        fix(2, AccountFix::NewPublicId).await,
        Err(AccountFixError::NoPublicId)
    ));
    fix(2, AccountFix::Username("Bertram".to_owned()))
        .await
        .expect("a free name");
    assert_eq!(
        scalar::<String>(&db, &format!("SELECT username FROM {USERS} WHERE id = 2")).await,
        Some("bertram".to_owned()),
        "written canonical"
    );
    // An administrator's change of a confirmed address: the account keeps `Assumed` (§1.3).
    fix(1, AccountFix::Email("Anna.New@x.example".to_owned()))
        .await
        .expect("a free address");
    import.run(&manager).await.expect("import");
    let anna = account(&store(&db).await, &db, 1).await;
    assert_eq!(
        (anna.email(), anna.standing()),
        ("anna.new@x.example", EmailStanding::Assumed)
    );
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(USERS))
                .drop_column(Alias::new("password_hash"))
                .to_owned(),
        )
        .await
        .expect("move");
    assert!(matches!(
        fix(2, AccountFix::ResetSessionVersion).await,
        Err(AccountFixError::AlreadyMoved)
    ));
    close(database, db).await;
}

/// A refused import returned from a product migration lists every refusal, problem and fix in
/// words; usernames appear, addresses never do.
pub(super) async fn the_migration_error_lists_refusals_without_addresses(backend: Backend) {
    let (database, db) = open(backend, Shape::Yggdrasil).await;
    seed_refused(&db).await;
    let error = import(Shape::Yggdrasil)
        .run(&SchemaManager::new(&db))
        .await
        .expect_err("refused");
    let DbErr::Migration(report) = DbErr::from(error) else {
        panic!("a migration error");
    };
    assert!(
        report.starts_with("8 legacy account values cannot be imported"),
        "{report}"
    );
    assert!(
        report.contains(
            "account 2: username \"carol\" is also account 1's; rename it, e.g. to \"carol-2\""
        ),
        "{report}"
    );
    assert!(
        report.contains(
            "account 4: its email address does not parse (malformed); set another address"
        ),
        "{report}"
    );
    assert!(!report.contains("dora.x.example"), "no address: {report}");
    assert!(!report.contains("CAROL@"), "no address: {report}");
    close(database, db).await;
}

/// A name of 64 bytes, one over the limit.
const NAME_64: &str = "uuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuu";

/// Configured names follow `aster_forge_db_migration`'s one plain-identifier rule, lowercase on
/// top: a leading digit, an uppercase letter, a quote and a name over 63 bytes are refused before
/// any database access, and a lowercase name of 63 bytes is a name.
pub(super) async fn configured_names_are_plain_lowercase_identifiers(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    for name in ["1users", "Users", "users\"", NAME_64] {
        assert!(
            matches!(
                check(&AccountImport::new(name, POLICY), &db).await,
                Err(AccountImportError::InvalidName { name: refused }) if refused == name
            ),
            "{name:?} is refused"
        );
    }
    assert!(
        !matches!(
            check(&AccountImport::new(&NAME_64[1..], POLICY), &db).await,
            Err(AccountImportError::InvalidName { .. })
        ),
        "63 lowercase bytes are a name"
    );
    close(database, db).await;
}
