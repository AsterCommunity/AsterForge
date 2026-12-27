//! Cursor queries, response shapes, completeness checks and overfetch trimming.
//!
//! A cursor is a client-supplied, unsigned position tuple (`after_id`, `after_created_at`, ...),
//! not an access-control token. Forge checks its structure only; every page's authorization and
//! tenant filtering must run in the store query itself, on every page, never only on the first
//! page or at the handler entry.
use crate::{ApiError, CursorProblem, PageLimit, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};
/// Cursor query for resources ordered by creation time and numeric id.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct CreatedAtCursorQuery {
    /// Cursor creation timestamp.
    pub after_created_at: Option<DateTime<Utc>>,
    /// Cursor numeric id used as a stable tie breaker.
    pub after_id: Option<i64>,
}

/// Cursor query for resources ordered by update time and numeric id.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct UpdatedAtCursorQuery {
    /// Cursor update timestamp.
    pub after_updated_at: Option<DateTime<Utc>>,
    /// Cursor numeric id used as a stable tie breaker.
    pub after_id: Option<i64>,
}

/// Cursor query for a `(value, id)` position on a sortable list, where `after_value` is the
/// endpoint's encoding of the sort column's value of the previous page's last item.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation. [`Self::cursor`] checks structure only, like [`parse_string_id_cursor`].
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct SortValueIdCursorQuery {
    /// Sort value of the previous page's last item, encoded by the endpoint.
    pub after_value: Option<String>,
    /// Tie-breaker numeric id of the previous page's last item.
    pub after_id: Option<i64>,
}

impl SortValueIdCursorQuery {
    /// Validates the query as a `(value, id)` cursor, or `None` on the first page.
    ///
    /// # Errors
    ///
    /// Returns an [`ApiError::InvalidCursor`] naming `cursor` when only one part is present,
    /// the value is blank, or the id is not positive.
    pub fn cursor(&self, cursor: &'static str) -> Result<Option<(String, i64)>> {
        parse_string_id_cursor(self.after_value.clone(), self.after_id, cursor)
    }
}

/// Cursor query for a list ordered by id alone.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation. [`Self::cursor`] checks structure only, like [`parse_id_cursor`].
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct IdCursorQuery {
    /// Id of the previous page's last item.
    pub after_id: Option<i64>,
}

impl IdCursorQuery {
    /// Validates the query as an id cursor, or `None` on the first page.
    ///
    /// # Errors
    ///
    /// Returns an [`ApiError::InvalidCursor`] naming `cursor` when the id is not positive.
    pub fn cursor(&self, cursor: &'static str) -> Result<Option<i64>> {
        parse_id_cursor(self.after_id, cursor)
    }
}

/// Cursor query for a `(sort_order, name, id)` position on manually ordered named lists.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation. [`Self::cursor`] checks structure only, like
/// [`parse_sort_order_name_id_cursor`].
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct SortOrderNameIdCursorQuery {
    /// Sort-order value of the previous page's last item.
    pub after_sort_order: Option<i32>,
    /// Name of the previous page's last item.
    pub after_name: Option<String>,
    /// Tie-breaker numeric id of the previous page's last item.
    pub after_id: Option<i64>,
}

impl SortOrderNameIdCursorQuery {
    /// Validates the query as a `(sort_order, name, id)` cursor, or `None` on the first page.
    ///
    /// # Errors
    ///
    /// Returns an [`ApiError::InvalidCursor`] naming `cursor` when the tuple is incomplete, the
    /// name is blank, or the id is not positive.
    pub fn cursor(&self, cursor: &'static str) -> Result<Option<(i32, String, i64)>> {
        parse_sort_order_name_id_cursor(
            self.after_sort_order,
            self.after_name.clone(),
            self.after_id,
            cursor,
        )
    }
}

