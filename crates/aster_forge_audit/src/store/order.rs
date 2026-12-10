//! The orders audit reads page in, the cursor that marks a position in one, and the one keyset
//! query every paged read is built on: the cursor listing, the created-at range scan and the CSV
//! export.
//!
//! Ordering is total: the sort key, then `id` in the same direction. The nullable keys sort
//! `NULL` last in both directions. A page continues strictly after its cursor (keyset
//! pagination, never `OFFSET`), so each page costs one bounded query however deep it is.

use aster_forge_api::SortOrder;
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, Select};

use super::AuditLogEntry;
use super::entity::{Column, Entity};

/// The column audit logs are sorted by; ties are broken by `id` in the same direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditLogSortKey {
    /// The row id alone.
    Id,
    /// The creation time.
    CreatedAt,
    /// The actor user id.
    UserId,
    /// The action wire value.
    Action,
    /// The entity type wire value.
    EntityType,
    /// The entity display name; rows without one come last in both directions.
    EntityName,
    /// The client IP; rows without one come last in both directions.
    IpAddress,
}

/// The order of an audit log read: a sort key and its direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogOrder {
    /// The sort key.
    pub key: AuditLogSortKey,
    /// The direction of the key and of the `id` tiebreaker.
    pub direction: SortOrder,
}

impl Default for AuditLogOrder {
    /// Newest first: `created_at`, then `id`, descending.
    fn default() -> Self {
        Self {
            key: AuditLogSortKey::CreatedAt,
            direction: SortOrder::Desc,
        }
    }
}

/// A row's value of one [`AuditLogSortKey`]: where the row sorts before its id breaks the tie.
/// The variant names the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditLogSortValue {
    /// [`AuditLogSortKey::Id`]: the id alone orders the rows, so there is no other value.
    Id,
    /// [`AuditLogSortKey::CreatedAt`].
    CreatedAt(DateTime<Utc>),
    /// [`AuditLogSortKey::UserId`].
    UserId(i64),
    /// [`AuditLogSortKey::Action`].
    Action(String),
    /// [`AuditLogSortKey::EntityType`].
    EntityType(String),
    /// [`AuditLogSortKey::EntityName`]; `None` for a row without one (they sort last).
    EntityName(Option<String>),
    /// [`AuditLogSortKey::IpAddress`]; `None` for a row without one (they sort last).
    IpAddress(Option<String>),
}

impl AuditLogSortValue {
    /// The key this is a value of.
    #[must_use]
    pub const fn key(&self) -> AuditLogSortKey {
        match self {
            Self::Id => AuditLogSortKey::Id,
            Self::CreatedAt(_) => AuditLogSortKey::CreatedAt,
            Self::UserId(_) => AuditLogSortKey::UserId,
            Self::Action(_) => AuditLogSortKey::Action,
            Self::EntityType(_) => AuditLogSortKey::EntityType,
            Self::EntityName(_) => AuditLogSortKey::EntityName,
            Self::IpAddress(_) => AuditLogSortKey::IpAddress,
        }
    }

    /// `entry`'s value of `key`.
    fn of(key: AuditLogSortKey, entry: &AuditLogEntry) -> Self {
        match key {
            AuditLogSortKey::Id => Self::Id,
            AuditLogSortKey::CreatedAt => Self::CreatedAt(entry.created_at),
            AuditLogSortKey::UserId => Self::UserId(entry.user_id),
            AuditLogSortKey::Action => Self::Action(entry.action.clone()),
            AuditLogSortKey::EntityType => Self::EntityType(entry.entity_type.clone()),
            AuditLogSortKey::EntityName => Self::EntityName(entry.entity_name.clone()),
            AuditLogSortKey::IpAddress => Self::IpAddress(entry.ip_address.clone()),
        }
    }
}

/// A position in one [`AuditLogOrder`]: the next page holds the rows strictly after the row whose
/// sort value is `value` and whose id is `id`, in that order.
///
/// The order is part of the cursor ([`Self::order`]): `value` names the key, `direction` the
/// direction. A cursor is valid only for the order it was made in;
/// [`AuditLogStore::find_with_filters_cursor`](super::AuditLogStore::find_with_filters_cursor)
/// refuses it under another one. The store returns the next page's cursor
/// ([`AuditLogPage::next_cursor`](super::AuditLogPage::next_cursor)); a product that sends it to
/// a client encodes the three fields and builds the cursor from them again when the client sends
/// it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogCursor {
    /// The direction of the order the cursor belongs to.
    pub direction: SortOrder,
    /// The sort value of the last row the previous page returned.
    pub value: AuditLogSortValue,
    /// The id of that row.
    pub id: i64,
}

