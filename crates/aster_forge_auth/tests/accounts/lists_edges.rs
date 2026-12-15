//! The edges of the list reads: rows the store never writes, terms with escape characters and
//! composed letters, more ids than one statement takes, orders that depend on the collation, and
//! a cursor whose account was deleted between pages.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_auth::accounts::{
    AccountFilter, AccountOrder, AccountPageQuery, AccountSearch, AccountSortKey, DeletedEntry,
    PAGE_LIMIT_MAX, UnreadableAccount,
};

use super::lists::walk;
use super::*;

/// Accounts named by `names`, each with `<name>@x.example`, in order.
async fn named(db: &DatabaseConnection, store: &AccountStore, names: &[&str]) -> Vec<Account> {
    let mut accounts = Vec::new();
    for name in names {
        accounts.push(
            create_with(db, store, name, &format!("{name}@x.example"))
                .await
                .account(),
        );
    }
    accounts
}

/// A row the store never writes is set aside from every list that meets it, and reported once
/// with its column; the rest of the list still shows, and paging goes on past it. Single reads
/// keep refusing it.
pub(super) async fn an_unreadable_row_is_set_aside(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let accounts = named(&db, &store, &["anna", "bert", "carl", "dora", "emil"]).await;
    // Last on the second page of two, so the next page starts after a row that is not read.
    let broken = accounts[3].id();
    execute(
        &db,
        &format!("UPDATE {TABLE} SET email_standing = 'verified' WHERE id = {broken}"),
    )
    .await;
    let order = AccountOrder {
        key: AccountSortKey::Username,
        direction: SortOrder::Asc,
    };
    let filter = AccountFilter::default();
    let mut seen = Vec::new();
    let mut unreadable = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        let page = store
            .page_in(
                &db,
                AccountPageQuery {
                    filter: &filter,
                    scope: None,
                    order,
                    limit: PageLimit::new(2, u64::MAX),
                    cursor: cursor.as_ref(),
                },
            )
            .await
            .expect("a page with a broken row");
        seen.extend(page.ids());
        unreadable.extend(page.unreadable);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let expected = UnreadableAccount {
        account: broken,
        column: "email_standing",
    };
    assert_eq!(
        seen,
        [0, 1, 2, 4].map(|index| accounts[index].id()),
        "every readable account, in order, past the broken one"
    );
    assert_eq!(unreadable, [expected], "reported once");

    let ids: Vec<AccountId> = accounts.iter().map(Account::id).collect();
    let found = store.find_many_in(&db, &ids).await.expect("find many");
    assert_eq!(found.items.len(), 4);
    assert_eq!(found.unreadable, [expected]);
    assert!(matches!(
        store.find_in(&db, broken).await,
        Err(AccountStoreError::CorruptRow { .. })
    ));

    deleted_and_labels_set_aside(&db, &store, &accounts).await;
    close(database, db).await;
}

/// The deleted page and the labels set aside a row they cannot read, like a page of live ones.
async fn deleted_and_labels_set_aside(
    db: &DatabaseConnection,
    store: &AccountStore,
    accounts: &[Account],
) {
    mark_deleted(db, accounts[0].id()).await;
    mark_deleted(db, accounts[1].id()).await;
    // The newer deletion (or the higher id at the same time) comes first, so the next deleted
    // page starts after a row that is not read.
    execute(
        db,
        &format!(
            "UPDATE {TABLE} SET email = 'still@x.example' WHERE id = {}",
            accounts[1].id()
        ),
    )
    .await;
    let deleted = store
        .page_deleted(PageLimit::new(1, u64::MAX), None)
        .await
        .expect("a deleted page with a broken row");
    let more = store
        .page_deleted(PageLimit::new(1, u64::MAX), deleted.next_cursor.as_ref())
        .await
        .expect("the next deleted page");
    // The broken row holds its place: first, as the newer deletion.
    let entries = [deleted.items, more.items].concat();
    let broken = UnreadableAccount {
        account: accounts[1].id(),
        column: "email",
    };
    assert!(
        matches!(
            entries.as_slice(),
            [DeletedEntry::Unreadable(row), DeletedEntry::Account(account)]
                if *row == broken && account.id() == accounts[0].id()
        ),
        "{entries:?}"
    );
    // And within one page.
    let whole = store
        .page_deleted(PageLimit::new(2, u64::MAX), None)
        .await
        .expect("both deleted rows in one page");
    assert!(
        matches!(
            whole.items.as_slice(),
            [DeletedEntry::Unreadable(row), DeletedEntry::Account(account)]
                if *row == broken && account.id() == accounts[0].id()
        ),
        "{:?}",
        whole.items
    );

    execute(
        db,
        &format!(
            "UPDATE {TABLE} SET public_id = 'not-a-uuid' WHERE id = {}",
            accounts[4].id()
        ),
    )
    .await;
    let labels = store
        .labels_in(db, &[accounts[2].id(), accounts[4].id()])
        .await
        .expect("labels");
    assert_eq!(labels.items.len(), 1);
    assert_eq!(
        labels.unreadable,
        [UnreadableAccount {
            account: accounts[4].id(),
            column: "public_id",
        }]
    );
}