/// One page of a cursor listing. Cursor positions are client-supplied and are not an
/// authorization boundary: apply tenant and permission filtering in the store query on every
/// page.
// This doc comment is the OpenAPI description of every `CursorPage_*` schema, so it stays
// API-facing; the store-side contract is on `from_overfetch`.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct CursorPage<T, C> {
    /// Items in the current page.
    pub items: Vec<T>,
    /// Total number of items matching the query, whatever the cursor.
    pub total: u64,
    /// Effective page size: the requested size after the server's clamp.
    pub limit: u64,
    /// Cursor that can be sent back to fetch the next page.
    // Inline, whatever `C` is: an envelope renders the page without its generic arguments, and a
    // reference to `C` by name would resolve only for a type registered as a component (never
    // for `String`). Utoipa inlines `C` anyway when it composes the page, and drops `null` there
    // unless the field is inline.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(inline))]
    pub next_cursor: Option<C>,
}

impl<T, C> CursorPage<T, C> {
    /// Creates a new cursor page.
    pub fn new(items: Vec<T>, total: u64, limit: u64, next_cursor: Option<C>) -> Self {
        Self {
            items,
            total,
            limit,
            next_cursor,
        }
    }

    /// Builds a page from a read that fetched up to [`PageLimit::overfetch`] rows: more than
    /// `limit` items means another page follows, so the items are cut to `limit` and
    /// `next_cursor` is `cursor_of` the last item kept.
    ///
    /// This is how a store builds the page it returns: it reads `total` and the rows in one
    /// snapshot, so they describe the same committed state. A product maps the items (and the
    /// cursor, when its API names positions differently) and serializes the result.
    ///
    /// A [`PageLimit`] is at least 1 because the next position is the last item kept: a page of
    /// nothing could not say where the next one starts. Total by type: an item count beyond
    /// `u64::MAX` compares as `u64::MAX`, and a `limit` beyond `usize::MAX` cuts nothing.
    ///
    /// `next_cursor` is a client-supplied position, not an access-control token: the next
    /// request's authorization and tenant filtering must run in the store query again, on every
    /// page.
    #[must_use]
    pub fn from_overfetch(
        mut items: Vec<T>,
        total: u64,
        limit: PageLimit,
        cursor_of: impl FnOnce(&T) -> C,
    ) -> Self {
        let item_count = u64::try_from(items.len()).unwrap_or(u64::MAX);
        let next_cursor = if item_count > limit.get() {
            items.truncate(usize::try_from(limit.get()).unwrap_or(usize::MAX));
            items.last().map(cursor_of)
        } else {
            None
        };
        Self {
            items,
            total,
            limit: limit.get(),
            next_cursor,
        }
    }
}

/// Numeric id cursor for resources sorted by id.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct IdCursor {
    /// Cursor id.
    pub id: i64,
}

/// String value plus numeric id cursor for a resource ordered by an opaque string position and
/// then id. `value` is chosen by the endpoint (commonly a JSON-encoded sort value) and the
/// endpoint decides how to decode it; Forge only checks that it is non-blank.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StringIdCursor {
    /// Cursor position value, opaque to Forge: the endpoint encodes and decodes it.
    pub value: String,
    /// Cursor numeric id used as a stable tie breaker.
    pub id: i64,
}

/// Sort-order, name, and numeric id cursor for manually ordered named resources.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct SortOrderNameIdCursor {
    /// Cursor sort order value.
    pub sort_order: i32,
    /// Cursor display or storage name.
    pub name: String,
    /// Cursor numeric id used as a stable tie breaker.
    pub id: i64,
}

/// Enabled flag, priority, and numeric id cursor for prioritized toggle-like resources.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct EnabledPriorityIdCursor {
    /// Cursor enabled flag.
    pub enabled: bool,
    /// Cursor priority value.
    pub priority: i32,
    /// Cursor numeric id used as a stable tie breaker.
    pub id: i64,
}