impl AuditLogCursor {
    /// The position of `entry` in `order`.
    pub(crate) fn at(order: AuditLogOrder, entry: &AuditLogEntry) -> Self {
        Self {
            direction: order.direction,
            value: AuditLogSortValue::of(order.key, entry),
            id: entry.id,
        }
    }

    /// The order this cursor is a position in.
    #[must_use]
    pub const fn order(&self) -> AuditLogOrder {
        AuditLogOrder {
            key: self.value.key(),
            direction: self.direction,
        }
    }
}

/// The rows matching `condition`, in `order`, strictly after `cursor`: the keyset query every
/// paged read limits. `cursor` is a position in `order`; callers check that before.
pub(crate) fn keyset(
    condition: Condition,
    order: AuditLogOrder,
    cursor: Option<&AuditLogCursor>,
) -> Select<Entity> {
    let mut query = Entity::find().filter(condition);
    if let Some(cursor) = cursor {
        debug_assert_eq!(cursor.order(), order, "a cursor pages in its own order");
        query = query.filter(after(cursor));
    }
    ordered(query, order)
}

/// `query` in `order`: the key (nullable keys `NULL` last), then `id`, in one direction.
fn ordered(mut query: Select<Entity>, order: AuditLogOrder) -> Select<Entity> {
    let column = match order.key {
        AuditLogSortKey::Id => return order_by_column(query, Column::Id, order.direction),
        AuditLogSortKey::CreatedAt => Column::CreatedAt,
        AuditLogSortKey::UserId => Column::UserId,
        AuditLogSortKey::Action => Column::Action,
        AuditLogSortKey::EntityType => Column::EntityType,
        AuditLogSortKey::EntityName => {
            query = query.order_by_asc(Column::EntityName.is_null());
            Column::EntityName
        }
        AuditLogSortKey::IpAddress => {
            query = query.order_by_asc(Column::IpAddress.is_null());
            Column::IpAddress
        }
    };
    order_by_column_with_id(query, column, order.direction, Column::Id)
}

/// The rows strictly after `cursor` in its order.
fn after(cursor: &AuditLogCursor) -> Condition {
    let (direction, id) = (cursor.direction, cursor.id);
    match &cursor.value {
        AuditLogSortValue::Id => id_after(id, direction),
        AuditLogSortValue::CreatedAt(value) => {
            value_after(Column::CreatedAt, *value, id, direction)
        }
        AuditLogSortValue::UserId(value) => value_after(Column::UserId, *value, id, direction),
        AuditLogSortValue::Action(value) => {
            value_after(Column::Action, value.as_str(), id, direction)
        }
        AuditLogSortValue::EntityType(value) => {
            value_after(Column::EntityType, value.as_str(), id, direction)
        }
        AuditLogSortValue::EntityName(value) => {
            nullable_after(Column::EntityName, value.as_deref(), id, direction)
        }
        AuditLogSortValue::IpAddress(value) => {
            nullable_after(Column::IpAddress, value.as_deref(), id, direction)
        }
    }
}

fn id_after(id: i64, direction: SortOrder) -> Condition {
    Condition::all().add(match direction {
        SortOrder::Asc => Column::Id.gt(id),
        SortOrder::Desc => Column::Id.lt(id),
    })
}

/// After `(value, id)` on a non-null key.
fn value_after<V>(column: Column, value: V, id: i64, direction: SortOrder) -> Condition
where
    V: Clone + Into<sea_orm::Value>,
{
    let beyond = match direction {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    Condition::any().add(beyond).add(
        Condition::all()
            .add(column.eq(value))
            .add(id_after(id, direction)),
    )
}

/// After `(value, id)` on a nullable key whose `NULL`s come last.
fn nullable_after(column: Column, value: Option<&str>, id: i64, direction: SortOrder) -> Condition {
    let Some(value) = value else {
        // Among the trailing NULLs: only the later ids remain.
        return Condition::all()
            .add(column.is_null())
            .add(id_after(id, direction));
    };
    let beyond = match direction {
        SortOrder::Asc => column.gt(value),
        SortOrder::Desc => column.lt(value),
    };
    Condition::any().add(column.is_null()).add(beyond).add(
        Condition::all()
            .add(column.eq(value))
            .add(id_after(id, direction)),
    )
}
