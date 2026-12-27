//! The list reads: many accounts by id, counts, keyset pages of live and of deleted accounts, and
//! labels for history.

use std::num::NonZeroUsize;

use aster_forge_api::{CursorPage, PageLimit, SortOrder};
use aster_forge_db::bind_limit::items_per_statement;
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};
use aster_forge_db::transaction::with_read_snapshot;
use sea_orm::ExprTrait as _;
use sea_orm::sea_query::{Expr, IntoColumnRef, LikeExpr, Query};
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait, DatabaseConnection, EntityTrait as _,
    PaginatorTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _, Select,
};

use super::entity::{Column, Entity, Model};
use super::live;
use crate::AccountId;
use crate::accounts::error::{AccountStoreError, CorruptValue, Result};
use crate::accounts::list::{
    AccountCursor, AccountFilter, AccountLabel, AccountOrder, AccountPage, AccountPageQuery,
    AccountScope, AccountSortKey, AccountSortValue, AccountsRead, DeletedCursor, DeletedEntry,
    PAGE_LIMIT_MAX, SearchFields, UnreadableAccount,
};
use crate::accounts::model::{Account, DeletedAccount};

/// The deleted accounts: the start of their page, and of nothing else.
fn deleted() -> Select<Entity> {
    Entity::find().filter(Column::DeletedAt.is_not_null())
}

/// The filter's conditions over the account table (the live filter is the caller's).
fn condition(filter: &AccountFilter) -> Condition {
    let mut condition = Condition::all();
    if let Some(status) = filter.status {
        condition = condition.add(Column::Status.eq(status.as_str()));
    }
    if let Some(standing) = filter.standing {
        condition = condition.add(Column::EmailStanding.eq(standing.as_str()));
    }
    if let Some(search) = &filter.search {
        let pattern = format!(
            "%{}%",
            aster_forge_db::search_query::escape_like_query(&search.term)
        );
        let like =
            |column: Column| Expr::col(column).like(LikeExpr::new(pattern.clone()).escape('\\'));
        condition = condition.add(match search.fields {
            SearchFields::Username => Condition::all().add(like(Column::Username)),
            SearchFields::UsernameOrEmail => Condition::any()
                .add(like(Column::Username))
                .add(like(Column::Email)),
        });
    }
    condition
}

/// `column IN (SELECT id FROM <accounts> WHERE <live> AND <filter>)`.
pub(in crate::accounts) fn restrict(
    filter: &AccountFilter,
    column: impl IntoColumnRef,
) -> Condition {
    let ids = Query::select()
        .column(Column::Id)
        .from(Entity)
        .and_where(Column::DeletedAt.is_null())
        .cond_where(condition(filter))
        .to_owned();
    Condition::all().add(Expr::col(column).in_subquery(ids))
}

/// How many ids one `IN (..)` statement takes on `conn`'s backend.
fn chunk_size(conn: &impl ConnectionTrait) -> usize {
    items_per_statement(conn.get_database_backend(), NonZeroUsize::MIN).get()
}

/// The ids among `ids` of live accounts, in as many statements as the bind limit needs: the one
/// definition of "live" for the other domains of the crate (the TOTP import).
#[cfg(all(feature = "mfa", feature = "migrations"))]
pub(crate) async fn live_ids(
    db: &aster_forge_db_migration::PreflightConnection<'_>,
    ids: &[AccountId],
) -> std::result::Result<std::collections::BTreeSet<i64>, sea_orm::DbErr> {
    use sea_orm::QueryTrait as _;

    let backend = db.backend();
    let mut live_ids = std::collections::BTreeSet::new();
    for chunk in ids.chunks(items_per_statement(backend, NonZeroUsize::MIN).get()) {
        let select = live()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.is_in(chunk.iter().map(|id| id.get())));
        for row in db.query_all(select.build(backend)).await? {
            live_ids.insert(row.try_get_by_index(0)?);
        }
    }
    Ok(live_ids)
}

/// The live accounts among `ids`, in id order, in as many statements as the bind limit needs.
pub(in crate::accounts) async fn find_many(
    conn: &impl ConnectionTrait,
    ids: &[AccountId],
) -> Result<AccountsRead<Account>> {
    let mut rows = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(chunk_size(conn)) {
        rows.extend(
            live()
                .filter(Column::Id.is_in(chunk.iter().map(|id| id.get())))
                .all(conn)
                .await?,
        );
    }
    rows.sort_by_key(|row| row.id);
    rows.dedup_by_key(|row| row.id);
    let (items, unreadable) = readable(rows, Account::try_from);
    Ok(AccountsRead { items, unreadable })
}

