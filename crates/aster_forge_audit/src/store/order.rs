//! The orders audit reads page in, the cursor that marks a position in one, and the one keyset
//! query every paged read is built on: the cursor listing, the created-at range scan and the CSV
//! export.
//!
//! Ordering is total: the sort key, then `id` in the same direction. The nullable keys sort
//! `NULL` last in both directions. A page continues strictly after its cursor (keyset
//! pagination, never `OFFSET`), so each page costs one bounded query however deep it is.

use aster_forge_api::SortOrder;
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};
use chrono::{DateTime, Utc};
use sea_orm::{Condition, EntityTrait, QueryFilter, Select};
use serde::{Deserialize, Serialize};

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
///
/// The serde shape is `{"key": "<variant in snake_case>", "value": <the value>}`, with `value`
/// absent for [`Self::Id`]: the wire form of an [`AuditLogCursor`]'s `value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "key", content = "value", rename_all = "snake_case")]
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
/// (the page's `next_cursor`); a product that sends it to a client serializes the cursor with
/// serde (`{"direction": ..., "value": ..., "id": ...}`) and deserializes it back.
///
/// Deserialization checks structure only, like every cursor: an unknown key, a missing field
/// or a value a backend cannot store fails here, and the order check is the store's
/// ([`AuditLogQueryError::CursorOrderMismatch`](super::AuditLogQueryError::CursorOrderMismatch)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
fn ordered(query: Select<Entity>, order: AuditLogOrder) -> Select<Entity> {
    let column = match order.key {
        AuditLogSortKey::Id => return order_by_column(query, Column::Id, order.direction),
        AuditLogSortKey::CreatedAt => Column::CreatedAt,
        AuditLogSortKey::UserId => Column::UserId,
        AuditLogSortKey::Action => Column::Action,
        AuditLogSortKey::EntityType => Column::EntityType,
        AuditLogSortKey::EntityName => {
            return order_by_column_with_nulls(
                query,
                Column::EntityName,
                order.direction,
                NullPlacement::Last,
                Column::Id,
            );
        }
        AuditLogSortKey::IpAddress => {
            return order_by_column_with_nulls(
                query,
                Column::IpAddress,
                order.direction,
                NullPlacement::Last,
                Column::Id,
            );
        }
    };
    order_by_column_with_id(query, column, order.direction, Column::Id)
}

/// The rows strictly after `cursor` in its order.
fn after(cursor: &AuditLogCursor) -> Condition {
    let (direction, id) = (cursor.direction, cursor.id);
    match &cursor.value {
        AuditLogSortValue::Id => after_id(Column::Id, id, direction),
        AuditLogSortValue::CreatedAt(value) => {
            after_value(Column::CreatedAt, Column::Id, *value, id, direction)
        }
        AuditLogSortValue::UserId(value) => {
            after_value(Column::UserId, Column::Id, *value, id, direction)
        }
        AuditLogSortValue::Action(value) => {
            after_value(Column::Action, Column::Id, value.as_str(), id, direction)
        }
        AuditLogSortValue::EntityType(value) => after_value(
            Column::EntityType,
            Column::Id,
            value.as_str(),
            id,
            direction,
        ),
        AuditLogSortValue::EntityName(value) => after_optional_value(
            Column::EntityName,
            Column::Id,
            value.as_deref(),
            id,
            direction,
            NullPlacement::Last,
        ),
        AuditLogSortValue::IpAddress(value) => after_optional_value(
            Column::IpAddress,
            Column::Id,
            value.as_deref(),
            id,
            direction,
            NullPlacement::Last,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{AuditLogCursor, AuditLogOrder, AuditLogSortKey, AuditLogSortValue};
    use aster_forge_api::SortOrder;
    use chrono::{DateTime, Utc};

    fn cursor(direction: SortOrder, value: AuditLogSortValue, id: i64) -> AuditLogCursor {
        AuditLogCursor {
            direction,
            value,
            id,
        }
    }

    /// The wire shape is a contract: the three fields, `value` tagged by its key in `snake_case`,
    /// `created_at` as RFC 3339 UTC. Deserializing restores the cursor and its order.
    #[test]
    fn cursor_serializes_to_a_stable_wire_shape_and_round_trips() {
        let created_at = DateTime::<Utc>::from_timestamp(1_787_227_200, 0).expect("time");
        assert_eq!(
            serde_json::to_string(&cursor(
                SortOrder::Desc,
                AuditLogSortValue::CreatedAt(created_at),
                7,
            ))
            .unwrap(),
            r#"{"direction":"desc","value":{"key":"created_at","value":"2026-08-20T12:00:00Z"},"id":7}"#
        );
        assert_eq!(
            serde_json::to_string(&cursor(SortOrder::Asc, AuditLogSortValue::Id, 1)).unwrap(),
            r#"{"direction":"asc","value":{"key":"id"},"id":1}"#
        );

        let cursors = [
            cursor(SortOrder::Asc, AuditLogSortValue::Id, 1),
            cursor(SortOrder::Desc, AuditLogSortValue::CreatedAt(created_at), 2),
            cursor(SortOrder::Asc, AuditLogSortValue::UserId(0), 3),
            cursor(
                SortOrder::Asc,
                AuditLogSortValue::Action("user.login".to_owned()),
                4,
            ),
            cursor(
                SortOrder::Desc,
                AuditLogSortValue::EntityType("file".to_owned()),
                5,
            ),
            cursor(
                SortOrder::Asc,
                AuditLogSortValue::EntityName(Some("名字".to_owned())),
                6,
            ),
            cursor(SortOrder::Desc, AuditLogSortValue::EntityName(None), 7),
            cursor(
                SortOrder::Asc,
                AuditLogSortValue::IpAddress(Some("127.0.0.1".to_owned())),
                8,
            ),
            cursor(SortOrder::Desc, AuditLogSortValue::IpAddress(None), 9),
        ];
        for expected in cursors {
            let wire = serde_json::to_string(&expected).unwrap();
            let decoded: AuditLogCursor = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, expected, "{wire}");
            assert_eq!(
                decoded.order(),
                AuditLogOrder {
                    key: expected.value.key(),
                    direction: expected.direction,
                }
            );
        }
        assert_eq!(AuditLogSortValue::UserId(0).key(), AuditLogSortKey::UserId);
        assert!(
            serde_json::from_str::<AuditLogCursor>(
                r#"{"direction":"asc","value":{"key":"unknown"}}"#
            )
            .is_err()
        );
    }
}
