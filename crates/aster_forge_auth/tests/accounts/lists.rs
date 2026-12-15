//! The list reads: many accounts by id, counts and filters, keyset pages in every order, the
//! product's scope and restriction, deleted accounts and labels. Live accounts only, except where
//! a read says otherwise.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_auth::accounts::{
    AccountFilter, AccountLabel, AccountOrder, AccountPageQuery, AccountScope, AccountSearch,
    AccountSortKey, DeletedCursor, DeletedEntry, StandingKind,
};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, QuerySelect as _};

use super::product_role;

use super::*;

/// Seven accounts with distinct first letters (so byte order and a database collation agree),
/// created at `T0 + 0, 10, 10, 20, …` (two at the same time, so the id breaks a tie), and one
/// more that is deleted. Returns the live ones in creation order.
async fn seven(db: &DatabaseConnection, store: &AccountStore, clock: &ManualClock) -> Vec<Account> {
    let mut accounts = Vec::new();
    for (offset, username) in [
        (0_i64, "delta"),
        (10, "alpha"),
        (10, "golf"),
        (30, "charlie"),
        (40, "echo"),
        (50, "bravo"),
        (60, "foxtrot"),
    ] {
        clock.set(at(T0 + offset));
        let account = create_with(db, store, username, &format!("{username}@x.example"))
            .await
            .account();
        accounts.push(account);
    }
    for disabled in ["golf", "bravo"] {
        execute(
            db,
            &format!("UPDATE {TABLE} SET status = 'disabled' WHERE username = '{disabled}'"),
        )
        .await;
    }
    let ghost = create_with(db, store, "aaron", "aaron@x.example")
        .await
        .account();
    mark_deleted(db, ghost.id()).await;
    let ids: Vec<AccountId> = accounts.iter().map(Account::id).collect();
    store.find_many_in(db, &ids).await.expect("find many").items
}

/// Every account of `order`, walked in pages of `limit` through the cursors, and the count of
/// the same filter and scope.
pub(super) async fn walk(
    db: &DatabaseConnection,
    store: &AccountStore,
    filter: &AccountFilter,
    scope: Option<&AccountScope>,
    order: AccountOrder,
    limit: u64,
) -> (Vec<AccountId>, u64) {
    let mut ids = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages <= 20, "the cursor moves on: {ids:?}");
        let page = store
            .page_in(
                db,
                AccountPageQuery {
                    filter,
                    scope: scope.cloned(),
                    order,
                    limit: PageLimit::new(limit, u64::MAX),
                    cursor: cursor.as_ref(),
                },
            )
            .await
            .expect("page");
        assert!(<u64 as TryFrom<usize>>::try_from(page.items.len()).expect("small") <= limit);
        ids.extend(page.ids());
        let Some(next) = page.next_cursor else {
            let total = store
                .count_in(db, filter, scope.cloned())
                .await
                .expect("count");
            return (ids, total);
        };
        cursor = Some(next);
    }
}

/// `accounts` sorted as `order` sorts them: the key, then the id, in one direction.
fn sorted(accounts: &[Account], order: AccountOrder) -> Vec<AccountId> {
    let mut sorted = accounts.to_vec();
    sorted.sort_by(|a, b| {
        let by_key = match order.key {
            AccountSortKey::Id => std::cmp::Ordering::Equal,
            AccountSortKey::Username => a.username().cmp(b.username()),
            AccountSortKey::Email => a.email().cmp(b.email()),
            AccountSortKey::Status => a.status().as_str().cmp(b.status().as_str()),
            AccountSortKey::CreatedAt => a.created_at().cmp(&b.created_at()),
        };
        by_key.then(a.id().cmp(&b.id()))
    });
    if order.direction == SortOrder::Desc {
        sorted.reverse();
    }
    sorted.iter().map(Account::id).collect()
}