/// Timestamp plus numeric id cursor for resources sorted by time and then id.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct DateTimeIdCursor {
    /// Cursor timestamp.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub value: DateTime<Utc>,
    /// Cursor numeric id used as a stable tie breaker.
    pub id: i64,
}

/// Timestamp plus string id cursor for resources sorted by time and then string id.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct DateTimeStringCursor {
    /// Cursor timestamp.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub value: DateTime<Utc>,
    /// Cursor string id used as a stable tie breaker.
    pub id: String,
}

const fn invalid(cursor: &'static str, problem: CursorProblem) -> ApiError {
    ApiError::InvalidCursor { cursor, problem }
}

const fn incomplete(cursor: &'static str, components: &'static str) -> ApiError {
    invalid(cursor, CursorProblem::Incomplete { components })
}

/// Validates a timestamp plus numeric id cursor pair.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation.
///
/// # Errors
///
/// Returns an error when only one cursor component is present or the id is not positive.
pub fn parse_datetime_id_cursor(
    value: Option<DateTime<Utc>>,
    id: Option<i64>,
    cursor: &'static str,
) -> Result<Option<(DateTime<Utc>, i64)>> {
    match (value, id) {
        (None, None) => Ok(None),
        (Some(value), Some(id)) if id > 0 => Ok(Some((value, id))),
        (Some(_), Some(_)) => Err(invalid(cursor, CursorProblem::IdNotPositive)),
        _ => Err(incomplete(cursor, "both value and id")),
    }
}

/// Validates a timestamp plus string id cursor pair.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation.
///
/// # Errors
///
/// Returns an error when only one cursor component is present or the string id is blank.
pub fn parse_datetime_string_cursor(
    value: Option<DateTime<Utc>>,
    id: Option<String>,
    cursor: &'static str,
) -> Result<Option<(DateTime<Utc>, String)>> {
    match (value, id) {
        (None, None) => Ok(None),
        (Some(value), Some(id)) if !id.trim().is_empty() => Ok(Some((value, id))),
        (Some(_), Some(_)) => Err(invalid(cursor, CursorProblem::Empty { component: "id" })),
        _ => Err(incomplete(cursor, "both value and id")),
    }
}

/// Validates an optional positive numeric id cursor.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation.
///
/// # Errors
///
/// Returns an error when the supplied id is zero or negative.
pub fn parse_id_cursor(id: Option<i64>, cursor: &'static str) -> Result<Option<i64>> {
    match id {
        None => Ok(None),
        Some(id) if id > 0 => Ok(Some(id)),
        Some(_) => Err(invalid(cursor, CursorProblem::IdNotPositive)),
    }
}

/// Validates a string value plus numeric id cursor pair.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation.
///
/// # Errors
///
/// Returns an error when the tuple is incomplete, the string value is blank, or the id is not
/// positive.
pub fn parse_string_id_cursor(
    value: Option<String>,
    id: Option<i64>,
    cursor: &'static str,
) -> Result<Option<(String, i64)>> {
    match (value, id) {
        (None, None) => Ok(None),
        (Some(value), Some(id)) if !value.trim().is_empty() && id > 0 => Ok(Some((value, id))),
        (Some(_), Some(id)) if id <= 0 => Err(invalid(cursor, CursorProblem::IdNotPositive)),
        (Some(_), Some(_)) => Err(invalid(cursor, CursorProblem::Empty { component: "value" })),
        _ => Err(incomplete(cursor, "both value and id")),
    }
}