/// A term with the escape character, alone or beside a wildcard, matches it literally and is
/// never a malformed pattern; a term is folded as addresses are stored: composed, ASCII letters
/// lowercased, other letters as they are.
pub(super) async fn search_terms_match_what_they_spell(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    named(&db, &store, &["anna", "bert"]).await;
    let elan = create_with(&db, &store, "elan", "\u{c9}lan@x.example")
        .await
        .account();
    assert_eq!(
        elan.email(),
        "\u{c9}lan@x.example",
        "the address keeps its É"
    );
    let count = async |term: &str| {
        store
            .count_in(
                &db,
                &AccountFilter {
                    search: AccountSearch::username_or_email(term),
                    ..AccountFilter::default()
                },
                None,
            )
            .await
            .expect("count")
    };
    for term in ["\\", "a\\", "\\%", "%\\_", "\\\\"] {
        assert_eq!(
            count(term).await,
            0,
            "{term:?} matches itself, and nothing has it"
        );
    }
    assert_eq!(count("\u{c9}LAN").await, 1, "É as stored, LAN folded");
    assert_eq!(count("E\u{301}lan").await, 1, "a decomposed É is composed");
    assert_eq!(
        count("\u{e9}lan").await,
        0,
        "é is another letter than É here"
    );
    assert_eq!(count("ANNA").await, 1);
    close(database, db).await;
}

/// More ids than one statement binds are read in several statements: every real account comes
/// back once, in id order, however many unknown ids surround it.
pub(super) async fn more_ids_than_one_statement_takes(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let accounts = named(&db, &store, &["anna", "bert"]).await;
    let per_statement = aster_forge_db::bind_limit::max_bind_parameters(db.get_database_backend());
    let first_unknown = accounts[1].id().get() + 1;
    let mut ids: Vec<AccountId> = (first_unknown..)
        .take(per_statement + 3)
        .map(AccountId::new)
        .collect();
    ids.insert(0, accounts[1].id());
    ids.push(accounts[0].id());
    ids.push(accounts[1].id());
    let found = store.find_many_in(&db, &ids).await.expect("find many");
    assert_eq!(
        found.items.iter().map(Account::id).collect::<Vec<_>>(),
        [accounts[0].id(), accounts[1].id()]
    );
    let labels = store.labels_in(&db, &ids).await.expect("labels");
    assert_eq!(
        labels
            .items
            .iter()
            .map(|label| label.id)
            .collect::<Vec<_>>(),
        [accounts[0].id(), accounts[1].id()]
    );
    close(database, db).await;
}

/// Usernames whose order depends on the collation page in the database's own order of the
/// column, both directions; on `SQLite` and `MySQL` that is byte order.
// TODO(#503): every backend orders bytes once binary_key sorts by bytes on PostgreSQL; then
// assert byte order on all three.
pub(super) async fn pages_follow_the_databases_order(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    named(&db, &store, &["ab_cd", "abcd", "ab-cd", "abzz", "ab-ce"]).await;
    let database_order = async |direction: &str| -> Vec<AccountId> {
        db.query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT id FROM {TABLE} WHERE deleted_at IS NULL \
                 ORDER BY username {direction}, id {direction}"
            ),
        ))
        .await
        .expect("the database's order")
        .iter()
        .map(|row| AccountId::new(row.try_get_by_index::<i64>(0).expect("id")))
        .collect()
    };
    for (direction, sql) in [(SortOrder::Asc, "ASC"), (SortOrder::Desc, "DESC")] {
        let order = AccountOrder {
            key: AccountSortKey::Username,
            direction,
        };
        let (ids, _) = walk(&db, &store, &AccountFilter::default(), None, order, 2).await;
        let expected = database_order(sql).await;
        assert_eq!(ids, expected, "{direction:?}");
        if db.get_database_backend() != DatabaseBackend::Postgres {
            let mut bytes = store
                .find_many_in(&db, &ids)
                .await
                .expect("find many")
                .items;
            bytes.sort_by(|a, b| a.username().cmp(b.username()));
            if direction == SortOrder::Desc {
                bytes.reverse();
            }
            assert_eq!(
                ids,
                bytes.iter().map(Account::id).collect::<Vec<_>>(),
                "byte order"
            );
        }
    }
    close(database, db).await;
}