/// The rows as `T`, in order, and the rows that hold a value the store never writes, set aside
/// with a warning naming the account and the column.
fn readable<T>(
    rows: Vec<Model>,
    read: impl Fn(Model) -> Result<T>,
) -> (Vec<T>, Vec<UnreadableAccount>) {
    let mut items = Vec::with_capacity(rows.len());
    let mut unreadable = Vec::new();
    for row in rows {
        match read_row(row, &read) {
            Ok(item) => items.push(item),
            Err(row) => unreadable.push(row),
        }
    }
    (items, unreadable)
}

/// The row as `T`, or, when it holds a value the store never writes, the account and the column,
/// with a warning naming both.
fn read_row<T>(
    row: Model,
    read: impl Fn(Model) -> Result<T>,
) -> std::result::Result<T, UnreadableAccount> {
    let id = AccountId::new(row.id);
    read(row).map_err(|error| {
        let column = match error {
            AccountStoreError::CorruptRow { column, .. } => column,
            AccountStoreError::SessionVersionExhausted { .. }
            | AccountStoreError::GeneratedKeyTaken
            | AccountStoreError::CursorOrderMismatch { .. }
            | AccountStoreError::Clock(_)
            | AccountStoreError::AfterInsert(_)
            | AccountStoreError::ClaimLost
            | AccountStoreError::LifecycleMismatch
            | AccountStoreError::Database(_)
            | AccountStoreError::Signing(_) => "row",
            #[cfg(feature = "invitations")]
            AccountStoreError::CorruptInvitation { .. } => "row",
        };
        aster_forge_logging::warn!(
            account = id.get(),
            column,
            "an account row holds a value the store never writes; it is set aside"
        );
        UnreadableAccount {
            account: id,
            column,
        }
    })
}

/// The live accounts the filter and the scope keep.
fn kept(filter: &AccountFilter, scope: Option<AccountScope>) -> Select<Entity> {
    let kept = live().filter(condition(filter));
    match scope {
        Some(scope) => kept.filter(Column::Id.in_subquery(scope.into_select())),
        None => kept,
    }
}

/// How many live accounts the filter and the scope keep.
pub(in crate::accounts) async fn count(
    conn: &impl ConnectionTrait,
    filter: &AccountFilter,
    scope: Option<AccountScope>,
) -> Result<u64> {
    Ok(kept(filter, scope).count(conn).await?)
}

/// `query` ordered by `order` and continued strictly after `cursor`.
fn keyset(
    query: Select<Entity>,
    order: AccountOrder,
    cursor: Option<&AccountCursor>,
) -> Select<Entity> {
    let query = match cursor {
        None => query,
        Some(cursor) => query.filter(after(cursor)),
    };
    let column = match order.key {
        AccountSortKey::Id => return order_by_column(query, Column::Id, order.direction),
        AccountSortKey::Username => Column::Username,
        AccountSortKey::Email => {
            // A row without an address sorts after every address ascending and before every
            // address descending, on every database.
            return order_by_column_with_nulls(
                query,
                Column::Email,
                order.direction,
                email_null_placement(order.direction),
                Column::Id,
            );
        }
        AccountSortKey::Status => Column::Status,
        AccountSortKey::CreatedAt => Column::CreatedAt,
    };
    order_by_column_with_id(query, column, order.direction, Column::Id)
}

/// A row without an address sorts after every address ascending (`NULLS LAST`) and before every
/// address descending (`NULLS FIRST`): `NULL` counts as greater than every value.
const fn email_null_placement(direction: SortOrder) -> NullPlacement {
    match direction {
        SortOrder::Asc => NullPlacement::Last,
        SortOrder::Desc => NullPlacement::First,
    }
}

/// The rows strictly after `cursor` in its order, the id breaking ties.
fn after(cursor: &AccountCursor) -> Condition {
    let (id, direction) = (cursor.id.get(), cursor.direction);
    match &cursor.value {
        AccountSortValue::Id => after_id(Column::Id, id, direction),
        AccountSortValue::Username(value) => {
            after_value(Column::Username, Column::Id, value.clone(), id, direction)
        }
        AccountSortValue::Status(value) => {
            after_value(Column::Status, Column::Id, value.clone(), id, direction)
        }
        AccountSortValue::CreatedAt(value) => {
            after_value(Column::CreatedAt, Column::Id, *value, id, direction)
        }
        AccountSortValue::Email(value) => after_optional_value(
            Column::Email,
            Column::Id,
            value.clone(),
            id,
            direction,
            email_null_placement(direction),
        ),
    }
}