/// Validates a sort-order, name, and numeric id cursor tuple.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation.
///
/// # Errors
///
/// Returns an error when the tuple is incomplete, the name is blank, or the id is not positive.
pub fn parse_sort_order_name_id_cursor(
    sort_order: Option<i32>,
    name: Option<String>,
    id: Option<i64>,
    cursor: &'static str,
) -> Result<Option<(i32, String, i64)>> {
    match (sort_order, name, id) {
        (None, None, None) => Ok(None),
        (Some(sort_order), Some(name), Some(id)) if !name.trim().is_empty() && id > 0 => {
            Ok(Some((sort_order, name, id)))
        }
        (Some(_), Some(_), Some(id)) if id <= 0 => {
            Err(invalid(cursor, CursorProblem::IdNotPositive))
        }
        (Some(_), Some(_), Some(_)) => {
            Err(invalid(cursor, CursorProblem::Empty { component: "name" }))
        }
        _ => Err(incomplete(cursor, "sort_order, name, and id")),
    }
}

/// Validates an enabled flag, priority, and numeric id cursor tuple.
///
/// The cursor is a client-supplied position, not an authorization boundary; see the module
/// documentation.
///
/// # Errors
///
/// Returns an error when the tuple is incomplete or the id is not positive.
pub fn parse_enabled_priority_id_cursor(
    enabled: Option<bool>,
    priority: Option<i32>,
    id: Option<i64>,
    cursor: &'static str,
) -> Result<Option<(bool, i32, i64)>> {
    match (enabled, priority, id) {
        (None, None, None) => Ok(None),
        (Some(enabled), Some(priority), Some(id)) if id > 0 => Ok(Some((enabled, priority, id))),
        (Some(_), Some(_), Some(_)) => Err(invalid(cursor, CursorProblem::IdNotPositive)),
        _ => Err(incomplete(cursor, "enabled, priority, and id")),
    }
}