/// The account a cursor points at is deleted between pages: the next page starts right after
/// its position, as if it were still there.
pub(super) async fn a_cursor_survives_its_accounts_deletion(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let accounts = named(&db, &store, &["anna", "bert", "carl", "dora"]).await;
    let filter = AccountFilter::default();
    let order = AccountOrder {
        key: AccountSortKey::Username,
        direction: SortOrder::Asc,
    };
    let first = store
        .page_in(
            &db,
            AccountPageQuery {
                filter: &filter,
                scope: None,
                order,
                limit: PageLimit::new(2, u64::MAX),
                cursor: None,
            },
        )
        .await
        .expect("first page");
    assert_eq!(first.ids(), [accounts[0].id(), accounts[1].id()]);
    mark_deleted(&db, accounts[1].id()).await;
    let next = store
        .page_in(
            &db,
            AccountPageQuery {
                filter: &filter,
                scope: None,
                order,
                limit: PageLimit::new(2, u64::MAX),
                cursor: first.next_cursor.as_ref(),
            },
        )
        .await
        .expect("next page");
    assert_eq!(next.ids(), [accounts[2].id(), accounts[3].id()]);
    close(database, db).await;
}

/// A page of only unreadable rows still has a position, from the value the database holds: under
/// the status order (a status the store never writes) and the address order (a live row without
/// an address, which sorts last ascending and first descending), paging goes past every such
/// row and reports each once.
pub(super) async fn paging_passes_pages_of_unreadable_rows(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let accounts = named(&db, &store, &["anna", "bert", "carl", "dora", "emil"]).await;
    let broken = [(accounts[1].id(), "bert"), (accounts[3].id(), "dora")];
    let filter = AccountFilter::default();
    for (key, column, break_it) in [
        (AccountSortKey::Status, "status", "status = 'frozen'"),
        (AccountSortKey::Email, "email", "email = NULL"),
    ] {
        for (id, _) in broken {
            execute(
                &db,
                &format!("UPDATE {TABLE} SET {break_it} WHERE id = {id}"),
            )
            .await;
        }
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let order = AccountOrder { key, direction };
            let mut seen = Vec::new();
            let mut unreadable = Vec::new();
            let mut cursor = None;
            for _ in 0..10 {
                let page = store
                    .page_in(
                        &db,
                        AccountPageQuery {
                            filter: &filter,
                            scope: None,
                            order,
                            limit: PageLimit::new(1, u64::MAX),
                            cursor: cursor.as_ref(),
                        },
                    )
                    .await
                    .expect("a page");
                seen.extend(page.ids());
                unreadable.extend(page.unreadable);
                let Some(next) = page.next_cursor else { break };
                cursor = Some(next);
            }
            seen.sort();
            unreadable.sort_by_key(|row| row.account);
            assert_eq!(
                seen,
                [0, 2, 4].map(|index| accounts[index].id()),
                "{key:?} {direction:?}: every readable account"
            );
            assert_eq!(
                unreadable,
                broken.map(|(account, _)| UnreadableAccount { account, column }),
                "{key:?} {direction:?}: each unreadable row once"
            );
        }
        for (id, name) in broken {
            execute(
                &db,
                &format!(
                    "UPDATE {TABLE} SET status = 'active', email = '{name}@x.example' \
                     WHERE id = {id}"
                ),
            )
            .await;
        }
    }
    close(database, db).await;
}

/// A page asked for one more than [`PAGE_LIMIT_MAX`] holds [`PAGE_LIMIT_MAX`]: a live page of
/// `PAGE_LIMIT_MAX + 1` accounts stops one short with a next cursor, and the deleted page reports
/// the ceiling as its size.
pub(super) async fn pages_stop_at_their_ceiling(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let one_over = PageLimit::new(PAGE_LIMIT_MAX + 1, u64::MAX);
    let names: Vec<String> = (0..=PAGE_LIMIT_MAX)
        .map(|index| format!("user{index:03}"))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    named(&db, &store, &names).await;
    let filter = AccountFilter::default();
    let page = store
        .page_in(
            &db,
            AccountPageQuery {
                filter: &filter,
                scope: None,
                order: AccountOrder::default(),
                limit: one_over,
                cursor: None,
            },
        )
        .await
        .expect("a live page");
    assert_eq!(
        <u64 as TryFrom<usize>>::try_from(page.items.len()).expect("small"),
        PAGE_LIMIT_MAX,
        "one over the ceiling is the ceiling"
    );
    assert!(
        page.next_cursor.is_some(),
        "the last account is on the next page"
    );
    let deleted = store
        .page_deleted(one_over, None)
        .await
        .expect("a deleted page");
    assert_eq!(deleted.limit, PAGE_LIMIT_MAX);
    close(database, db).await;
}
