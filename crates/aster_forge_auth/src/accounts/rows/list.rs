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
    AccountSortKey, AccountSortValue, DeletedCursor, DeletedPage, PAGE_LIMIT_MAX, SearchFields,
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

/// The live accounts among `ids`, in id order, in as many statements as the bind limit needs.
pub(in crate::accounts) async fn find_many(
    conn: &impl ConnectionTrait,
    ids: &[AccountId],
) -> Result<Vec<Account>> {
    let mut accounts = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(chunk_size(conn)) {
        let rows = live()
            .filter(Column::Id.is_in(chunk.iter().map(|id| id.get())))
            .all(conn)
            .await?;
        for row in rows {
            accounts.push(Account::try_from(row)?);
        }
    }
    accounts.sort_by_key(Account::id);
    accounts.dedup_by_key(|account| account.id());
    Ok(accounts)
}

/// How many live accounts the filter keeps.
pub(in crate::accounts) async fn count(
    conn: &impl ConnectionTrait,
    filter: &AccountFilter,
) -> Result<u64> {
    Ok(live().filter(condition(filter)).count(conn).await?)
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

/// One keyset page of live accounts, and the total the filter and scope keep, on `conn`.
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
    let mut kept = live().filter(condition(query.filter));
    if let Some(scope) = query.scope {
        kept = kept.filter(Column::Id.in_subquery(scope.into_select()));
    }
    let limit = query.limit.clamp(1, PAGE_LIMIT_MAX);
    let total = kept.clone().count(conn).await?;
    let rows = keyset(kept, query.order, query.cursor)
        .limit(limit.saturating_add(1))
        .all(conn)
        .await?;
    let mut items = rows
        .into_iter()
        .map(Account::try_from)
        .collect::<Result<Vec<_>>>()?;
    let has_more = u64::try_from(items.len()).unwrap_or(u64::MAX) > limit;
    items.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let next_cursor = items
        .last()
        .filter(|_| has_more)
        .map(|last| AccountCursor::at(query.order, last));
    Ok(AccountPage {
        items,
        total,
        next_cursor,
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
    let rows = query
        .order_by_desc(Column::DeletedAt)
        .order_by_desc(Column::Id)
        .limit(limit.saturating_add(1))
        .all(conn)
        .await?;
    let mut items = rows
        .into_iter()
        .map(DeletedAccount::try_from)
        .collect::<Result<Vec<_>>>()?;
    let has_more = u64::try_from(items.len()).unwrap_or(u64::MAX) > limit;
    items.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let next_cursor = items.last().filter(|_| has_more).map(|last| DeletedCursor {
        deleted_at: last.deleted_at(),
        id: last.id(),
    });
    Ok(DeletedPage {
        items,
        total,
        next_cursor,
    })
}

/// The labels of the accounts among `ids`, live or deleted, in id order.
pub(in crate::accounts) async fn labels(
    conn: &impl ConnectionTrait,
    ids: &[AccountId],
) -> Result<Vec<AccountLabel>> {
    let mut labels = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(chunk_size(conn)) {
        let rows: Vec<Model> = Entity::find()
            .filter(Column::Id.is_in(chunk.iter().map(|id| id.get())))
            .all(conn)
            .await?;
        for row in rows {
            let id = AccountId::new(row.id);
            labels.push(AccountLabel {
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
            });
        }
    }
    labels.sort_by_key(|label| label.id);
    labels.dedup_by_key(|label| label.id);
    Ok(labels)
}