/// Many live accounts by id, in id order: unknown, deleted and repeated ids leave nothing.
pub(super) async fn many_accounts_are_read_by_id(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let accounts = seven(&db, &store, &clock).await;
    let ids: Vec<AccountId> = accounts.iter().map(Account::id).collect();
    let mut asked: Vec<AccountId> = ids.iter().rev().copied().collect();
    asked.push(ids[0]);
    asked.push(AccountId::new(9_999));
    let deleted = scalar::<i64>(
        &db,
        &format!("SELECT id FROM {TABLE} WHERE deleted_at IS NOT NULL"),
    )
    .await
    .expect("the deleted account");
    asked.push(AccountId::new(deleted));
    let found = store
        .find_many_in(&db, &asked)
        .await
        .expect("find many")
        .items;
    let mut expected = ids.clone();
    expected.sort();
    assert_eq!(found.iter().map(Account::id).collect::<Vec<_>>(), expected);
    assert_eq!(store.find_many_in(&db, &[]).await.expect("none").items, []);
    close(database, db).await;
}

/// Counts and filters: status, standing, search over usernames or addresses (lowercased, `_`
/// matching itself), deleted accounts never counted; a blank or overlong term is no search.
pub(super) async fn filters_count_live_accounts(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    seven(&db, &store, &clock).await;
    let under = create_with(&db, &store, "ab_cd", "under@y.example")
        .await
        .account();
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET email_standing = 'proven', email_proven_at = created_at \
             WHERE id = {}",
            under.id()
        ),
    )
    .await;
    let count =
        async |filter: AccountFilter| store.count_in(&db, &filter, None).await.expect("count");
    assert_eq!(
        count(AccountFilter::default()).await,
        8,
        "the deleted one is not counted"
    );
    assert_eq!(
        count(AccountFilter {
            status: Some(aster_forge_auth::accounts::AccountStatus::Disabled),
            ..AccountFilter::default()
        })
        .await,
        2
    );
    assert_eq!(
        count(AccountFilter {
            standing: Some(StandingKind::Proven),
            ..AccountFilter::default()
        })
        .await,
        1
    );
    let search = |term: &str| AccountFilter {
        search: AccountSearch::username_or_email(term),
        ..AccountFilter::default()
    };
    assert_eq!(count(search("ECHO")).await, 1, "lowercased");
    assert_eq!(count(search("x.example")).await, 7, "addresses");
    assert_eq!(count(search("aaron")).await, 0, "deleted");
    assert_eq!(
        count(search("b_c")).await,
        1,
        "`_` matches itself: ab_cd, not a letter"
    );
    assert_eq!(count(search("%")).await, 0, "`%` matches itself");
    assert_eq!(
        count(AccountFilter {
            search: AccountSearch::username("x.example"),
            ..AccountFilter::default()
        })
        .await,
        0,
        "usernames only"
    );
    assert_eq!(AccountSearch::username_or_email("  "), None);
    assert_eq!(
        AccountSearch::username_or_email(&"a".repeat(255)),
        None,
        "longer than any address"
    );
    assert!(AccountSearch::username_or_email(&"a".repeat(254)).is_some());
    close(database, db).await;
}

/// Every order, both directions, walked one, two and three at a time: every live account once, in
/// the order of its key and id; the total does not change with the cursor; a cursor of another
/// order is refused.
pub(super) async fn pages_walk_every_order(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let accounts = seven(&db, &store, &clock).await;
    let filter = AccountFilter::default();
    for key in [
        AccountSortKey::Id,
        AccountSortKey::Username,
        AccountSortKey::Email,
        AccountSortKey::Status,
        AccountSortKey::CreatedAt,
    ] {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let order = AccountOrder { key, direction };
            for limit in [1, 2, 3] {
                let (ids, total) = walk(&db, &store, &filter, None, order, limit).await;
                assert_eq!(ids, sorted(&accounts, order), "{order:?} by {limit}");
                assert_eq!(total, 7);
            }
        }
    }
    let first = store
        .page_in(
            &db,
            AccountPageQuery {
                filter: &filter,
                scope: None,
                order: AccountOrder::default(),
                limit: PageLimit::new(2, u64::MAX),
                cursor: None,
            },
        )
        .await
        .expect("page");
    let cursor = first.next_cursor.expect("more");
    let other = AccountOrder {
        key: AccountSortKey::Username,
        direction: SortOrder::Desc,
    };
    let refused = store
        .page_in(
            &db,
            AccountPageQuery {
                filter: &filter,
                scope: None,
                order: other,
                limit: PageLimit::new(2, u64::MAX),
                cursor: Some(&cursor),
            },
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(AccountStoreError::CursorOrderMismatch { cursor: found, query })
                if found == AccountOrder::default() && query == other
        ),
        "{refused:?}"
    );
    let huge = store
        .page_in(
            &db,
            AccountPageQuery {
                filter: &filter,
                scope: None,
                order: AccountOrder::default(),
                limit: PageLimit::new(0, u64::MAX),
                cursor: None,
            },
        )
        .await
        .expect("page");
    assert_eq!(huge.items.len(), 1, "the limit is at least one");
    close(database, db).await;
}