#[cfg(all(test, debug_assertions, feature = "openapi"))]
#[path = "cursor/openapi_tests.rs"]
mod openapi_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cursor_tuple_presence_combinations_and_integer_extremes_are_checked() {
        for mask in 0..8 {
            let first = (mask & 1 != 0).then_some(i32::MIN);
            let name = (mask & 2 != 0).then(|| "名字".to_string());
            let id = (mask & 4 != 0).then_some(i64::MAX);
            assert_eq!(
                parse_sort_order_name_id_cursor(first, name, id, "resource").is_ok(),
                mask == 0 || mask == 7
            );
            let enabled = (mask & 1 != 0).then_some(false);
            let priority = (mask & 2 != 0).then_some(i32::MAX);
            assert_eq!(
                parse_enabled_priority_id_cursor(enabled, priority, id, "resource").is_ok(),
                mask == 0 || mask == 7
            );
        }
        for id in [i64::MIN, -1, 0] {
            assert!(parse_id_cursor(Some(id), "resource").is_err());
            assert!(parse_string_id_cursor(Some("value".into()), Some(id), "resource").is_err());
            assert!(
                parse_sort_order_name_id_cursor(
                    Some(0),
                    Some("value".into()),
                    Some(id),
                    "resource"
                )
                .is_err()
            );
            assert!(
                parse_enabled_priority_id_cursor(Some(false), Some(0), Some(id), "resource")
                    .is_err()
            );
        }
        assert_eq!(
            parse_id_cursor(Some(i64::MAX), "resource").unwrap(),
            Some(i64::MAX)
        );
        for blank in ["", " ", "\t\n", "\u{2003}"] {
            assert!(parse_string_id_cursor(Some(blank.into()), Some(1), "resource").is_err());
            assert!(
                parse_datetime_string_cursor(
                    Some(DateTime::UNIX_EPOCH),
                    Some(blank.into()),
                    "resource"
                )
                .is_err()
            );
        }
        let value = " 名字 ".to_string();
        assert_eq!(
            parse_string_id_cursor(Some(value.clone()), Some(1), "resource").unwrap(),
            Some((value, 1))
        );
    }

    /// Cursor parsing checks structure only: any positive position is accepted as given, because
    /// authorization and tenant filtering belong in the store query on every page.
    #[test]
    fn cursor_parsing_accepts_forged_positions_because_authorization_is_the_stores_job() {
        let forged = DateTime::parse_from_rfc3339("2999-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_datetime_id_cursor(Some(forged), Some(i64::MAX), "resource").unwrap(),
            Some((forged, i64::MAX))
        );
        assert_eq!(
            parse_string_id_cursor(Some("other-tenant".into()), Some(i64::MAX), "resource")
                .unwrap(),
            Some(("other-tenant".to_string(), i64::MAX))
        );
    }

    #[test]
    fn overfetch_cuts_to_the_limit_and_points_after_the_last_item_kept() {
        for (items, limit, expected, next) in [
            (vec![], 1, vec![], None),
            (vec![1], 1, vec![1], None),
            (vec![1, 2], 1, vec![1], Some(1)),
            (vec![1, 2], 2, vec![1, 2], None),
            (vec![1, 2, 3], 2, vec![1, 2], Some(2)),
            (vec![1, 2], u64::MAX, vec![1, 2], None),
        ] {
            let limit = PageLimit::new(limit, u64::MAX);
            let page = CursorPage::from_overfetch(items, u64::MAX, limit, |last: &i32| *last * 10);
            assert_eq!(
                (page.items, page.total, page.limit, page.next_cursor),
                (expected, u64::MAX, limit.get(), next.map(|last| last * 10))
            );
        }
    }
    #[test]
    fn cursor_page_serializes_expected_shape() {
        let page = CursorPage::new(vec!["a", "b"], 10, 2, Some(IdCursor { id: 42 }));
        let value = serde_json::to_value(page).unwrap();

        assert_eq!(
            value,
            json!({
                "items": ["a", "b"],
                "total": 10,
                "limit": 2,
                "next_cursor": { "id": 42 }
            })
        );
    }

    #[test]
    fn parse_id_cursor_accepts_absent_or_positive_id() {
        assert_eq!(parse_id_cursor(None, "profile").unwrap(), None);
        assert_eq!(parse_id_cursor(Some(7), "profile").unwrap(), Some(7));

        let error = parse_id_cursor(Some(0), "profile").unwrap_err();
        assert_eq!(
            error,
            ApiError::InvalidCursor {
                cursor: "profile",
                problem: CursorProblem::IdNotPositive
            }
        );
        assert_eq!(
            error.to_string(),
            "invalid profile cursor: id must be positive"
        );
    }

    #[test]
    fn parse_datetime_id_cursor_requires_both_parts() {
        let timestamp = DateTime::parse_from_rfc3339("2024-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            parse_datetime_id_cursor(Some(timestamp), Some(9), "audit")
                .unwrap()
                .unwrap(),
            (timestamp, 9)
        );
        assert_eq!(parse_datetime_id_cursor(None, None, "audit").unwrap(), None);

        let error = parse_datetime_id_cursor(Some(timestamp), None, "audit").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid audit cursor: requires both value and id"
        );

        let error = parse_datetime_id_cursor(Some(timestamp), Some(-1), "audit").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid audit cursor: id must be positive"
        );
    }

    #[test]
    fn parse_datetime_string_cursor_rejects_empty_id() {
        let timestamp = DateTime::parse_from_rfc3339("2024-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            parse_datetime_string_cursor(Some(timestamp), Some("abc".to_string()), "session")
                .unwrap()
                .unwrap(),
            (timestamp, "abc".to_string())
        );

        let error = parse_datetime_string_cursor(Some(timestamp), Some(" ".to_string()), "session")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid session cursor: id must not be empty"
        );
    }

    #[test]
    fn parse_string_id_cursor_rejects_incomplete_or_empty_values() {
        assert_eq!(
            parse_string_id_cursor(Some("oauth".to_string()), Some(3), "provider")
                .unwrap()
                .unwrap(),
            ("oauth".to_string(), 3)
        );

        let error = parse_string_id_cursor(Some(" ".to_string()), Some(3), "provider").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid provider cursor: value must not be empty"
        );

        let error =
            parse_string_id_cursor(Some("oauth".to_string()), Some(0), "provider").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid provider cursor: id must be positive"
        );

        let error =
            parse_string_id_cursor(Some("oauth".to_string()), None, "provider").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid provider cursor: requires both value and id"
        );
    }

    #[test]
    fn parse_sort_order_name_id_cursor_validates_tuple() {
        assert_eq!(
            parse_sort_order_name_id_cursor(Some(10), Some("cape".to_string()), Some(2), "tag")
                .unwrap()
                .unwrap(),
            (10, "cape".to_string(), 2)
        );
        assert_eq!(
            parse_sort_order_name_id_cursor(None, None, None, "tag").unwrap(),
            None
        );

        let error =
            parse_sort_order_name_id_cursor(Some(10), Some(" ".to_string()), Some(2), "tag")
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid tag cursor: name must not be empty"
        );

        let error =
            parse_sort_order_name_id_cursor(Some(10), Some("cape".to_string()), None, "tag")
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid tag cursor: requires sort_order, name, and id"
        );
    }

    #[test]
    fn cursor_query_types_delegate_structure_checks_to_the_parsers() {
        let id = IdCursorQuery::default();
        assert_eq!(id.cursor("item").unwrap(), None);
        assert_eq!(
            IdCursorQuery { after_id: Some(8) }.cursor("item").unwrap(),
            Some(8)
        );
        assert_eq!(
            IdCursorQuery { after_id: Some(0) }
                .cursor("item")
                .unwrap_err(),
            ApiError::InvalidCursor {
                cursor: "item",
                problem: CursorProblem::IdNotPositive
            }
        );

        let value = SortValueIdCursorQuery::default();
        assert_eq!(value.cursor("item").unwrap(), None);
        assert_eq!(
            SortValueIdCursorQuery {
                after_value: Some("opaque".into()),
                after_id: Some(3),
            }
            .cursor("item")
            .unwrap(),
            Some(("opaque".to_string(), 3))
        );
        for (after_value, after_id) in [
            (Some("opaque".into()), None),
            (Some("  ".into()), Some(3)),
            (Some("opaque".into()), Some(-1)),
        ] {
            assert!(
                SortValueIdCursorQuery {
                    after_value,
                    after_id,
                }
                .cursor("item")
                .is_err()
            );
        }

        let named = SortOrderNameIdCursorQuery::default();
        assert_eq!(named.cursor("tag").unwrap(), None);
        assert_eq!(
            SortOrderNameIdCursorQuery {
                after_sort_order: Some(10),
                after_name: Some("cape".into()),
                after_id: Some(2),
            }
            .cursor("tag")
            .unwrap(),
            Some((10, "cape".to_string(), 2))
        );
        assert!(
            SortOrderNameIdCursorQuery {
                after_sort_order: Some(10),
                after_name: None,
                after_id: Some(2),
            }
            .cursor("tag")
            .is_err()
        );

        let query: SortValueIdCursorQuery =
            serde_json::from_value(json!({"after_value": "a", "after_id": 4})).unwrap();
        assert_eq!(query.cursor("item").unwrap(), Some(("a".to_string(), 4)));
    }

    #[test]
    fn parse_enabled_priority_id_cursor_validates_tuple() {
        assert_eq!(
            parse_enabled_priority_id_cursor(Some(true), Some(10), Some(2), "server")
                .unwrap()
                .unwrap(),
            (true, 10, 2)
        );
        assert_eq!(
            parse_enabled_priority_id_cursor(None, None, None, "server").unwrap(),
            None
        );

        let error =
            parse_enabled_priority_id_cursor(Some(true), Some(10), Some(0), "server").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid server cursor: id must be positive"
        );

        let error =
            parse_enabled_priority_id_cursor(Some(true), Some(10), None, "server").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid server cursor: requires enabled, priority, and id"
        );
    }
}
