//! Non-canonical rows of both tables become canonical.

use super::*;

/// Non-canonical rows of both tables become canonical, only rows that differ are written, `NULL`
/// stays, and a rerun changes nothing. On `MySQL` every column becomes byte-exact, keeping its
/// type, length, nullability, comment and indexes (the unique ones, the claims' composite one and
/// the `FULLTEXT` one), and `Alice` and `alice` compare unequal afterwards.
pub(super) async fn non_canonical_rows_are_rewritten(backend: Backend) {
    let database = new_drive_database(backend).await;
    let db = &database.db;
    add_user(db, 1, "Alice-01", "Alice@Example.COM", None).await;
    add_user(db, 2, "bob_02", "bob@example.com", Some("Bob@New.Example")).await;
    add_user(db, 3, " CAROL ", "carol@example.com", None).await;
    add_user(db, 4, "dave", "dave@example.com", None).await;
    let mysql = backend_is_mysql(db);
    let before = mysql_catalogs(db).await;
    check_passes_and_changes_nothing(db, before.as_ref()).await;
    if mysql {
        assert_eq!(
            count(db, "SELECT COUNT(*) FROM users WHERE username = 'ALICE-01'").await,
            1,
            "the server default collation folds case before the run"
        );
    }

    let outcome = run(db, &drive()).await.expect("canonicalize");
    assert_eq!(
        outcome,
        CanonicalizeOutcome {
            // users 1, 2 and 3; the claims of Alice's email and Bob's pending address.
            rewritten_rows: 5,
            columns_made_byte_exact: if mysql { 4 } else { 0 },
        }
    );
    assert_eq!(
        users(db).await,
        [
            user(1, "alice-01", "alice@example.com", None),
            user(2, "bob_02", "bob@example.com", Some("bob@new.example")),
            user(3, "carol", "carol@example.com", None),
            user(4, "dave", "dave@example.com", None),
        ]
    );
    assert_eq!(
        claims(db).await,
        [
            claim(1, 1, "alice@example.com", "email"),
            claim(3, 2, "bob@example.com", "email"),
            claim(4, 2, "bob@new.example", "pending_email"),
            claim(5, 3, "carol@example.com", "email"),
            claim(7, 4, "dave@example.com", "email"),
        ]
    );
    assert_eq!(
        count(db, "SELECT COUNT(*) FROM users WHERE username = 'ALICE-01'").await,
        0,
        "a canonical value compares byte for byte"
    );

    let snapshot = (users(db).await, claims(db).await);
    assert_eq!(
        run(db, &drive()).await.expect("rerun"),
        CanonicalizeOutcome {
            rewritten_rows: 0,
            columns_made_byte_exact: 0,
        },
        "a rerun changes nothing"
    );
    assert_eq!((users(db).await, claims(db).await), snapshot);

    if let Some((users_before, claims_before)) = before {
        let (users_after, claims_after) = mysql_catalogs(db).await.expect("MySQL");
        assert_byte_exact_and_kept(
            &users_before,
            &users_after,
            &["username", "email", "pending_email"],
        );
        assert_byte_exact_and_kept(&claims_before, &claims_after, &["email"]);
        let indexes = &users_after.1;
        assert!(
            indexes
                .iter()
                .any(|index| index[0].as_deref() == Some(MYSQL_SEARCH_INDEX)
                    && index[2].as_deref() == Some("FULLTEXT")),
            "{indexes:?}"
        );
        for column in ["username", "email", "pending_email"] {
            assert!(
                indexes
                    .iter()
                    .any(|index| index[1].as_deref() == Some("0")
                        && index[3].as_deref() == Some(column)),
                "the unique index on {column} stays: {indexes:?}"
            );
        }
    }
    // The unique index compares bytes: a case variant is a different value now (the product
    // stores only parsed values, so it never writes one).
    let variant = try_insert_user(db, 9, "ALICE-01", "other@example.com", None).await;
    assert!(variant.is_ok(), "{variant:?}");
    let duplicate = try_insert_user(db, 10, "alice-01", "another@example.com", None).await;
    assert!(duplicate.is_err(), "the unique index holds");
    database.cleanup().await;
}

/// `check` finds nothing to refuse where `run` will succeed, and changes nothing.
async fn check_passes_and_changes_nothing(
    db: &DatabaseConnection,
    catalogs: Option<&(MysqlCatalog, MysqlCatalog)>,
) {
    let stored = (users(db).await, claims(db).await);
    drive()
        .check(&SchemaManager::new(db))
        .await
        .expect("nothing to refuse");
    assert_eq!(
        (users(db).await, claims(db).await),
        stored,
        "check writes nothing"
    );
    assert_eq!(
        mysql_catalogs(db).await.as_ref(),
        catalogs,
        "check alters nothing"
    );
}

/// The configured columns became `utf8mb4_0900_bin`, the others kept their collation, and every
/// column kept its type, length, nullability and comment, and every index stayed.
fn assert_byte_exact_and_kept(before: &MysqlCatalog, after: &MysqlCatalog, configured: &[&str]) {
    for (old, new) in before.0.iter().zip(&after.0) {
        assert_eq!(
            old[..4],
            new[..4],
            "type, length, nullability and comment are kept"
        );
        let name = new[0].as_deref().expect("name");
        if configured.contains(&name) {
            assert_ne!(
                old[4].as_deref(),
                Some("utf8mb4_0900_bin"),
                "{name} was folding before"
            );
            assert_eq!(new[4].as_deref(), Some("utf8mb4_0900_bin"), "{name}");
        } else {
            assert_eq!(old[4], new[4], "{name} is not touched");
        }
    }
    assert_eq!(before.0.len(), after.0.len());
    assert_eq!(before.1, after.1, "every index is kept");
}