/// The product's own table of roles: (account id, role).
async fn product_roles(db: &DatabaseConnection, roles: &[(AccountId, &str)]) {
    execute(
        db,
        "CREATE TABLE product_roles (id BIGINT NOT NULL PRIMARY KEY, account_id BIGINT NOT NULL, \
         role VARCHAR(16) NOT NULL)",
    )
    .await;
    for (index, (account, role)) in roles.iter().enumerate() {
        execute(
            db,
            &format!(
                "INSERT INTO product_roles (id, account_id, role) VALUES ({}, {account}, '{role}')",
                index + 1
            ),
        )
        .await;
    }
}

/// The accounts whose role is `admin`, from the product's table.
fn admins() -> AccountScope {
    AccountScope::ids(
        product_role::Entity::find().filter(product_role::Column::Role.eq("admin")),
        product_role::Column::AccountId,
    )
}

/// A product subquery narrows a Forge-ordered page to its ids and nothing else: the deleted
/// account it names stays out, the filter still applies, and the order is Forge's. The other way
/// round, the product's own query restricted by a filter keeps only the live accounts it keeps.
pub(super) async fn a_product_scope_and_restriction_meet_the_filter(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let accounts = seven(&db, &store, &clock).await;
    let by_name = |name: &str| {
        accounts
            .iter()
            .find(|account| account.username() == name)
            .expect("seeded")
            .id()
    };
    let deleted = AccountId::new(
        scalar::<i64>(
            &db,
            &format!("SELECT id FROM {TABLE} WHERE deleted_at IS NOT NULL"),
        )
        .await
        .expect("the deleted account"),
    );
    product_roles(
        &db,
        &[
            (by_name("echo"), "admin"),
            (by_name("alpha"), "admin"),
            (by_name("golf"), "admin"),
            (by_name("foxtrot"), "user"),
            (deleted, "admin"),
        ],
    )
    .await;
    let order = AccountOrder {
        key: AccountSortKey::Username,
        direction: SortOrder::Asc,
    };
    let scope = admins();
    let (ids, total) = walk(
        &db,
        &store,
        &AccountFilter::default(),
        Some(&scope),
        order,
        2,
    )
    .await;
    assert_eq!(ids, [by_name("alpha"), by_name("echo"), by_name("golf")]);
    assert_eq!(total, 3, "the deleted admin stays out");
    let active = AccountFilter {
        status: Some(aster_forge_auth::accounts::AccountStatus::Active),
        ..AccountFilter::default()
    };
    let (ids, total) = walk(&db, &store, &active, Some(&scope), order, 1).await;
    assert_eq!(ids, [by_name("alpha"), by_name("echo")], "golf is disabled");
    assert_eq!(total, 2);
    a_limit_in_a_scope(&db, &store, order).await;

    let restricted = async |filter: &AccountFilter| {
        let mut kept: Vec<AccountId> = product_role::Entity::find()
            .filter(filter.restrict(product_role::Column::AccountId))
            .all(&db)
            .await
            .expect("the product's query")
            .into_iter()
            .map(|row| AccountId::new(row.account_id))
            .collect();
        kept.sort();
        kept
    };
    let mut live = vec![
        by_name("echo"),
        by_name("alpha"),
        by_name("golf"),
        by_name("foxtrot"),
    ];
    live.sort();
    assert_eq!(
        restricted(&AccountFilter::default()).await,
        live,
        "live: not the deleted one, whatever the filter"
    );
    live.retain(|id| *id != by_name("golf"));
    assert_eq!(
        restricted(&active).await,
        live,
        "live and active: not golf either"
    );
    close(database, db).await;
}

