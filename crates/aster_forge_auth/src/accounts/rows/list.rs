//! The list reads: many accounts by id, counts, keyset pages of live and of deleted accounts, and
//! labels for history.

use std::num::NonZeroUsize;

use aster_forge_db::bind_limit::items_per_statement;
use aster_forge_db::sort::{SortOrder, order_by_column_with_id, order_by_id};
use sea_orm::ExprTrait as _;
use sea_orm::sea_query::{Expr, IntoColumnRef, LikeExpr, Query};
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, Select,
};

use super::entity::{Column, Entity, Model};
use super::live;
use crate::AccountId;
use crate::accounts::error::{AccountStoreError, Result};
use crate::accounts::list::{
    AccountCursor, AccountFilter, AccountLabel, AccountOrder, AccountPage, AccountPageQuery,
    AccountScope, AccountSortKey, AccountSortValue, AccountsRead, DeletedCursor, DeletedPage,
    PAGE_LIMIT_MAX, SearchFields, UnreadableAccount,
};
use crate::accounts::model::{Account, AccountStatus, DeletedAccount};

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
        let id = AccountId::new(row.id);
        match read(row) {
            Ok(item) => items.push(item),
            Err(error) => {
                let column = match error {
                    AccountStoreError::CorruptRow { column, .. } => column,
                    _ => "row",
                };
                aster_forge_logging::warn!(
                    account = id.get(),
                    column,
                    "an account row holds a value the store never writes; it is left out of the list"
                );
                unreadable.push(UnreadableAccount {
                    account: id,
                    column,
                });
            }
        }
    }
    (items, unreadable)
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
    let column = match order.key {
        AccountSortKey::Id => None,
        AccountSortKey::Username => Some(Column::Username),
        AccountSortKey::Email => Some(Column::Email),
        AccountSortKey::Status => Some(Column::Status),
        AccountSortKey::CreatedAt => Some(Column::CreatedAt),
    };
    let query = match cursor {
        None => query,
        Some(cursor) => {
            let id = cursor.id.get();
            let after = |column: Column, value: sea_orm::Value| match order.direction {
                SortOrder::Asc => Condition::any().add(column.gt(value.clone())).add(
                    Condition::all()
                        .add(column.eq(value))
                        .add(Column::Id.gt(id)),
                ),
                SortOrder::Desc => Condition::any().add(column.lt(value.clone())).add(
                    Condition::all()
                        .add(column.eq(value))
                        .add(Column::Id.lt(id)),
                ),
            };
            query.filter(match &cursor.value {
                AccountSortValue::Id => match order.direction {
                    SortOrder::Asc => Condition::all().add(Column::Id.gt(id)),
                    SortOrder::Desc => Condition::all().add(Column::Id.lt(id)),
                },
                AccountSortValue::Username(value) => after(Column::Username, value.clone().into()),
                AccountSortValue::Email(value) => after(Column::Email, value.clone().into()),
                AccountSortValue::Status(value) => after(Column::Status, value.as_str().into()),
                AccountSortValue::CreatedAt(value) => after(Column::CreatedAt, (*value).into()),
            })
        }
    };
    match column {
        None => order_by_id(query, Column::Id, order.direction),
        Some(column) => order_by_column_with_id(query, column, order.direction, Column::Id),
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
    let limit = query.limit.clamp(1, PAGE_LIMIT_MAX);
    let mut rows = keyset(kept(query.filter, query.scope), query.order, query.cursor)
        .limit(limit.saturating_add(1))
        .all(conn)
        .await?;
    let has_more = u64::try_from(rows.len()).unwrap_or(u64::MAX) > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    // The next page starts after the last row read, readable or not, so a corrupt row never
    // stops the paging; only a row whose sort value itself is unusable falls back to the last
    // readable one, and that row is reported again on the next page. A page holding only such
    // rows has no position to continue from and ends the paging; the store never writes them.
    let last_row = rows.last().and_then(|row| cursor_of_row(query.order, row));
    let (items, unreadable) = readable(rows, Account::try_from);
    let next_cursor = if has_more {
        last_row.or_else(|| {
            items
                .last()
                .map(|last| AccountCursor::at(query.order, last))
        })
    } else {
        None
    };
    Ok(AccountPage {
        items,
        unreadable,
        next_cursor,
    })
}

/// The position of a raw row in `order`, when its sort value is one the store writes.
fn cursor_of_row(order: AccountOrder, row: &Model) -> Option<AccountCursor> {
    let value = match order.key {
        AccountSortKey::Id => AccountSortValue::Id,
        AccountSortKey::Username => AccountSortValue::Username(row.username.clone()),
        AccountSortKey::Email => AccountSortValue::Email(row.email.clone()?),
        AccountSortKey::Status => AccountSortValue::Status(match row.status.as_str() {
            "active" => AccountStatus::Active,
            "disabled" => AccountStatus::Disabled,
            _ => return None,
        }),
        AccountSortKey::CreatedAt => AccountSortValue::CreatedAt(row.created_at),
    };
    Some(AccountCursor {
        direction: order.direction,
        value,
        id: AccountId::new(row.id),
    })
}

/// One page of deleted accounts, newest deletion first, and their total, on `conn`.
pub(in crate::accounts) async fn page_deleted(
    conn: &impl ConnectionTrait,
    limit: u64,
    cursor: Option<DeletedCursor>,
) -> Result<DeletedPage> {
    let limit = limit.clamp(1, PAGE_LIMIT_MAX);
    let total = deleted().count(conn).await?;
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
    let mut rows = query
        .order_by_desc(Column::DeletedAt)
        .order_by_desc(Column::Id)
        .limit(limit.saturating_add(1))
        .all(conn)
        .await?;
    let has_more = u64::try_from(rows.len()).unwrap_or(u64::MAX) > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    // From the last row read, readable or not (`deleted()` keeps only rows with a deletion time).
    let next_cursor = rows.last().filter(|_| has_more).and_then(|last| {
        Some(DeletedCursor {
            deleted_at: last.deleted_at?,
            id: AccountId::new(last.id),
        })
    });
    let (items, unreadable) = readable(rows, DeletedAccount::try_from);
    Ok(DeletedPage {
        items,
        unreadable,
        total,
        next_cursor,
    })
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
                .map_err(|_| AccountStoreError::CorruptRow {
                    account: id,
                    column: "public_id",
                })?,
            username: row.username,
            deleted: row.deleted_at.is_some(),
        })
    });
    Ok(AccountsRead { items, unreadable })
}