/// One keyset page of the live accounts the filter and scope keep, on `conn`; it counts nothing.
pub(in crate::accounts) async fn page(
    conn: &impl ConnectionTrait,
    query: AccountPageQuery<'_>,
) -> Result<AccountPage> {
    if let Some(cursor) = query.cursor
        && cursor.order() != query.order
    {
        return Err(AccountStoreError::CursorOrderMismatch {
            cursor: cursor.order(),
            query: query.order,
        });
    }
    let limit = query.limit.at_most(PAGE_LIMIT_MAX);
    let mut rows = keyset(kept(query.filter, query.scope), query.order, query.cursor)
        .limit(limit.overfetch())
        .all(conn)
        .await?;
    let has_more = u64::try_from(rows.len()).unwrap_or(u64::MAX) > limit.get();
    rows.truncate(usize::try_from(limit.get()).unwrap_or(usize::MAX));
    // The next page starts after the last row read, readable or not, from its stored sort value,
    // so an unreadable row never stops the paging.
    let next_cursor = rows
        .last()
        .filter(|_| has_more)
        .map(|row| cursor_of_row(query.order, row));
    let (items, unreadable) = readable(rows, Account::try_from);
    Ok(AccountPage {
        items,
        unreadable,
        next_cursor,
    })
}

/// The position of a row in `order`, from its stored sort value.
fn cursor_of_row(order: AccountOrder, row: &Model) -> AccountCursor {
    let value = match order.key {
        AccountSortKey::Id => AccountSortValue::Id,
        AccountSortKey::Username => AccountSortValue::Username(row.username.clone()),
        AccountSortKey::Email => AccountSortValue::Email(row.email.clone()),
        AccountSortKey::Status => AccountSortValue::Status(row.status.clone()),
        AccountSortKey::CreatedAt => AccountSortValue::CreatedAt(row.created_at),
    };
    AccountCursor {
        direction: order.direction,
        value,
        id: AccountId::new(row.id),
    }
}

/// One page of deleted accounts, newest deletion first, and their total, read in one snapshot.
pub(in crate::accounts) async fn page_deleted(
    db: &DatabaseConnection,
    limit: PageLimit,
    cursor: Option<&DeletedCursor>,
) -> Result<CursorPage<DeletedEntry, DeletedCursor>> {
    let limit = limit.at_most(PAGE_LIMIT_MAX);
    let mut query = deleted();
    if let Some(cursor) = cursor {
        query = query.filter(
            Condition::any()
                .add(Column::DeletedAt.lt(cursor.deleted_at))
                .add(
                    Condition::all()
                        .add(Column::DeletedAt.eq(cursor.deleted_at))
                        .add(Column::Id.lt(cursor.id.get())),
                ),
        );
    }
    let page = query
        .order_by_desc(Column::DeletedAt)
        .order_by_desc(Column::Id)
        .limit(limit.overfetch());
    let (total, rows) = with_read_snapshot(db, async |snapshot| {
        let total = deleted().count(snapshot).await?;
        Ok::<_, AccountStoreError>((total, page.all(snapshot).await?))
    })
    .await?;
    // From the last row read, readable or not (`deleted()` keeps only rows with a deletion time).
    let page = CursorPage::from_overfetch(rows, total, limit, |last| {
        last.deleted_at.map(|deleted_at| DeletedCursor {
            deleted_at,
            id: AccountId::new(last.id),
        })
    });
    let entries = page
        .items
        .into_iter()
        .map(|row| match read_row(row, DeletedAccount::try_from) {
            Ok(account) => DeletedEntry::Account(account),
            Err(unreadable) => DeletedEntry::Unreadable(unreadable),
        })
        .collect();
    Ok(CursorPage::new(
        entries,
        page.total,
        page.limit,
        page.next_cursor.flatten(),
    ))
}

/// The labels of the accounts among `ids`, live or deleted, in id order.
pub(in crate::accounts) async fn labels(
    conn: &impl ConnectionTrait,
    ids: &[AccountId],
) -> Result<AccountsRead<AccountLabel>> {
    let mut rows: Vec<Model> = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(chunk_size(conn)) {
        rows.extend(
            Entity::find()
                .filter(Column::Id.is_in(chunk.iter().map(|id| id.get())))
                .all(conn)
                .await?,
        );
    }
    rows.sort_by_key(|row| row.id);
    rows.dedup_by_key(|row| row.id);
    let (items, unreadable) = readable(rows, |row| {
        let id = AccountId::new(row.id);
        Ok(AccountLabel {
            id,
            public_id: row
                .public_id
                .parse()
                .map_err(|error| AccountStoreError::CorruptRow {
                    account: id,
                    column: "public_id",
                    problem: CorruptValue::PublicId(error),
                })?,
            username: row.username,
            deleted: row.deleted_at.is_some(),
        })
    });
    Ok(AccountsRead { items, unreadable })
}