/// A scope must not carry its own `LIMIT`: `MySQL` refuses one inside `IN (…)`; the other
/// databases apply it.
async fn a_limit_in_a_scope(db: &DatabaseConnection, store: &AccountStore, order: AccountOrder) {
    let limited = AccountScope::ids(
        product_role::Entity::find()
            .filter(product_role::Column::Role.eq("admin"))
            .limit(1),
        product_role::Column::AccountId,
    );
    let page = store
        .page_in(
            db,
            AccountPageQuery {
                filter: &AccountFilter::default(),
                scope: Some(limited),
                order,
                limit: PageLimit::new(10, u64::MAX),
                cursor: None,
            },
        )
        .await;
    if db.get_database_backend() == DatabaseBackend::MySql {
        assert!(
            matches!(page, Err(AccountStoreError::Database(_))),
            "MySQL refuses a LIMIT inside IN: {page:?}"
        );
    } else {
        assert_eq!(page.expect("page").items.len(), 1);
    }
}

/// Deleted accounts page by deletion time, newest first, with the id breaking ties; labels name
/// live and deleted accounts alike and leave unknown ids out.
pub(super) async fn deleted_accounts_page_and_label(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let accounts = seven(&db, &store, &clock).await;
    let doomed: Vec<AccountId> = accounts.iter().take(3).map(Account::id).collect();
    // Deletion times written through a bound value, in the format the store writes and compares.
    for (id, deleted_at) in doomed.iter().zip([T0 + 100, T0 + 200, T0 + 200]) {
        mark_deleted(&db, *id).await;
        let backend = db.get_database_backend();
        let placeholder = match backend {
            DatabaseBackend::Postgres => "$1",
            _ => "?",
        };
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            format!("UPDATE {TABLE} SET deleted_at = {placeholder} WHERE id = {id}"),
            [at(deleted_at).into()],
        ))
        .await
        .expect("deletion time");
    }
    let mut seen = Vec::new();
    let mut cursor: Option<DeletedCursor> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages <= 10, "the cursor moves on: {seen:?}");
        let page = store
            .page_deleted(PageLimit::new(1, u64::MAX), cursor.as_ref())
            .await
            .expect("deleted page");
        assert_eq!(page.total, 4, "three here and the one `seven` deleted");
        seen.extend(page.items.iter().map(|entry| match entry {
            DeletedEntry::Account(account) => account.id(),
            DeletedEntry::Unreadable(row) => panic!("every row reads: {row:?}"),
        }));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let mut march = [doomed[1], doomed[2]];
    march.sort();
    march.reverse();
    assert_eq!(
        seen[..2],
        march[..],
        "the later deletion, the larger id first"
    );
    assert_eq!(seen[2], doomed[0], "then the earlier deletion");
    assert_eq!(seen.len(), 4);

    let live = accounts[3].id();
    let labels = store
        .labels_in(&db, &[live, doomed[0], AccountId::new(9_999)])
        .await
        .expect("labels")
        .items;
    let mut expected = vec![
        AccountLabel {
            id: doomed[0],
            public_id: accounts[0].public_id(),
            username: accounts[0].username().to_owned(),
            deleted: true,
        },
        AccountLabel {
            id: live,
            public_id: accounts[3].public_id(),
            username: accounts[3].username().to_owned(),
            deleted: false,
        },
    ];
    expected.sort_by_key(|label| label.id);
    assert_eq!(labels, expected);
    assert!(!format!("{labels:?}").contains(accounts[3].username()));
    close(database, db).await;
}
